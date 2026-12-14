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

use crate::abi::Passport;

/// Flag: cells log their part of this request (`rt::trace`).
pub const TRACE: u64 = 1;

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
        flags: if traced { current.flags | asked.flags } else { asked.flags },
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
    }
}
