// SPDX-License-Identifier: MPL-2.0
//! The compiler against the reference interpreter: hand-written programs,
//! every trap, and differential testing on random valid modules. Results,
//! traps, memory and globals must all agree.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cellir::interp::{Host, Instance};
use cellir::*;

mod common;
use common::Outcome;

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

fn interpret(m: &Module, f: FuncId, args: &[u64]) -> Option<Outcome> {
    let mut inst = Instance::new(m).expect("valid");
    let mut fuel = 10_000_000;
    let result = inst.invoke(f, args, &mut Mix, &mut fuel);
    if result == Err(Trap::Fuel) {
        return None;
    }
    Some(Outcome { result, mem: inst.mem, globals: inst.globals })
}

/// Runs both and requires the same outcome. Big native stack so the
/// recursion test reaches the depth limit, not the stack limit.
fn agree(m: &Module, f: FuncId, args: &[u64]) -> Result<Option<u64>, Trap> {
    validate(m).expect("valid");
    let Some(want) = interpret(m, f, args) else { return Err(Trap::Fuel) };
    // Every lowering: unoptimised, optimised for baseline x86-64, and
    // optimised with the extensions this machine has.
    let full = x64::Options { optimise: true, cpu: common::host_cpu() };
    for opts in [x64::Options::UNOPTIMISED, x64::Options::DEFAULT, full] {
        let (m2, args2) = (m.clone(), args.to_vec());
        let got = common::on_big_stack(move || common::run_with(&m2, f, &args2, &mut Mix, &opts));
        assert_eq!(got.result, want.result, "result of f{f}{args:?} with {opts:?} in {m:#?}");
        assert!(got.mem == want.mem, "memory differs with {opts:?}");
        assert_eq!(got.globals, want.globals, "globals differ with {opts:?}");
    }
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
            let load = Inst::Load { dst: g.local(f, ty), addr: a, offset, width, signed };
            // Sometimes a second access through the same address, often
            // one an earlier check covers (`cellir::bounds`).
            if g.below(3) == 0 {
                let again = Inst::Load { dst: g.local(f, ty), addr: a, offset: g.below(12) as u32, width, signed };
                return vec![set, load, again];
            }
            vec![set, load]
        }
        10 | 11 => {
            let (a, set) = addr(g, f);
            let width = g.pick(&encode::WIDTHS[..if ty == I32 { 3 } else { 4 }]);
            let store = Inst::Store { src: g.local(f, ty), addr: a, offset: g.below(8) as u32, width };
            match g.below(4) {
                // The address used again without a new value: whatever an
                // earlier block, a loop or a call left in it.
                0 => vec![store],
                // A derived address: `b = a + c`, then an access through b.
                1 => {
                    let (c, b) = (g.local(f, I32), g.local(f, I32));
                    vec![
                        set,
                        store,
                        Inst::Const { dst: c, value: g.below(16) },
                        Inst::Bin { op: BinOp::Add, dst: b, a, b: c },
                        Inst::Store { src: g.local(f, ty), addr: b, offset: g.below(8) as u32, width },
                    ]
                }
                _ => vec![set, store],
            }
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
    let mut assigned = 0;
    let (mut inlined, mut compared) = (0, 0);
    let (mut checks, mut covered) = (0, 0);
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
        // Every allocation passes its own validation.
        for func in &m.funcs {
            let n = m.sigs[func.sig as usize].params.len();
            let al = regalloc::allocate(func, n);
            assert_eq!(regalloc::check(func, n, &al), Ok(()), "allocation rejected for {func:#?}: {al:?}");
            assigned += al.locs.iter().filter(|l| matches!(l, regalloc::Loc::Reg(_))).count();
        }
        for func in &m.funcs {
            let r = cellir::bounds::redundant(func);
            let accesses = func.blocks.iter().flat_map(|b| &b.insts);
            checks += accesses.filter(|i| matches!(i, Inst::Load { .. } | Inst::Store { .. })).count();
            covered += r.iter().flatten().filter(|x| **x).count();
        }
        let f = (m.imports.len() + m.funcs.len() - 1) as u32;
        let s = m.sig_of(f).unwrap().clone();
        // The IR optimiser's output, run by the interpreter, must agree
        // with the original too, except after a trap on call depth: an
        // inlined call does not count, so the optimised code gets further.
        let mut exported = m.clone();
        exported.exports.push(Export { name: b"f".to_vec(), func: f });
        let (o, st) = opt::optimise(exported.clone(), &opt::Profile::DEFAULT);
        validate(&o).unwrap_or_else(|e| panic!("optimised module invalid: {e:?} in {o:#?} from {exported:#?}"));
        inlined += st.inlined;
        let of = o.export(b"f").expect("export kept");
        for _ in 0..3 {
            let args: Vec<u64> = s.params.iter().map(|t| g.value(*t)).collect();
            let want = interpret(&m, f, &args);
            match agree(&m, f, &args) {
                Ok(_) => stats[0] += 1,
                Err(_) => stats[1] += 1,
            }
            if let Some(want) = want.filter(|w| w.result != Err(Trap::StackExhausted)) {
                let got = interpret(&o, of, &args).expect("optimised code ran out of fuel");
                assert_eq!(got.result, want.result, "optimised result of f{args:?}: {o:#?} from {m:#?}");
                assert!(got.mem == want.mem, "optimised memory differs");
                assert_eq!(got.globals, want.globals, "optimised globals differ: {o:#?} from {m:#?}");
                compared += 1;
            }
        }
        let _ = round;
    }
    eprintln!("differential: {} returned, {} trapped; {assigned} locals in registers", stats[0], stats[1]);
    assert!(assigned > 1000, "the allocator must use registers");
    eprintln!("differential: IR optimiser: {inlined} calls inlined, {compared} runs compared");
    assert!(inlined > 100 && compared > 1000, "the optimiser must be exercised");
    assert!(stats[0] > 500 && stats[1] > 500, "both outcomes must be well covered: {stats:?}");
    eprintln!("differential: {covered} of {checks} bounds checks left out as covered by earlier ones");
    assert!(covered > 500, "bounds-check removal must be exercised");
}

/// The sandbox host (`rt::sandbox`) fills in the same context the
/// compiled code reads.
#[test]
fn sandbox_context_layout_matches() {
    use cellir::x64::Ctx;
    use core::mem::{offset_of, size_of};
    use rt::sandbox::Ctx as Host;
    assert_eq!(size_of::<Host>(), size_of::<Ctx>());
    let pairs = [
        (offset_of!(Host, mem_base), offset_of!(Ctx, mem_base)),
        (offset_of!(Host, mem_size), offset_of!(Ctx, mem_size)),
        (offset_of!(Host, globals), offset_of!(Ctx, globals)),
        (offset_of!(Host, table), offset_of!(Ctx, table)),
        (offset_of!(Host, host), offset_of!(Ctx, host)),
        (offset_of!(Host, saved_rsp), offset_of!(Ctx, saved_rsp)),
        (offset_of!(Host, result), offset_of!(Ctx, result)),
        (offset_of!(Host, depth), offset_of!(Ctx, depth)),
        (offset_of!(Host, stack_limit), offset_of!(Ctx, stack_limit)),
        (offset_of!(Host, mem_max_pages), offset_of!(Ctx, mem_max_pages)),
        (offset_of!(Host, fused_op), offset_of!(Ctx, fused_op)),
        (offset_of!(Host, aux), offset_of!(Ctx, aux)),
        (offset_of!(Host, fused_in), offset_of!(Ctx, fused_in)),
    ];
    for (h, c) in pairs {
        assert_eq!(h, c);
    }
    assert_eq!(size_of::<cellir::x64::Entry>(), 16);
    use cellir::x64::code;
    let names = rt::sandbox::trap::NAMES;
    for (c, t) in [
        (code::UNREACHABLE, Trap::Unreachable),
        (code::OUT_OF_BOUNDS, Trap::OutOfBounds),
        (code::DIV_BY_ZERO, Trap::DivByZero),
        (code::OVERFLOW, Trap::Overflow),
        (code::BAD_INDIRECT, Trap::BadIndirect),
        (code::SIG_MISMATCH, Trap::SigMismatch),
        (code::STACK_EXHAUSTED, Trap::StackExhausted),
    ] {
        assert_eq!(cellir::x64::trap_of(c, 0), Some(t));
        assert!(!names[c as usize].is_empty());
    }
    assert_eq!(code::HOST, rt::sandbox::trap::HOST);
}

/// Only locals some path reads before writing are cleared, and the code
/// still sees zero in them.
#[test]
fn clears_only_locals_read_before_written() {
    use Inst::*;
    // l0: param. l1 written before every read. l2 written on one branch only,
    // then read. l3 counts up in a loop from its implicit zero.
    let blocks = vec![
        Block { insts: vec![Const { dst: 1, value: 5 }], term: Term::Branch { cond: 0, then: 1, other: 2 } },
        Block { insts: vec![Copy { dst: 2, src: 1 }], term: Term::Jump(2) },
        Block {
            insts: vec![
                Const { dst: 5, value: 1 },
                Bin { op: BinOp::Add, dst: 3, a: 3, b: 5 },
                Bin { op: BinOp::LtU, dst: 4, a: 3, b: 1 },
            ],
            term: Term::Branch { cond: 4, then: 2, other: 3 },
        },
        Block { insts: vec![Bin { op: BinOp::Add, dst: 3, a: 3, b: 2 }], term: Term::Return(Some(3)) },
    ];
    let m = one(vec![Ty::I32, Ty::I64, Ty::I64, Ty::I64, Ty::I32, Ty::I64], sig(&[Ty::I32], Some(Ty::I64)), blocks);
    assert_eq!(cellir::x64::read_before_write(&m.funcs[0], 1), vec![2, 3]);
    for arg in [0, 1] {
        agree(&m, 0, &[arg]).unwrap();
    }
}

/// The allocation validator rejects a planted allocator bug: two locals
/// live at the same time put in one register.
#[test]
fn validator_rejects_clashing_homes() {
    use Ty::*;
    use regalloc::{Loc, Reject};
    // f(a, b) = (a + 1) * (b + 2): t1 and t2 are live together.
    let f = Func {
        sig: 0,
        locals: vec![I64, I64, I64, I64, I64, I64, I64],
        blocks: vec![Block {
            insts: vec![
                Inst::Const { dst: 2, value: 1 },
                Inst::Const { dst: 3, value: 2 },
                Inst::Bin { op: BinOp::Add, dst: 4, a: 0, b: 2 },
                Inst::Bin { op: BinOp::Add, dst: 5, a: 1, b: 3 },
                Inst::Bin { op: BinOp::Mul, dst: 6, a: 4, b: 5 },
            ],
            term: Term::Return(Some(6)),
        }],
    };
    let good = regalloc::allocate(&f, 2);
    assert_eq!(regalloc::check(&f, 2, &good), Ok(()));
    assert_eq!(good.locs[2], Loc::Const(1), "constants are rematerialised");
    let mut bad = good.clone();
    bad.locs[5] = bad.locs[4];
    assert!(matches!(regalloc::check(&f, 2, &bad), Err(Reject::Clash { .. })), "{bad:?}");
    // A parameter overwritten before its last use.
    let mut bad = good.clone();
    bad.locs[4] = Loc::Param(1);
    assert!(regalloc::check(&f, 2, &bad).is_err());
    // A register the prologue does not save.
    let mut bad = good.clone();
    bad.saved.clear();
    assert_eq!(regalloc::check(&f, 2, &bad), Err(Reject::UnsavedRegister));
    // A constant that is not one.
    let mut bad = good;
    bad.locs[4] = Loc::Const(7);
    assert_eq!(regalloc::check(&f, 2, &bad), Err(Reject::BadConstant));
}

/// Small constant-length copies and fills become loads and stores in the
/// IR optimiser; overlap, traps and the memory left behind by a trap must
/// not change.
#[test]
fn optimiser_small_copies_keep_semantics() {
    use Ty::*;
    let mut cases = 0;
    for len in [1u64, 2, 3, 7, 8, 9, 15, 16, 31, 32, 33, 63, 64] {
        for (dst, src) in [(0u64, 8u64), (8, 0), (3, 5), (100, 100), (65530, 0), (0, 65530), (65536 - len, 70)] {
            for fill in [false, true] {
                // f(): fill memory with a pattern, then copy or fill.
                let mut insts = vec![
                    Inst::Const { dst: 0, value: dst },
                    Inst::Const { dst: 1, value: src },
                    Inst::Const { dst: 2, value: len },
                    Inst::Const { dst: 3, value: 0x1ab },
                ];
                insts.push(if fill {
                    Inst::MemFill { dst: 0, value: 3, len: 2 }
                } else {
                    Inst::MemCopy { dst: 0, src: 1, len: 2 }
                });
                let mut m =
                    one(vec![I32, I32, I32, I32], sig(&[], None), vec![Block { insts, term: Term::Return(None) }]);
                m.mem_max = 1;
                m.data = vec![Data { offset: 0, bytes: (0..200u32).map(|i| (i * 7 + 1) as u8).collect() }];
                m.exports.push(Export { name: b"f".to_vec(), func: 0 });
                let (o, _) = opt::optimise(m.clone(), &opt::Profile::DEFAULT);
                validate(&o).expect("valid");
                assert!(
                    !o.funcs[0]
                        .blocks
                        .iter()
                        .flat_map(|b| &b.insts)
                        .any(|i| matches!(i, Inst::MemCopy { .. } | Inst::MemFill { .. })),
                    "len {len} not expanded"
                );
                let want = interpret(&m, 0, &[]).unwrap();
                let got = interpret(&o, 0, &[]).unwrap();
                assert_eq!(got, want, "len {len} dst {dst} src {src} fill {fill}");
                agree(&o, 0, &[]).ok();
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 13 * 7 * 2);
}

/// Code over 331 KiB: every forward jump from a 256-byte span to trap
/// stubs at the end would have a displacement of 0x50fxx, which holds
/// `0f 05` (`syscall`), more than padding can move away. The stubs come
/// first, so every trap jump is backwards.
#[test]
fn large_code_holds_no_forbidden_sequence() {
    use cellir::x64::{Options, compile_with};
    let f = Func {
        sig: 0,
        locals: vec![Ty::I32, Ty::I64],
        blocks: vec![Block {
            insts: (0..3000u32)
                .map(|i| Inst::Load { dst: 1, addr: 0, offset: i * 8, width: Width::W64, signed: false })
                .collect(),
            term: Term::Return(None),
        }],
    };
    let m = Module {
        sigs: vec![Sig { params: vec![Ty::I32], result: None }],
        funcs: vec![f; 12],
        mem_min: 1,
        mem_max: 1,
        ..Default::default()
    };
    validate(&m).unwrap();
    let c = compile_with(&m, &[], &Options::UNOPTIMISED);
    assert!(c.code.len() > 0x51000, "{} bytes", c.code.len());
    assert_eq!(sandbox_core::scan(&c.code), None);
}
