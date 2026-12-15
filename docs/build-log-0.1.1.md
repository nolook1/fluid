# Build log: 0.1.1, recovery fixes

Fixes to kernel undo and recovery in what 0.1.0 already had, with no new features. The items and their numbers are the roadmap's ([`ROADMAP.md`](../ROADMAP.md)); where each problem came from is in [`build-log-0.1.0.md`](build-log-0.1.0.md), under *Still to fix after Phase 9*. Every fix has a fault-injection test in CI: `cargo xtask recovery` (new) and `cargo xtask cache`, both part of `cargo xtask test`. Times are QEMU TCG on the CI runner's class of machine and are rough.

## [1] Quarantine across clients

**Before.** A request that crashed its server on the first try and on all eight replays was quarantined by the client's stub only, so another client could send it and crash the server nine more times. A quarantine did not demote the server.

**Now.** The supervisor hears of every crash on both rungs, and now also learns which request the cell was serving:

- A native cell's server loop writes a four-word *request note* at the top of its stack before each request (its hash, the count of requests it has finished, the operation). The supervisor maps that page read-only and reads the note when the cell faults, before rolling it back or restarting it. The thread now starts 32 bytes lower, so its stack never reaches the note.
- In the sandbox, the host records the request each cell's own thread receives, and already knew the request of a direct call. Its `CRASHED` message now carries the operation, the four argument words, the hash, the finished count and the panic message.

The decision is a pure function in `supervisor-core` (`quarantine::Suspects`), with unit tests and two Kani proofs (fewer than nine crashes quarantine nothing; a crash outside a known request is never quarantined). Nine crashes in a row on the same request, with no request finished in between, put its hash on the cell's list. The supervisor keeps the list, so it outlives restarts and moves. The cell's server loop reads it when it starts and after every rollback (`QUARANTINE` calls to the supervisor) and refuses those requests from every client with `QUARANTINED`, without running them. The hash covers the operation and its first four words, not the contents of an attached frame, so two requests that differ only in frame contents count as one. With 64 bits, an accidental collision with an unrelated request is not a practical concern. Only real requests count as progress between crashes: a client with a shared frame sends `ATTACH` again after every crash, and counting that would restart the streak, so neither the native server loop nor the sandbox host counts `ATTACH` or `MIGRATE`. The recovery test's pinger attaches a frame before its poisoned request to cover this (found in review; before the fix the sandbox run crashed ping 18 times and never quarantined).

The placement board gets a `quarantined` count. The policy demotes a sandboxed cell as soon as a request of its is quarantined, and never promotes a quarantined cell again (unit test `a_quarantine_demotes_at_once_and_for_good`). In practice the existing rule (two crashes in the sandbox) demotes a cell long before its ninth crash on one request, so in QEMU the new rule mostly shows as "never promoted again".

**Test.** `ping`'s new `poison 13` panics every time. From the pinger it crashes ping nine times and is quarantined by both the stub and the supervisor; the same request from the store cell (a second client) is then refused with no crash, and `poison 5` still works. This runs once with ping in the sandbox and once on the address-space rung.

## [2] A fault in the sandbox host's own code

**Before.** Any fault on a sandbox thread that was not a memory-key fault in cell code restarted the whole sandbox, with every cell in it.

**Now.**
- A fault whose instruction is in a cell's compiled code (an access to an unmapped address, which only a compiler bug makes) is handled like a memory-key fault: the code takes its trap exit with the new trap `memory fault`, and that cell alone is rolled back.
- A fault in the host's own code recovers only the cells that thread was in the middle of: its own cell, and any cell whose lock it held (a direct call it was serving). Host locks now record the owning thread so the supervisor can tell. Those cells are marked broken, unlocked and recovered as if they had trapped; the rest keep running.
- If one of those cells faults the host again before finishing a request, resetting it alone did not help, so the whole sandbox restarts as before.

While testing this, a substrate bug showed up: `thread_start` did not clear a thread's pending fault, so a thread restarted while its fault waited for a reply sent the fault message as its next call. `thread_start` now clears it (two lines in the substrate).

**Test.** A test-only system call (`cells/host-fault`) makes the host fault in its own code while it serves the store cell on the shell's thread. The supervisor recovers the shell and the store only. The store rolled back in about 0.2 ms, and it serves correctly before and after. The cache test now uses the "sticky" variant, where the store's thread faults again on restart, to exercise the whole-sandbox fallback.

## [3] A timeout while the native-code cache loads

**Before.** The sandbox waited for the cache thread's report with no limit, so a file system that never answered meant the sandbox never started.

**Now.** A watchdog thread in init (the substrate has no timed wait, so it yields at the cells' priority until the deadline) reports after 3 seconds (`LOAD_TIMEOUT_MS`, an estimate; the load takes about 90 ms here). The sandbox then starts without the disk cache, compiling its cells. The cache thread keeps its buffer, because it may still write it. A late report is ignored, and the buffer (2 MiB) is only freed if that report ever arrives.

**Test.** `init/stall-cache-load` gives the cache thread an endpoint nobody serves in place of the file system. The load times out, the sandbox starts, and the store works.

**Side effect: init's heap.** 0.1.1's cells are about 8% larger (the request note, the quarantine list, the panic message). The cache test's second boot (2 MiB read buffer plus compiling one cell whose entry failed its check) went over init's 8 MiB heap cap. The cap is now 10 MiB. Pages are still mapped only as the heap first reaches them. The supervisor now prints the heap's high-water mark: 7.0 MiB at a normal boot, 8.0–8.2 MiB in the cache test's restarts, and 8.8 MiB in the timeout case (which keeps the abandoned buffer). Heap use in init is now close to its cap. A load buffer sized to what is on disk would be the better fix and is still open.

## [4] Outbox log overflow

**Before.** The outbox log is a ring of 101 entries. A request that used more (one entry to say it started, one per irreversible call, two per device effect) overwrote its own oldest entries, and a replay would have sent those calls again.

**Now.** Each request counts its entries (what an earlier attempt left in the log included). The call that would not fit is refused with the new error `OUTBOX_FULL` before it is sent, on the first attempt and on every replay alike, so the request fails there and everything it did is still logged.

**Test.** One pinger request makes 100 irreversible calls to ping and then crashes; its replay takes all 100 answers from the log, and ping counts 100, not 200. A request that makes 101 is refused at the 101st, which is never sent: ping counts 100.

## [5] Capabilities received in a reply

The open item said that capabilities a cell receives in the reply to a call of its own would survive a rollback. Checking the substrate showed that this cannot happen: a reply carries words and the passport, never capabilities (`ipc::reply`), whatever the server asks for. So nothing can arrive outside the server loop's slots, which are already dropped after a rollback. The fix is a test that pins this down: the user-mode test `replies_carry_no_capabilities` replies with a frame attached and checks that the caller received none and its offered slot stayed empty. If replies ever carry capabilities, this test fails, and the rollback rule will need extending at that point.

## [6] Bug reports

A bug report for a trap of a cell's own thread now names the request it was serving (`op=` and `args=`, as direct calls already did). A panic is reported with its message: an IR cell's panic handler hands the first 96 bytes to the host with `fluid_abort`, which now takes a pointer and a length. For example:

```
bug report: cell=ping trap="host" op=5 args=0xd,0x0,0x0,0x0 ir=… compiler=… cpu=baseline opt=… code=… panic="poison(13): this request crashes the cell every time"
```

The bug-report test parses the new fields too.

## [7] Tests

- `cargo xtask recovery` (new, in `cargo xtask test`): quarantine on both rungs, the bug report, outbox overflow, a host fault.
- `cargo xtask cache`: the whole-sandbox fallback after a host fault, and the load timeout.
- User-mode test `replies_carry_no_capabilities`.
- Unit tests and Kani proofs for `supervisor-core::quarantine`. There is also a policy unit test for demotion on quarantine.

## Still open after 0.1.1

- The supervisor reads the request note from the cell's own stack page. A cell can write anything there, so a buggy or hostile cell could get its own requests quarantined. That only harms the cell itself.
- Quarantine is keyed by a request's words, not its frame contents (see [1]).
- A quarantined request stays refused after the cell moves to another rung, even though the crash may have come from the other rung's compiled code. It stays refused until reboot.
- The cache timeout is a busy wait, because the substrate has no timed wait. It only runs during the load at boot.
- Init's heap is close to its 10 MiB cap when the cache is read from disk (see [3]).
