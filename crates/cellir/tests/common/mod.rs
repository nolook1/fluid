// SPDX-License-Identifier: MPL-2.0
//! Running compiled code in a test process: executable memory by raw
//! system call, a context, and a bridge from compiled imports to a
//! [`Host`].

use cellir::interp::Host;
use cellir::x64::{Ctx, Options, compile_with, trap_of};
use cellir::*;

/// Anonymous memory with the given protection.
pub fn mmap(len: usize, prot: u64) -> *mut u8 {
    let ret: i64;
    // SAFETY: mmap with a null hint, anonymous and private, has no
    // preconditions; the result is checked below.
    unsafe {
        core::arch::asm!("syscall", inlateout("rax") 9i64 => ret, in("rdi") 0u64, in("rsi") len,
            in("rdx") prot, in("r10") 0x22u64, in("r8") -1i64, in("r9") 0u64,
            lateout("rcx") _, lateout("r11") _);
    }
    assert!(ret > 0, "mmap failed: {ret}");
    ret as *mut u8
}

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub result: Result<Option<u64>, Trap>,
    pub mem: Vec<u8>,
    pub globals: Vec<u64>,
}

#[repr(C)]
struct Native<'a> {
    ctx: Ctx,
    mem: Vec<u8>,
    module: &'a Module,
    host: &'a mut dyn Host,
}

extern "sysv64" fn bridge(ctx: *mut Ctx, import: u32, args: *const u64, n: u32) -> u32 {
    // SAFETY: ctx is the first field of the Native that `run` passed in,
    // and the compiled stub passes `n` arguments at `args`.
    let (native, args) = unsafe { (&mut *(ctx as *mut Native), core::slice::from_raw_parts(args, n as usize)) };
    let size = native.ctx.mem_size as usize;
    let name = &native.module.imports[import as usize].name;
    match native.host.call(import, name, args, &mut native.mem[..size]) {
        Ok(v) => {
            native.ctx.result = v.unwrap_or(0);
            0
        }
        Err(Trap::Host(c)) => {
            native.ctx.result = c as u64;
            x64::code::HOST
        }
        Err(_) => x64::code::UNREACHABLE,
    }
}

/// Compiles `m` and calls function `f` once. Needs a few MiB of stack.
#[allow(dead_code)] // not every test file uses it
pub fn run(m: &Module, f: FuncId, args: &[u64], host: &mut dyn Host) -> Outcome {
    run_with(m, f, args, host, &Options::DEFAULT)
}

/// The CPU extensions this machine has, of those the compiler can use.
#[allow(dead_code)]
pub fn host_cpu() -> cellir::x64::Cpu {
    use core::arch::x86_64::__cpuid_count;
    let (l1, l7, e1) = (__cpuid_count(1, 0), __cpuid_count(7, 0), __cpuid_count(0x8000_0001, 0));
    cellir::x64::Cpu { popcnt: l1.ecx & (1 << 23) != 0, lzcnt: e1.ecx & (1 << 5) != 0, bmi1: l7.ebx & (1 << 3) != 0 }
}

/// [`run`] with explicit compiler options.
pub fn run_with(m: &Module, f: FuncId, args: &[u64], host: &mut dyn Host, opts: &Options) -> Outcome {
    let c = compile_with(m, &[], opts);
    // The compiler pads away forbidden byte sequences (wrpkru, syscall…).
    if let Some((at, what)) = sandbox_core::scan(&c.code) {
        panic!(
            "compiled code holds {what:?} at {at:#x}: {:02x?}",
            &c.code[at.saturating_sub(12)..(at + 8).min(c.code.len())]
        );
    }
    let code = mmap(c.code.len().max(1), 7);
    // SAFETY: `code` is a fresh mapping at least that long.
    unsafe { core::ptr::copy_nonoverlapping(c.code.as_ptr(), code, c.code.len()) };
    let mut n = Native { ctx: Ctx::default(), mem: vec![0; (m.mem_max as u64 * PAGE) as usize], module: m, host };
    for d in &m.data {
        n.mem[d.offset as usize..][..d.bytes.len()].copy_from_slice(&d.bytes);
    }
    let mut globals: Vec<u64> = m.globals.iter().map(|g| g.init).collect();
    let table = c.table(m, code as u64);
    let probe = 0u8;
    n.ctx = Ctx {
        mem_base: n.mem.as_mut_ptr() as u64,
        mem_size: m.mem_min as u64 * PAGE,
        globals: globals.as_mut_ptr() as u64,
        table: table.as_ptr() as u64,
        host: bridge as *const () as u64,
        stack_limit: (&probe as *const u8 as u64) - (3 << 20),
        mem_max_pages: m.mem_max as u64,
        ..Ctx::default()
    };
    type Entry = extern "sysv64" fn(*mut Ctx, *const u64, u64, u64) -> u32;
    // SAFETY: offset 0 of the compiled code is the entry trampoline with
    // this signature, and the context points at live memory, globals and
    // table for the whole call.
    let entry: Entry = unsafe { core::mem::transmute(code) };
    let status = entry(&mut n.ctx, args.as_ptr(), args.len() as u64, code as u64 + c.funcs[f as usize] as u64);
    let result = match trap_of(status, n.ctx.result) {
        Some(t) => Err(t),
        None => Ok(m.sig_of(f).unwrap().result.map(|_| n.ctx.result)),
    };
    let size = n.ctx.mem_size as usize;
    n.mem.truncate(size);
    Outcome { result, mem: n.mem, globals }
}

/// Runs `f` on a thread with a big stack.
pub fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(8 << 20).spawn(f).unwrap().join().unwrap()
}
