// SPDX-License-Identifier: MPL-2.0
//! Tests of the validator, the encoding and the reference interpreter.

use cellir::interp::{Host, Instance, NoHost};
use cellir::*;

fn sig(params: &[Ty], result: Option<Ty>) -> Sig {
    Sig { params: params.to_vec(), result }
}

fn block(insts: Vec<Inst>, term: Term) -> Block {
    Block { insts, term }
}

fn bin(op: BinOp, dst: Local, a: Local, b: Local) -> Inst {
    Inst::Bin { op, dst, a, b }
}

fn konst(dst: Local, value: u64) -> Inst {
    Inst::Const { dst, value }
}

fn module(sigs: Vec<Sig>, funcs: Vec<Func>) -> Module {
    let exports = (0..funcs.len()).map(|i| Export { name: format!("f{i}").into_bytes(), func: i as u32 }).collect();
    Module { sigs, funcs, exports, mem_min: 1, mem_max: 4, ..Default::default() }
}

fn run(m: &Module, f: FuncId, args: &[u64]) -> Result<Option<u64>, Trap> {
    let mut inst = Instance::new(m).expect("valid");
    let mut fuel = 1_000_000;
    inst.invoke(f, args, &mut NoHost, &mut fuel)
}

/// fact(n: i64) -> i64, as a loop: locals n, acc, one, zero, cond.
fn factorial() -> Func {
    use Ty::*;
    Func {
        sig: 0,
        locals: vec![I64, I64, I64, I64, I32],
        blocks: vec![
            block(vec![konst(1, 1), konst(2, 1), konst(3, 0)], Term::Jump(1)),
            block(vec![bin(BinOp::GtS, 4, 0, 3)], Term::Branch { cond: 4, then: 2, other: 3 }),
            block(vec![bin(BinOp::Mul, 1, 1, 0), bin(BinOp::Sub, 0, 0, 2)], Term::Jump(1)),
            block(vec![], Term::Return(Some(1))),
        ],
    }
}

/// fib(n: i64) -> i64, recursive.
fn fibonacci() -> Func {
    use Ty::*;
    Func {
        sig: 0,
        locals: vec![I64, I64, I32, I64, I64, I64],
        blocks: vec![
            block(vec![konst(1, 2), bin(BinOp::LtS, 2, 0, 1)], Term::Branch { cond: 2, then: 1, other: 2 }),
            block(vec![], Term::Return(Some(0))),
            block(
                vec![
                    konst(1, 1),
                    bin(BinOp::Sub, 3, 0, 1),
                    Inst::Call { func: 0, args: vec![3], ret: Some(4) },
                    bin(BinOp::Sub, 3, 3, 1),
                    Inst::Call { func: 0, args: vec![3], ret: Some(5) },
                    bin(BinOp::Add, 4, 4, 5),
                ],
                Term::Return(Some(4)),
            ),
        ],
    }
}

#[test]
fn loops_and_recursion() {
    let m = module(vec![sig(&[Ty::I64], Some(Ty::I64))], vec![factorial()]);
    assert_eq!(run(&m, 0, &[20]), Ok(Some(2_432_902_008_176_640_000)));
    assert_eq!(run(&m, 0, &[0]), Ok(Some(1)));
    let m = module(vec![sig(&[Ty::I64], Some(Ty::I64))], vec![fibonacci()]);
    assert_eq!(run(&m, 0, &[20]), Ok(Some(6765)));
}

#[test]
fn fuel_and_depth() {
    let m = module(vec![sig(&[Ty::I64], Some(Ty::I64))], vec![fibonacci()]);
    let mut inst = Instance::new(&m).unwrap();
    let mut fuel = 100;
    assert_eq!(inst.invoke(0, &[30], &mut NoHost, &mut fuel), Err(Trap::Fuel));
    // Unbounded recursion: f() calls f().
    let f = Func {
        sig: 0,
        locals: vec![],
        blocks: vec![block(vec![Inst::Call { func: 0, args: vec![], ret: None }], Term::Return(None))],
    };
    let m = module(vec![sig(&[], None)], vec![f]);
    assert_eq!(run(&m, 0, &[]), Err(Trap::StackExhausted));
}

/// f(op args) for one binary operation on type `ty`.
fn binop(op: BinOp, ty: Ty, a: u64, b: u64) -> Result<Option<u64>, Trap> {
    let r = if op.is_compare() { Ty::I32 } else { ty };
    let f =
        Func { sig: 0, locals: vec![ty, ty, r], blocks: vec![block(vec![bin(op, 2, 0, 1)], Term::Return(Some(2)))] };
    run(&module(vec![sig(&[ty, ty], Some(r))], vec![f]), 0, &[a, b])
}

#[test]
fn arithmetic_matches_rust() {
    let samples32: [u32; 9] = [0, 1, 2, 7, 31, 32, 0x8000_0000, 0xffff_ffff, 0x1234_5678];
    for &a in &samples32 {
        for &b in &samples32 {
            let (sa, sb) = (a as i32, b as i32);
            let ok = |v: u32| Ok(Some(v as u64));
            assert_eq!(binop(BinOp::Add, Ty::I32, a as u64, b as u64), ok(a.wrapping_add(b)));
            assert_eq!(binop(BinOp::Sub, Ty::I32, a as u64, b as u64), ok(a.wrapping_sub(b)));
            assert_eq!(binop(BinOp::Mul, Ty::I32, a as u64, b as u64), ok(a.wrapping_mul(b)));
            assert_eq!(binop(BinOp::Shl, Ty::I32, a as u64, b as u64), ok(a.wrapping_shl(b)));
            assert_eq!(binop(BinOp::ShrS, Ty::I32, a as u64, b as u64), ok(sa.wrapping_shr(b) as u32));
            assert_eq!(binop(BinOp::ShrU, Ty::I32, a as u64, b as u64), ok(a.wrapping_shr(b)));
            assert_eq!(binop(BinOp::Rotl, Ty::I32, a as u64, b as u64), ok(a.rotate_left(b)));
            assert_eq!(binop(BinOp::LtS, Ty::I32, a as u64, b as u64), ok((sa < sb) as u32));
            assert_eq!(binop(BinOp::GeU, Ty::I32, a as u64, b as u64), ok((a >= b) as u32));
            let div = match (b, sa.checked_div(sb)) {
                (0, _) => Err(Trap::DivByZero),
                (_, None) => Err(Trap::Overflow),
                (_, Some(q)) => ok(q as u32),
            };
            assert_eq!(binop(BinOp::DivS, Ty::I32, a as u64, b as u64), div);
            let rem = if b == 0 { Err(Trap::DivByZero) } else { ok(sa.wrapping_rem(sb) as u32) };
            assert_eq!(binop(BinOp::RemS, Ty::I32, a as u64, b as u64), rem);
        }
    }
    assert_eq!(binop(BinOp::DivS, Ty::I64, i64::MIN as u64, u64::MAX), Err(Trap::Overflow));
    assert_eq!(binop(BinOp::RemS, Ty::I64, i64::MIN as u64, u64::MAX), Ok(Some(0)));
    assert_eq!(binop(BinOp::Mul, Ty::I64, u64::MAX, 3), Ok(Some(u64::MAX.wrapping_mul(3))));
}

#[test]
fn unary_ops() {
    use cellir::interp::unary;
    assert_eq!(unary(UnOp::Clz, Ty::I32, 1), 31);
    assert_eq!(unary(UnOp::Clz, Ty::I32, 0), 32);
    assert_eq!(unary(UnOp::Ctz, Ty::I64, 0), 64);
    assert_eq!(unary(UnOp::Extend8, Ty::I32, 0x80), 0xffff_ff80);
    assert_eq!(unary(UnOp::ExtendS, Ty::I32, 0xffff_fffe), u64::MAX - 1);
    assert_eq!(unary(UnOp::ExtendU, Ty::I32, 0xffff_fffe), 0xffff_fffe);
    assert_eq!(unary(UnOp::Wrap, Ty::I64, 0x1_0000_0005), 5);
}

/// store(addr, value: i64) at width w, then load back signed and unsigned.
#[test]
fn memory_access_and_bounds() {
    use Ty::*;
    let f = Func {
        sig: 0,
        locals: vec![I32, I64, I64, I64],
        blocks: vec![block(
            vec![
                Inst::Store { src: 1, addr: 0, offset: 0, width: Width::W16 },
                Inst::Load { dst: 2, addr: 0, offset: 0, width: Width::W16, signed: true },
                Inst::Load { dst: 3, addr: 0, offset: 0, width: Width::W16, signed: false },
                bin(BinOp::Xor, 2, 2, 3),
            ],
            Term::Return(Some(2)),
        )],
    };
    let m = module(vec![sig(&[I32, I64], Some(I64))], vec![f]);
    assert_eq!(run(&m, 0, &[10, 0x8001]), Ok(Some(0xffff_ffff_ffff_8001 ^ 0x8001)));
    assert_eq!(run(&m, 0, &[0xfffe, 1]), Ok(Some(0)), "the last two bytes are in bounds");
    assert_eq!(run(&m, 0, &[0xffff, 1]), Err(Trap::OutOfBounds));
    assert_eq!(run(&m, 0, &[0xffff_ffff, 1]), Err(Trap::OutOfBounds), "no wrap-around");
}

#[test]
fn memory_grow_copy_fill() {
    use Ty::*;
    // grow(delta) -> old size; then fill [0x1fff0, +16) with 7, copy 8 bytes to 0, load u64 at 0.
    let f = Func {
        sig: 0,
        locals: vec![I32, I32, I32, I32, I32, I64],
        blocks: vec![block(
            vec![
                Inst::MemGrow { dst: 1, delta: 0 },
                konst(2, 0x1fff0),
                konst(3, 7),
                konst(4, 16),
                Inst::MemFill { dst: 2, value: 3, len: 4 },
                konst(3, 0),
                konst(4, 8),
                Inst::MemCopy { dst: 3, src: 2, len: 4 },
                Inst::Load { dst: 5, addr: 3, offset: 0, width: Width::W64, signed: false },
            ],
            Term::Return(Some(5)),
        )],
    };
    let m = module(vec![sig(&[I32], Some(I64))], vec![f]);
    assert_eq!(run(&m, 0, &[1]), Ok(Some(0x0707_0707_0707_0707)));
    assert_eq!(run(&m, 0, &[0]), Err(Trap::OutOfBounds), "without growing, the fill is out of bounds");
    assert_eq!(run(&m, 0, &[9]), Err(Trap::OutOfBounds), "growing past the maximum fails");
}

#[test]
fn indirect_calls() {
    use Ty::*;
    let add1 = Func {
        sig: 0,
        locals: vec![I32, I32],
        blocks: vec![block(vec![konst(1, 1), bin(BinOp::Add, 0, 0, 1)], Term::Return(Some(0)))],
    };
    let nothing = Func { sig: 1, locals: vec![], blocks: vec![block(vec![], Term::Return(None))] };
    // call(i, x) = table[i](x)
    let call = Func {
        sig: 2,
        locals: vec![I32, I32, I32],
        blocks: vec![block(
            vec![Inst::CallIndirect { sig: 0, index: 0, args: vec![1], ret: Some(2) }],
            Term::Return(Some(2)),
        )],
    };
    let mut m =
        module(vec![sig(&[I32], Some(I32)), sig(&[], None), sig(&[I32, I32], Some(I32))], vec![add1, nothing, call]);
    m.table = vec![Some(0), Some(1), None];
    assert_eq!(run(&m, 2, &[0, 41]), Ok(Some(42)));
    assert_eq!(run(&m, 2, &[1, 41]), Err(Trap::SigMismatch));
    assert_eq!(run(&m, 2, &[2, 41]), Err(Trap::BadIndirect));
    assert_eq!(run(&m, 2, &[3, 41]), Err(Trap::BadIndirect));
}

struct Echo {
    calls: u32,
}

impl Host for Echo {
    fn call(&mut self, import: u32, name: &[u8], args: &[u64], mem: &mut [u8]) -> Result<Option<u64>, Trap> {
        assert_eq!((import, name), (0, &b"test.write"[..]));
        self.calls += 1;
        let (at, len) = (args[0] as usize, args[1] as usize);
        let s = mem.get_mut(at..at + len).ok_or(Trap::Host(1))?;
        s.reverse();
        Ok(Some(len as u64))
    }
}

#[test]
fn imports_reach_the_host() {
    use Ty::*;
    let f = Func {
        sig: 0,
        locals: vec![I32, I32, I32],
        blocks: vec![block(
            vec![
                konst(0, 0),
                konst(1, 3),
                Inst::Call { func: 0, args: vec![0, 1], ret: Some(2) },
                Inst::Load { dst: 2, addr: 0, offset: 0, width: Width::W8, signed: false },
            ],
            Term::Return(Some(2)),
        )],
    };
    let mut m = module(vec![sig(&[I32, I32], Some(I32))], vec![f]);
    m.imports = vec![Import { name: b"test.write".to_vec(), sig: 0 }];
    m.data = vec![Data { offset: 0, bytes: b"abc".to_vec() }];
    let mut inst = Instance::new(&m).unwrap();
    let mut host = Echo { calls: 0 };
    let mut fuel = 100;
    assert_eq!(inst.invoke(1, &[], &mut host, &mut fuel), Err(Trap::SigMismatch), "wrong argument count");
    let f = Func { sig: 1, ..m.funcs[0].clone() };
    m.sigs.push(sig(&[], Some(I32)));
    m.funcs[0] = Func { locals: vec![I32, I32, I32], ..f };
    let mut inst = Instance::new(&m).unwrap();
    assert_eq!(inst.invoke(1, &[], &mut host, &mut fuel), Ok(Some(b'c' as u64)));
    assert_eq!(host.calls, 1);
}

#[test]
fn validator_rejects() {
    use Ty::*;
    let ok = Func { sig: 0, locals: vec![I32, I64], blocks: vec![block(vec![], Term::Return(None))] };
    let base = module(vec![sig(&[I32], None)], vec![ok.clone()]);
    validate(&base).unwrap();
    let cases: Vec<(&str, Vec<Inst>, Term)> = vec![
        ("mixed types", vec![bin(BinOp::Add, 0, 0, 1)], Term::Return(None)),
        ("constant too big", vec![konst(0, 1 << 32)], Term::Return(None)),
        ("bad local", vec![konst(9, 0)], Term::Return(None)),
        ("bad block", vec![], Term::Jump(5)),
        ("i64 condition", vec![], Term::Branch { cond: 1, then: 0, other: 0 }),
        (
            "i64 address",
            vec![Inst::Load { dst: 0, addr: 1, offset: 0, width: Width::W8, signed: false }],
            Term::Return(None),
        ),
        (
            "load too wide",
            vec![Inst::Load { dst: 0, addr: 0, offset: 0, width: Width::W64, signed: false }],
            Term::Return(None),
        ),
        ("bad global", vec![Inst::GlobalGet { dst: 0, global: 0 }], Term::Return(None)),
        ("bad function", vec![Inst::Call { func: 3, args: vec![], ret: None }], Term::Return(None)),
        ("wrong arguments", vec![Inst::Call { func: 0, args: vec![1], ret: None }], Term::Return(None)),
        ("return value", vec![], Term::Return(Some(0))),
    ];
    for (what, insts, term) in cases {
        let mut m = base.clone();
        m.funcs[0].blocks = vec![block(insts, term)];
        assert!(validate(&m).is_err(), "{what} accepted");
    }
    let mut m = base.clone();
    m.globals = vec![Global { ty: I32, mutable: false, init: 0 }];
    m.funcs[0].blocks = vec![block(vec![Inst::GlobalSet { global: 0, src: 0 }], Term::Return(None))];
    assert!(validate(&m).is_err(), "write to an immutable global");
    let mut m = base.clone();
    m.funcs[0].locals = vec![I64];
    assert!(validate(&m).is_err(), "parameter type");
    let mut m = base.clone();
    m.data = vec![Data { offset: 0xfff0, bytes: vec![0; 32] }];
    assert!(validate(&m).is_err(), "data outside memory");
}

#[test]
fn encoding_round_trips() {
    let mut m = module(
        vec![sig(&[Ty::I64], Some(Ty::I64)), sig(&[], None)],
        vec![factorial(), fibonacci(), Func { sig: 1, locals: vec![], blocks: vec![block(vec![], Term::Trap)] }],
    );
    m.imports = vec![Import { name: b"console.write".to_vec(), sig: 1 }];
    m.globals = vec![Global { ty: Ty::I64, mutable: true, init: u64::MAX }];
    m.data = vec![Data { offset: 16, bytes: b"hello".to_vec() }];
    m.table = vec![None, Some(2)];
    m.funcs[1].blocks[0].insts.push(Inst::Load { dst: 0, addr: 2, offset: 7, width: Width::W32, signed: true });
    m.funcs[1].blocks[0].insts.push(Inst::Un { op: UnOp::Extend32, dst: 0, src: 0 });
    m.funcs[1].blocks[0].insts.push(Inst::CallIndirect { sig: 1, index: 2, args: vec![], ret: None });
    m.funcs[1].blocks.push(block(vec![], Term::Switch { index: 2, targets: vec![0, 1, 2], default: 1 }));
    m.custom = vec![Custom { name: b"fluid.manifest".to_vec(), bytes: b"name=test\n".to_vec() }];
    let bytes = encode(&m);
    assert_eq!(decode(&bytes).as_ref().map(|d| d.custom(b"fluid.manifest")), Ok(Some(&b"name=test\n"[..])));
    assert_eq!(decode(&bytes), Ok(m));
}

/// The decoder must reject, not panic or over-allocate, on any input:
/// every truncation and many byte flips of a real module, and random bytes.
#[test]
fn decoder_is_robust() {
    let m = module(vec![sig(&[Ty::I64], Some(Ty::I64))], vec![factorial(), fibonacci()]);
    let bytes = encode(&m);
    for n in 0..bytes.len() {
        assert!(decode(&bytes[..n]).is_err());
    }
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..20_000 {
        let mut b = bytes.clone();
        for _ in 0..1 + next() % 4 {
            let i = (next() as usize) % b.len();
            b[i] = next() as u8;
        }
        if let Ok(m) = decode(&b) {
            // Whatever decodes either fails validation or runs safely.
            if let Ok(mut inst) = Instance::new(&m) {
                let mut fuel = 10_000;
                let _ = inst.invoke(0, &[5], &mut NoHost, &mut fuel);
            }
        }
    }
    for len in 0..64 {
        let mut b: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        if len >= 5 {
            b[..5].copy_from_slice(b"\0fir\x01");
        }
        let _ = decode(&b);
    }
}
