// SPDX-License-Identifier: MPL-2.0
//! System-call wrappers (ABI: `substrate_core::abi`). One function per
//! call; the message-level API is in `crate::ipc`.

#[cfg(not(target_arch = "x86"))]
use core::arch::asm;
pub use substrate_core::abi::{Error, init_slots, kind, label, perm, sys};

/// Raw system call: returns (rax, rdi, rsi, rdx, r10, r8, r9).
#[cfg(not(target_arch = "x86"))]
#[inline(always)]
pub fn raw(nr: u64, a: [u64; 6]) -> (u64, [u64; 6]) {
    let (rax, rdi, rsi, rdx, r10, r8, r9);
    // SAFETY: `syscall` enters the substrate, which validates everything;
    // rcx and r11 are clobbered by the instruction.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr => rax,
            inlateout("rdi") a[0] => rdi,
            inlateout("rsi") a[1] => rsi,
            inlateout("rdx") a[2] => rdx,
            inlateout("r10") a[3] => r10,
            inlateout("r8") a[4] => r8,
            inlateout("r9") a[5] => r9,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        )
    };
    (rax, [rdi, rsi, rdx, r10, r8, r9])
}

// The cell IR target (`codegen/targets/fluid-cell.json`, the only x86
// target cells are built for): an IR cell cannot execute `syscall`. Its
// only way out is its imports, which the sandbox host provides (see
// `crates/cells/src/bin/sandbox.rs`). The host checks every argument and
// translates capability slots and addresses before making the call for it.
#[cfg(target_arch = "x86")]
unsafe extern "C" {
    /// A system call on behalf of the cell: `out` receives the six result
    /// registers, `ipc` is the cell's IPC buffer (in its own memory).
    fn fluid_syscall(
        nr: u64,
        a0: u64,
        a1: u64,
        a2: u64,
        a3: u64,
        a4: u64,
        a5: u64,
        out: *mut [u64; 6],
        ipc: *mut substrate_core::abi::IpcBuffer,
    ) -> u64;
    /// Reads the time-stamp counter.
    fn fluid_rdtsc() -> u64;
    /// Ends the cell with a trap (the host reports it as a crash).
    fn fluid_abort(msg: *const u8, len: usize) -> !;
}

#[cfg(target_arch = "x86")]
#[inline(always)]
pub fn raw(nr: u64, a: [u64; 6]) -> (u64, [u64; 6]) {
    let mut out = [0u64; 6];
    // SAFETY: the host reads and writes only the cell's own memory, and
    // only `out` and the IPC buffer there.
    let rax = unsafe { fluid_syscall(nr, a[0], a[1], a[2], a[3], a[4], a[5], &mut out, crate::ipc::buffer()) };
    (rax, out)
}

/// Crashes the cell: the supervisor (or the sandbox host) decides what
/// happens next.
#[cfg(target_arch = "x86")]
pub fn abort() -> ! {
    abort_with(&[])
}

/// [`abort`], handing the sandbox host a message for the bug report (a
/// panic's). Native cells have none to hand over: their panic is on the
/// console.
#[cfg(target_arch = "x86")]
pub fn abort_with(msg: &[u8]) -> ! {
    // SAFETY: the host never returns from this import; it reads at most
    // `len` bytes at `msg`, inside the cell's memory (checked).
    unsafe { fluid_abort(msg.as_ptr(), msg.len()) }
}

/// Crashes the cell: the supervisor decides what happens next.
#[cfg(not(target_arch = "x86"))]
pub fn abort() -> ! {
    // SAFETY: `ud2` only raises #UD; nothing after it runs.
    unsafe { asm!("ud2", options(noreturn)) }
}

pub(crate) fn check(rax: u64) -> Result<(), Error> {
    match Error::from_u64(rax) {
        Error::Ok => Ok(()),
        e => Err(e),
    }
}

/// A received message: badge, label, words 0..4 (more words, received
/// capabilities and the passport are in the IPC buffer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msg {
    pub badge: u64,
    pub label: u64,
    pub words: [u64; 4],
    pub word_count: u64,
    pub caps: u64,
}

pub(crate) fn msg(r: [u64; 6]) -> Msg {
    use substrate_core::abi::{info_caps, info_label, info_words};
    Msg {
        badge: r[0],
        label: info_label(r[1]),
        words: [r[2], r[3], r[4], r[5]],
        word_count: info_words(r[1]),
        caps: info_caps(r[1]),
    }
}

fn info(label: u64) -> u64 {
    substrate_core::abi::info(label, 4, 0)
}

pub fn print(s: &str) {
    for chunk in s.as_bytes().chunks(256) {
        raw(sys::DEBUG_PRINT, [chunk.as_ptr() as u64, chunk.len() as u64, 0, 0, 0, 0]);
    }
}

pub fn call(ep: u64, label: u64, w: [u64; 4]) -> Result<Msg, Error> {
    let (rax, r) = raw(sys::CALL, [ep, info(label), w[0], w[1], w[2], w[3]]);
    check(rax).map(|_| msg(r))
}

pub fn send(ep: u64, label: u64, w: [u64; 4]) -> Result<(), Error> {
    check(raw(sys::SEND, [ep, info(label), w[0], w[1], w[2], w[3]]).0)
}

pub fn recv(ep: u64) -> Result<Msg, Error> {
    let (rax, r) = raw(sys::RECV, [ep, 0, 0, 0, 0, 0]);
    check(rax).map(|_| msg(r))
}

pub fn reply_recv(ep: u64, label: u64, w: [u64; 4]) -> Result<Msg, Error> {
    let (rax, r) = raw(sys::REPLY_RECV, [ep, info(label), w[0], w[1], w[2], w[3]]);
    check(rax).map(|_| msg(r))
}

pub fn signal(n: u64) -> Result<(), Error> {
    check(raw(sys::SIGNAL, [n, 0, 0, 0, 0, 0]).0)
}

pub fn wait(n: u64) -> Result<u64, Error> {
    let (rax, r) = raw(sys::WAIT, [n, 0, 0, 0, 0, 0]);
    check(rax).map(|_| r[0])
}

/// Binds notification `n` to this thread (0: unbinds), so that a
/// `recv` also returns when it is signalled (`abi::sys::NOTE_BIND`).
pub fn note_bind(n: u64) -> Result<(), Error> {
    check(raw(sys::NOTE_BIND, [n, 0, 0, 0, 0, 0]).0)
}

pub fn yield_now() {
    raw(sys::YIELD, [0; 6]);
}

pub fn retype(mem: u64, kind: u64, size: u64, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::RETYPE, [mem, kind, size, table, index, 0]).0)
}

pub fn derive(src: u64, table: u64, index: u64, rights: u8, badge: u64) -> Result<(), Error> {
    check(raw(sys::DERIVE, [src, table, index, rights as u64, badge, 0]).0)
}

pub fn delete(slot: u64) -> Result<(), Error> {
    check(raw(sys::DELETE, [slot, 0, 0, 0, 0, 0]).0)
}

pub fn revoke(slot: u64) -> Result<(), Error> {
    check(raw(sys::REVOKE, [slot, 0, 0, 0, 0, 0]).0)
}

pub fn map(space: u64, frame: u64, vaddr: u64, perms: u64) -> Result<(), Error> {
    check(raw(sys::MAP, [space, frame, vaddr, perms, 0, 0]).0)
}

pub fn unmap(frame: u64) -> Result<(), Error> {
    check(raw(sys::UNMAP, [frame, 0, 0, 0, 0, 0]).0)
}

pub fn thread_configure(t: u64, space: u64, table: u64, fault_ep: u64, prio: u64) -> Result<(), Error> {
    check(raw(sys::THREAD_CONFIGURE, [t, space, table, fault_ep, prio, 0]).0)
}

/// Gives thread `t` `count` slot windows of `size` slots from slot
/// `first` of its table, for its windowed system calls
/// (`abi::sys::THREAD_WINDOW`).
pub fn thread_window(t: u64, first: u64, size: u64, count: u64) -> Result<(), Error> {
    check(raw(sys::THREAD_WINDOW, [t, first, size, count, 0, 0]).0)
}

pub fn thread_start(t: u64, rip: u64, rsp: u64, arg: u64) -> Result<(), Error> {
    check(raw(sys::THREAD_START, [t, rip, rsp, arg, 0, 0]).0)
}

/// `(kind, rights, badge)` of the capability in `slot`.
pub fn identify(slot: u64) -> Result<(u64, u64, u64), Error> {
    let (rax, r) = raw(sys::IDENTIFY, [slot, 0, 0, 0, 0, 0]);
    check(rax).map(|_| (r[0], r[1], r[2]))
}

pub fn debug_exit(code: u64) {
    raw(sys::DEBUG_EXIT, [code, 0, 0, 0, 0, 0]);
}

pub fn thread_suspend(t: u64) -> Result<(), Error> {
    check(raw(sys::THREAD_SUSPEND, [t, 0, 0, 0, 0, 0]).0)
}

pub fn set_ipc_buffer(t: u64, frame: u64) -> Result<(), Error> {
    check(raw(sys::SET_IPC_BUFFER, [t, frame, 0, 0, 0, 0]).0)
}

pub fn port_in(ports: u64, port: u64, width: u64) -> Result<u64, Error> {
    let (rax, r) = raw(sys::PORT_IN, [ports, port, width, 0, 0, 0]);
    check(rax).map(|_| r[0])
}

pub fn port_out(ports: u64, port: u64, width: u64, value: u64) -> Result<(), Error> {
    check(raw(sys::PORT_OUT, [ports, port, width, value, 0, 0]).0)
}

pub fn ports_split(ports: u64, first: u64, count: u64, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::PORTS_SPLIT, [ports, first, count, table, index, 0]).0)
}

pub fn device_frame(devmem: u64, phys: u64, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::DEVICE_FRAME, [devmem, phys, table, index, 0, 0]).0)
}

pub fn frame_phys(frame: u64) -> Result<u64, Error> {
    let (rax, r) = raw(sys::FRAME_PHYS, [frame, 0, 0, 0, 0, 0]);
    check(rax).map(|_| r[0])
}

/// `isa`: `line` is a legacy ISA IRQ number (resolved through ACPI
/// overrides) rather than a global system interrupt.
pub fn irq_create(ctl: u64, line: u64, isa: bool, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::IRQ_CREATE, [ctl, line, isa as u64, table, index, 0]).0)
}

/// A message-signalled interrupt (MSI / MSI-X). The driver programs its
/// device with [`msi_target`].
pub fn irq_create_msi(ctl: u64, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::IRQ_CREATE, [ctl, 0, 2, table, index, 0]).0)
}

/// The MSI address and data for an MSI interrupt capability.
pub fn msi_target(irq: u64) -> Result<(u64, u64), Error> {
    let (rax, r) = raw(sys::IDENTIFY, [irq, 0, 0, 0, 0, 0]);
    check(rax)?;
    if r[3] == 0 { Err(Error::InvalidArgument) } else { Ok((r[3], r[4])) }
}

/// RAM use, from a `Memory` capability: (its size in bytes, bytes carved
/// out of it, frames the substrate manages, frames still free there).
pub fn memory_usage(mem: u64) -> Result<(u64, u64, u64, u64), Error> {
    let (rax, r) = raw(sys::IDENTIFY, [mem, 0, 0, 0, 0, 0]);
    check(rax)?;
    Ok((r[3], r[4], r[5] >> 32, r[5] & 0xffff_ffff))
}

pub fn irq_bind(irq: u64, notification: u64) -> Result<(), Error> {
    check(raw(sys::IRQ_BIND, [irq, notification, 0, 0, 0, 0]).0)
}

/// Binds PCI device `bdf` (bus << 8 | dev << 3 | func) to an I/O space.
pub fn iospace_bind(space: u64, dma_control: u64, bdf: u64) -> Result<(), Error> {
    check(raw(sys::IOSPACE_BIND, [space, dma_control, bdf, 0, 0, 0]).0)
}

/// Maps a RAM frame into an I/O space at `iova` (perms: read and/or write).
pub fn iospace_map(space: u64, frame: u64, iova: u64, perms: u64) -> Result<(), Error> {
    check(raw(sys::IOSPACE_MAP, [space, frame, iova, perms, 0, 0]).0)
}

/// Changes a data mapping of `frame` between read-only and read-write.
pub fn protect(frame: u64, perms: u64) -> Result<(), Error> {
    check(raw(sys::PROTECT, [frame, perms, 0, 0, 0, 0]).0)
}

/// Places a `Trusted` read+execute copy of `frame` at `index` of `table`
/// (spec I7, O1). Needs the `CodeSigning` capability.
pub fn vouch(code_signing: u64, frame: u64, table: u64, index: u64) -> Result<(), Error> {
    check(raw(sys::VOUCH, [code_signing, frame, table, index, 0, 0]).0)
}

/// Accessed and dirty masks of the mappings of the frames in slots
/// `first..first + count` (at most 64); clears the accessed bits.
pub fn page_bits(first: u64, count: u64) -> Result<(u64, u64), Error> {
    let (rax, r) = raw(sys::PAGE_BITS, [first, count, 0, 0, 0, 0]);
    check(rax).map(|()| (r[0], r[1]))
}

/// Registers of a stopped thread, in the order rax rbx rcx rdx rsi rdi rbp
/// r8–r15 rip rsp rflags.
pub type Registers = [u64; 18];

pub fn thread_read_registers(t: u64) -> Result<Registers, Error> {
    check(raw(sys::THREAD_READ_REGISTERS, [t, 0, 0, 0, 0, 0]).0)?;
    let b = crate::ipc::buffer();
    Ok(core::array::from_fn(|i| b.words[i]))
}

pub fn thread_write_registers(t: u64, r: &Registers) -> Result<(), Error> {
    crate::ipc::buffer().words[..18].copy_from_slice(r);
    check(raw(sys::THREAD_WRITE_REGISTERS, [t, 0, 0, 0, 0, 0]).0)
}

/// Fails the request thread `t` is serving with `NoReply` (its client's
/// stub then replays or fails it).
pub fn thread_abandon_reply(t: u64) -> Result<(), Error> {
    check(raw(sys::THREAD_ABANDON_REPLY, [t, 0, 0, 0, 0, 0]).0)
}

/// `(timer ticks, wakeups from idle)` since boot.
pub fn idle_counters() -> (u64, u64) {
    let r = raw(sys::TSC_KHZ, [1, 0, 0, 0, 0, 0]).1;
    (r[0], r[1])
}

/// `(energy budget left, flags)` of the request the last reply to this
/// thread answered (Phase 10; see `substrate_core::passport`).
pub fn last_reply_budget() -> (u64, u64) {
    let r = raw(sys::TSC_KHZ, [2, 0, 0, 0, 0, 0]).1;
    (r[0], r[1])
}

/// Time-stamp counter frequency in kHz, as the substrate calibrated it.
pub fn tsc_khz() -> u64 {
    raw(sys::TSC_KHZ, [0; 6]).1[0]
}

/// Reads the time-stamp counter.
#[cfg(not(target_arch = "x86"))]
pub fn rdtsc() -> u64 {
    // SAFETY: rdtsc only reads the counter; the substrate leaves it
    // readable from user mode.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Reads the time-stamp counter (through the sandbox host).
#[cfg(target_arch = "x86")]
pub fn rdtsc() -> u64 {
    // SAFETY: the import only reads the counter.
    unsafe { fluid_rdtsc() }
}

pub fn irq_ack(irq: u64) -> Result<(), Error> {
    check(raw(sys::IRQ_ACK, [irq, 0, 0, 0, 0, 0]).0)
}

/// Tiny formatter for `print!` without allocation.
pub struct Out;

impl core::fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        print(s);
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = writeln!($crate::sys::Out, $($arg)*);
    }};
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = write!($crate::sys::Out, $($arg)*);
    }};
}
