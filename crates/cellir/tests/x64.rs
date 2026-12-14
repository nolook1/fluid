// SPDX-License-Identifier: MPL-2.0
//! The compiler against the reference interpreter: hand-written programs,
//! every trap, and differential testing on random valid modules. Results,
//! traps, memory and globals must all agree.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cellir::interp::{Host, Instance};
use cellir::x64::{Ctx, compile, trap_of};
use cellir::*;

/// Anonymous memory with the given protection, by raw system call.
fn mmap(len: usize, prot: u64) -> *mut u8 {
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

/// The deterministic import both sides use: `test.mix(a: i64, b: i32) -> i64`.
/// It also flips byte 0 of memory, so both must pass the same memory.
fn mix(args: &[u64], mem: &mut [u8]) -> Result<Option<u64>, Trap> {
    if args[0] & 0xff == 0x5a {
        return Err(Trap::Host(9));
    }
    if let Some(b) = mem.first_mut() {
        *b ^= 1;
    }
    Ok(Some(args[0].wrapping_mul(31).wrapping_add(args[1])))
}

struct Mix;

impl Host for Mix {
    fn call(&mut self, _: u32, _: &[u8], args: &[u64], mem: &mut [u8]) -> Result<Option<u64>, Trap> {
        mix(args, mem)
    }
}

#[repr(C)]
struct Native {
    ctx: Ctx,
    mem: Vec<u8>,
}

extern "sysv64" fn host(ctx: *mut Ctx, _import: u32, args: *const u64, n: u32) -> u32 {
    // SAFETY: ctx is the first field of the Native that `run` passed in,
    // and the compiled stub passes `n` arguments at `args`.
    let (native, args) = unsafe { (&mut *(ctx as *mut Native), core::slice::from_raw_parts(args, n as usize)) };
    let size = native.ctx.mem_size as usize;
    match mix(args, &mut native.mem[..size]) {
        Ok(v) => {
            native.ctx.result = v.unwrap_or(0);
            0
        }
        Err(Trap::Host(c)) => {
            native.ctx.result = c as u64;
            x64::code::HOST
        }
        Err(_) => unreachable!(),
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    result: Result<Option<u64>, Trap>,
    mem: Vec<u8>,
    globals: Vec<u64>,
}

fn interpret(m: &Module, f: FuncId, args: &[u64]) -> Option<Outcome> {
    let mut inst = Instance::new(m).expect("valid");
    let mut fuel = 10_000_000;
    let result = inst.invoke(f, args, &mut Mix, &mut fuel);
    if result == Err(Trap::Fuel) {
        return None;
    }
    Some(Outcome { result, mem: inst.mem, globals: inst.globals })
}

fn native(m: &Module, f: FuncId, args: &[u64]) -> Outcome {
    let c = compile(m);
    let code = mmap(c.code.len().max(1), 7);
    // SAFETY: `code` is a fresh mapping at least that long.
    unsafe { core::ptr::copy_nonoverlapping(c.code.as_ptr(), code, c.code.len()) };
    let mut n = Native { ctx: Ctx::default(), mem: vec![0; (m.mem_max as u64 * PAGE) as usize] };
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
        host: host as *const () as u64,
        stack_limit: (&probe as *const u8 as u64) - (6 << 20),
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

/// Runs both and requires the same outcome. Big native stack so the
/// recursion test reaches the depth limit, not the stack limit.
fn agree(m: &Module, f: FuncId, args: &[u64]) -> Result<Option<u64>, Trap> {
    validate(m).expect("valid");
    let Some(want) = interpret(m, f, args) else { return Err(Trap::Fuel) };
    let (m2, args2) = (m.clone(), args.to_vec());
    let got =
        std::thread::Builder::new().stack_size(8 << 20).spawn(move || native(&m2, f, &args2)).unwrap().join().unwrap();
    assert_eq!(got.result, want.result, "result of f{f}{args:?} in {m:#?}");
    assert!(got.mem == want.mem, "memory differs");
    assert_eq!(got.globals, want.globals, "globals differ");
    want.result
}

fn sig(params: &[Ty], result: Option<Ty>) -> Sig {
    Sig { params: params.to_vec(), result }
}

fn one(locals: Vec<Ty>, s: Sig, blocks: Vec<Block>) -> Module {
    Module { sigs: vec![s], funcs: vec![Func { sig: 0, locals, blocks }], mem_min: 1, mem_max: 2, ..Default::default() }
}

#[test]
fn hand_written() {
    use Ty::*;
    // Loop: sum of 1..=n.
    let m = one(
        vec![I64, I64, I64, I32],
        sig(&[I64], Some(I64)),
        vec![
            Block { insts: vec![Inst::Const { dst: 2, value: 1 }], term: Term::Jump(1) },
            Block {
                insts: vec![Inst::Const { dst: 3, value: 0 }, Inst::Un { op: UnOp::Eqz, dst: 3, src: 0 }],
                term: Term::Branch { cond: 3, then: 3, other: 2 },
            },
            Block {
                insts: vec![
                    Inst::Bin { op: BinOp::Add, dst: 1, a: 1, b: 0 },
                    Inst::Bin { op: BinOp::Sub, dst: 0, a: 0, b: 2 },
                ],
                term: Term::Jump(1),
            },
            Block { insts: vec![], term: Term::Return(Some(1)) },
        ],
    );
    assert_eq!(agree(&m, 0, &[100_000]), Ok(Some(5_000_050_000)));
    // Unbounded recursion stops at the depth limit on both.
    let m = one(
        vec![],
        sig(&[], None),
        vec![Block { insts: vec![Inst::Call { func: 0, args: vec![], ret: None }], term: Term::Return(None) }],
    );
    assert_eq!(agree(&m, 0, &[]), Err(Trap::StackExhausted));
}

#[test]
fn every_binary_and_unary_op() {
    use encode::{BIN_OPS, UN_OPS};
    let vals = [
        0u64,
        1,
        2,
        3,
        31,
        32,
        63,
        64,
        0x7fff_ffff,
        0x8000_0000,
        0xffff_ffff,
        1 << 63,
        u64::MAX,
        0x0123_4567_89ab_cdef,
    ];
    for ty in [Ty::I32, Ty::I64] {
        for op in BIN_OPS {
            let r = if op.is_compare() { Ty::I32 } else { ty };
            let m = one(
                vec![ty, ty, r],
                sig(&[ty, ty], Some(r)),
                vec![Block { insts: vec![Inst::Bin { op, dst: 2, a: 0, b: 1 }], term: Term::Return(Some(2)) }],
            );
            for a in vals {
                for b in vals {
                    let _ = agree(&m, 0, &[a & ty.mask(), b & ty.mask()]);
                }
            }
        }
        for op in UN_OPS {
            let r = match op {
                UnOp::Eqz | UnOp::Wrap => Ty::I32,
                UnOp::ExtendS | UnOp::ExtendU => Ty::I64,
                _ => ty,
            };
            let m = one(
                vec![ty, r],
                sig(&[ty], Some(r)),
                vec![Block { insts: vec![Inst::Un { op, dst: 1, src: 0 }], term: Term::Return(Some(1)) }],
            );
            if validate(&m).is_err() {
                continue;
            }
            for a in vals {
                let _ = agree(&m, 0, &[a & ty.mask()]);
            }
        }
    }
}

/// A small generator of random valid modules whose functions always
/// terminate: blocks only jump forwards and functions only call earlier
/// ones.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
    fn value(&mut self, ty: Ty) -> u64 {
        let v = match self.below(6) {
            0 => 0,
            1 => 1,
            2 => u64::MAX,
            3 => 1 << (self.below(64)),
            4 => self.below(300),
            _ => self.next(),
        };
        v & ty.mask()
    }
    fn local(&mut self, f: &Func, ty: Ty) -> Local {
        let ls: Vec<Local> = (0..f.locals.len() as u32).filter(|l| f.locals[*l as usize] == ty).collect();
        self.pick(&ls)
    }
}

const MEM_PAGES: u32 = 1;

fn random_module(g: &mut Gen) -> Module {
    use Ty::*;
    let mut m = Module {
        sigs: vec![
            sig(&[I64, I32], Some(I64)),
            sig(&[I32], Some(I32)),
            sig(&[], None),
            sig(&[I64, I64], Some(I32)),
            sig(&[I32], Some(I32)),
        ],
        imports: vec![Import { name: b"test.mix".to_vec(), sig: 0 }],
        globals: vec![
            Global { ty: I32, mutable: true, init: 5 },
            Global { ty: I64, mutable: true, init: g.next() },
            Global { ty: I64, mutable: false, init: 77 },
            Global { ty: I64, mutable: true, init: 0 },
        ],
        mem_min: MEM_PAGES,
        mem_max: MEM_PAGES + 1,
        data: vec![Data { offset: 0, bytes: (0..256).map(|_| g.next() as u8).collect() }],
        ..Default::default()
    };
    let nfuncs = 2 + g.below(4) as usize;
    for i in 0..nfuncs {
        let s = g.below(m.sigs.len() as u64) as u32;
        let mut locals = m.sigs[s as usize].params.clone();
        locals.extend([I32, I32, I64, I64]);
        for _ in 0..g.below(6) {
            locals.push(if g.below(2) == 0 { I32 } else { I64 });
        }
        // Two scratch locals for the trace (see `traced`).
        locals.extend([I64, I64]);
        let mut f = Func { sig: s, locals, blocks: vec![] };
        let nblocks = 1 + g.below(5) as u32;
        let id = m.imports.len() as u32 + i as u32;
        for b in 0..nblocks {
            let mut insts = vec![];
            for _ in 0..g.below(10) {
                let new = random_inst(g, &m, &f, id);
                traced(&mut insts, new, &f);
            }
            let result = m.sigs[s as usize].result;
            let ret = Term::Return(result.map(|t| g.local(&f, t)));
            let later = |g: &mut Gen| b + 1 + g.below((nblocks - b - 1) as u64) as u32;
            let term = if b + 1 == nblocks {
                if g.below(20) == 0 { Term::Trap } else { ret }
            } else {
                match g.below(4) {
                    0 => Term::Jump(later(g)),
                    1 => Term::Branch { cond: g.local(&f, I32), then: later(g), other: later(g) },
                    2 => {
                        let targets = (0..g.below(4)).map(|_| later(g)).collect();
                        Term::Switch { index: g.local(&f, I32), targets, default: later(g) }
                    }
                    _ => ret,
                }
            };
            f.blocks.push(Block { insts, term });
        }
        m.funcs.push(f);
    }
    let total = (m.imports.len() + m.funcs.len()) as u64;
    m.table = (0..4).map(|_| if g.below(5) == 0 { None } else { Some(g.below(total) as u32) }).collect();
    m
}

/// The global every computed value is folded into, so a wrong value
/// shows up in the outcome even if the program never uses it again.
const TRACE: u32 = 3;

/// Appends `new`, and after each instruction that writes a local,
/// `trace = rotl(trace, 5) ^ value`.
fn traced(out: &mut Vec<Inst>, new: Vec<Inst>, f: &Func) {
    let n = f.locals.len() as u32;
    let (t1, t2) = (n - 2, n - 1);
    for inst in new {
        let dst = match &inst {
            Inst::Un { dst, .. }
            | Inst::Bin { dst, .. }
            | Inst::Select { dst, .. }
            | Inst::Load { dst, .. }
            | Inst::GlobalGet { dst, .. }
            | Inst::MemSize { dst }
            | Inst::MemGrow { dst, .. } => Some(*dst),
            Inst::Call { ret, .. } | Inst::CallIndirect { ret, .. } => *ret,
            _ => None,
        };
        out.push(inst);
        let Some(d) = dst else { continue };
        out.push(Inst::Const { dst: t2, value: 5 });
        out.push(Inst::GlobalGet { dst: t1, global: TRACE });
        out.push(Inst::Bin { op: BinOp::Rotl, dst: t1, a: t1, b: t2 });
        if f.locals[d as usize] == Ty::I32 {
            out.push(Inst::Un { op: UnOp::ExtendU, dst: t2, src: d });
            out.push(Inst::Bin { op: BinOp::Xor, dst: t1, a: t1, b: t2 });
        } else {
            out.push(Inst::Bin { op: BinOp::Xor, dst: t1, a: t1, b: d });
        }
        out.push(Inst::GlobalSet { global: TRACE, src: t1 });
    }
}

fn random_inst(g: &mut Gen, m: &Module, f: &Func, me: FuncId) -> Vec<Inst> {
    use Ty::*;
    let ty = if g.below(2) == 0 { I32 } else { I64 };
    let mem_len = MEM_PAGES as u64 * PAGE;
    let addr = |g: &mut Gen, f: &Func| {
        let a = g.local(f, I32);
        // Mostly near the end of memory, to hit both sides of the bound.
        let v = match g.below(4) {
            0 => g.value(I32),
            1 => g.below(48),
            _ => mem_len - 16 + g.below(32),
        };
        (a, Inst::Const { dst: a, value: v & 0xffff_ffff })
    };
    match g.below(16) {
        0 | 1 => vec![Inst::Const { dst: g.local(f, ty), value: g.value(ty) }],
        2 => vec![Inst::Copy { dst: g.local(f, ty), src: g.local(f, ty) }],
        3 => {
            let op = g.pick(&encode::UN_OPS);
            let (s, d) = match op {
                UnOp::Eqz => (ty, I32),
                UnOp::Wrap => (I64, I32),
                UnOp::ExtendS | UnOp::ExtendU => (I32, I64),
                UnOp::Extend32 => (I64, I64),
                _ => (ty, ty),
            };
            vec![Inst::Un { op, dst: g.local(f, d), src: g.local(f, s) }]
        }
        4..=6 => {
            let op = g.pick(&encode::BIN_OPS);
            let d = if op.is_compare() { I32 } else { ty };
            vec![Inst::Bin { op, dst: g.local(f, d), a: g.local(f, ty), b: g.local(f, ty) }]
        }
        7 => vec![Inst::Select { dst: g.local(f, ty), cond: g.local(f, I32), a: g.local(f, ty), b: g.local(f, ty) }],
        8 | 9 => {
            let (a, set) = addr(g, f);
            let width = g.pick(&encode::WIDTHS[..if ty == I32 { 3 } else { 4 }]);
            let signed = width.bytes() < ty.bytes() && g.below(2) == 0;
            let offset = if g.below(3) == 0 { g.below(40) as u32 } else { 0 };
            vec![set, Inst::Load { dst: g.local(f, ty), addr: a, offset, width, signed }]
        }
        10 | 11 => {
            let (a, set) = addr(g, f);
            let width = g.pick(&encode::WIDTHS[..if ty == I32 { 3 } else { 4 }]);
            vec![set, Inst::Store { src: g.local(f, ty), addr: a, offset: g.below(8) as u32, width }]
        }
        12 => {
            let gl = g.below(4) as u32;
            let t = m.globals[gl as usize].ty;
            if g.below(2) == 0 || !m.globals[gl as usize].mutable {
                vec![Inst::GlobalGet { dst: g.local(f, t), global: gl }]
            } else {
                vec![Inst::GlobalSet { global: gl, src: g.local(f, t) }]
            }
        }
        13 => {
            let (d, s, l) = (g.local(f, I32), g.local(f, I32), g.local(f, I32));
            let mut v = vec![
                Inst::Const { dst: d, value: if g.below(2) == 0 { g.below(mem_len + 8) } else { 64 + g.below(32) } },
                // Often an overlapping source, in either direction.
                Inst::Const { dst: s, value: if g.below(2) == 0 { g.below(mem_len + 8) } else { 64 + g.below(32) } },
                Inst::Const { dst: l, value: g.below(64) },
            ];
            v.push(match g.below(4) {
                0 => Inst::MemFill { dst: d, value: s, len: l },
                1 => Inst::MemGrow { dst: d, delta: l },
                2 => Inst::MemSize { dst: d },
                _ => Inst::MemCopy { dst: d, src: s, len: l },
            });
            v
        }
        _ => {
            // A call to an import or an earlier function, or an indirect call.
            let callee = g.below(me as u64) as u32;
            let s = m.sig_of(callee).unwrap().clone();
            let args = s.params.iter().map(|t| g.local(f, *t)).collect();
            let ret = s.result.map(|t| g.local(f, t));
            if g.below(3) == 0 {
                // Indirect calls are only safe from recursion when every
                // table entry is an earlier function; check that here.
                let idx = g.local(f, I32);
                let k = g.below(5);
                let entry = m.table.get(k as usize).copied().flatten();
                if m.table.is_empty() || entry.is_some_and(|e| e < me) {
                    // Equal signatures under different indices must match.
                    let same: Vec<u32> = (0..m.sigs.len() as u32).filter(|i| m.sigs[*i as usize] == s).collect();
                    let si = g.pick(&same);
                    return vec![
                        Inst::Const { dst: idx, value: k },
                        Inst::CallIndirect { sig: si, index: idx, args, ret },
                    ];
                }
            }
            vec![Inst::Call { func: callee, args, ret }]
        }
    }
}

#[test]
fn differential() {
    let mut g = Gen(0x2545_f491_4f6c_dd1d);
    let mut stats = [0usize; 2];
    for round in 0..1500 {
        let mut m = random_module(&mut g);
        // Tables are drawn after the functions; regenerate the bodies once
        // so indirect calls can see the table.
        let table = m.table.clone();
        m.funcs.clear();
        let mut g2 = Gen(g.next() | 1);
        let fresh = random_module(&mut g2);
        m.funcs = fresh.funcs;
        m.sigs = fresh.sigs;
        m.table = table.into_iter().map(|e| e.filter(|f| (*f as usize) < 1 + m.funcs.len())).collect();
        if validate(&m).is_err() {
            continue;
        }
        let f = (m.imports.len() + m.funcs.len() - 1) as u32;
        let s = m.sig_of(f).unwrap().clone();
        for _ in 0..3 {
            let args: Vec<u64> = s.params.iter().map(|t| g.value(*t)).collect();
            match agree(&m, f, &args) {
                Ok(_) => stats[0] += 1,
                Err(_) => stats[1] += 1,
            }
        }
        let _ = round;
    }
    eprintln!("differential: {} returned, {} trapped", stats[0], stats[1]);
    assert!(stats[0] > 500 && stats[1] > 500, "both outcomes must be well covered: {stats:?}");
}
