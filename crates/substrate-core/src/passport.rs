// SPDX-License-Identifier: MPL-2.0
//! Request passports (spec §7.4): the rules the substrate applies when a
//! message carries one from thread to thread.
//!
//! Every thread has a *current* passport: the one of the request it is
//! working on, taken from the last call or send it received (replies do
//! not change it), and cleared when it replies. What a thread sends is
//! what it put in its IPC buffer, limited by its current passport: a
//! server may tighten the deadline or energy budget for downstream work,
//! never relax them, and cannot drop or change the trace it is part of.
//! Within one priority the scheduler runs the ready thread whose current
//! deadline is earliest (`earlier`); threads without a deadline follow,
//! round-robin.
//!
//! Energy budgets (Phase 10) are CPU time in nanoseconds, a stand-in for
//! energy until the substrate reads energy counters. The substrate
//! charges a thread's running time to its current passport (`charge`);
//! a reply hands what is left back to the caller (`returned`), so one
//! budget covers the whole request across cells. A request that has
//! spent its budget is marked [`EXHAUSTED`] and keeps running, but only
//! when no thread of its priority with budget left or no budget is ready
//! (`runs_before`): it becomes background work, it is not killed.

use crate::abi::Passport;

/// Flag: cells log their part of this request (`rt::trace`).
pub const TRACE: u64 = 1;
/// Flag: the request has spent its energy budget.
pub const EXHAUSTED: u64 = 2;

/// Charges `ns` of running time to `p`, if it has a budget.
pub fn charge(p: &mut Passport, ns: u64) {
    if p.energy_budget == 0 || p.flags & EXHAUSTED != 0 {
        return;
    }
    if ns >= p.energy_budget {
        // 1, not 0: 0 would mean "no budget" to everyone downstream.
        p.energy_budget = 1;
        p.flags |= EXHAUSTED;
    } else {
        p.energy_budget -= ns;
    }
}

/// The caller's passport after a reply from a server whose passport was
/// `replier`: what the server spent of the budget is gone for the caller
/// too. A caller without a budget is unchanged.
pub fn returned(caller: &Passport, replier: &Passport) -> Passport {
    let mut p = *caller;
    if p.energy_budget != 0 && replier.energy_budget != 0 {
        p.energy_budget = p.energy_budget.min(replier.energy_budget);
        p.flags |= replier.flags & EXHAUSTED;
    }
    p
}

/// Whether a ready thread with passport `a` runs before one with `b` of
/// the same priority: requests that spent their budget come last, then
/// the earliest deadline.
pub fn runs_before(a: &Passport, b: &Passport) -> bool {
    let (ea, eb) = (a.flags & EXHAUSTED != 0, b.flags & EXHAUSTED != 0);
    if ea != eb {
        return eb;
    }
    earlier(a.deadline_ns, b.deadline_ns)
}

/// The tighter of two limits, where 0 means none.
pub const fn tighter(a: u64, b: u64) -> u64 {
    if a == 0 {
        b
    } else if b == 0 || a < b {
        a
    } else {
        b
    }
}

/// The passport a thread whose current passport is `current` sends when
/// it asks for `asked`.
pub fn outgoing(current: &Passport, asked: &Passport) -> Passport {
    let traced = current.trace_id != [0, 0];
    Passport {
        deadline_ns: tighter(current.deadline_ns, asked.deadline_ns),
        energy_budget: tighter(current.energy_budget, asked.energy_budget),
        trace_id: if traced { current.trace_id } else { asked.trace_id },
        flags: (if traced { current.flags | asked.flags } else { asked.flags }) | current.flags & EXHAUSTED,
    }
}

/// Whether a thread with deadline `a` runs before one with deadline `b`
/// (0: no deadline, which runs after any deadline).
pub const fn earlier(a: u64, b: u64) -> bool {
    a != 0 && (b == 0 || a < b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(deadline_ns: u64, trace: u64) -> Passport {
        Passport { deadline_ns, energy_budget: 0, trace_id: [trace, 0], flags: if trace != 0 { TRACE } else { 0 } }
    }

    #[test]
    fn a_server_can_tighten_but_not_relax() {
        assert_eq!(outgoing(&p(100, 0), &p(50, 0)).deadline_ns, 50);
        assert_eq!(outgoing(&p(100, 0), &p(200, 0)).deadline_ns, 100);
        assert_eq!(outgoing(&p(100, 0), &p(0, 0)).deadline_ns, 100);
        assert_eq!(outgoing(&p(0, 0), &p(200, 0)).deadline_ns, 200);
    }

    #[test]
    fn a_trace_cannot_be_dropped_or_changed() {
        let out = outgoing(&p(0, 7), &p(0, 9));
        assert_eq!((out.trace_id, out.flags & TRACE), ([7, 0], TRACE));
        assert_eq!(outgoing(&p(0, 0), &p(0, 9)).trace_id, [9, 0]);
    }

    #[test]
    fn a_budget_is_spent_across_a_request() {
        let mut client = Passport { energy_budget: 1000, ..p(0, 0) };
        let mut server = outgoing(&client, &Passport::default());
        assert_eq!(server.energy_budget, 1000);
        charge(&mut server, 400);
        client = returned(&client, &server);
        assert_eq!((client.energy_budget, client.flags & EXHAUSTED), (600, 0));
        charge(&mut client, 600);
        assert_eq!((client.energy_budget, client.flags & EXHAUSTED), (1, EXHAUSTED));
        // Downstream work stays exhausted, and cannot ask for more.
        let next = outgoing(&client, &Passport { energy_budget: 5000, ..p(0, 0) });
        assert_eq!((next.energy_budget, next.flags & EXHAUSTED), (1, EXHAUSTED));
        // No budget: nothing is charged or returned.
        let mut none = p(0, 0);
        charge(&mut none, 1 << 40);
        assert_eq!(returned(&none, &next), none);
    }

    #[test]
    fn spent_requests_run_last() {
        let spent = Passport { energy_budget: 1, flags: EXHAUSTED, ..p(5, 0) };
        let fresh = p(0, 0);
        assert!(runs_before(&fresh, &spent) && !runs_before(&spent, &fresh));
        assert!(runs_before(&p(5, 0), &p(9, 0)));
    }

    #[test]
    fn deadlines_order_before_none() {
        assert!(earlier(5, 9) && earlier(5, 0));
        assert!(!earlier(0, 5) && !earlier(0, 0) && !earlier(9, 5));
    }
}

/// Model checks (`cargo kani`): for any current and asked passport, the
/// one sent never has a later deadline or larger budget than the current
/// one (when it has a limit), and keeps its trace.
#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn outgoing_never_relaxes() {
        let current = Passport {
            deadline_ns: kani::any(),
            energy_budget: kani::any(),
            trace_id: [kani::any(), kani::any()],
            flags: kani::any(),
        };
        let asked = Passport {
            deadline_ns: kani::any(),
            energy_budget: kani::any(),
            trace_id: [kani::any(), kani::any()],
            flags: kani::any(),
        };
        let out = outgoing(&current, &asked);
        if current.deadline_ns != 0 {
            assert!(out.deadline_ns != 0 && out.deadline_ns <= current.deadline_ns);
        }
        if current.energy_budget != 0 {
            assert!(out.energy_budget != 0 && out.energy_budget <= current.energy_budget);
        }
        if current.trace_id != [0, 0] {
            assert!(out.trace_id == current.trace_id && out.flags & current.flags == current.flags);
        }
        assert!(out.flags & current.flags & EXHAUSTED == current.flags & EXHAUSTED);
    }

    /// Charging never grows a budget or clears an exhaustion, and a reply
    /// never gives a caller more budget than it had.
    #[kani::proof]
    fn budgets_only_shrink() {
        let mut p = Passport { energy_budget: kani::any(), flags: kani::any(), ..Default::default() };
        let before = p;
        charge(&mut p, kani::any());
        assert!(p.energy_budget <= before.energy_budget);
        assert!(p.flags & EXHAUSTED >= before.flags & EXHAUSTED);
        let replier = Passport { energy_budget: kani::any(), flags: kani::any(), ..Default::default() };
        let back = returned(&before, &replier);
        assert!(back.energy_budget <= before.energy_budget);
        assert!((before.energy_budget == 0) == (back.energy_budget == 0));
    }
}
