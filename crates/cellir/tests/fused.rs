// SPDX-License-Identifier: MPL-2.0
//! The fused rung's calls (Phase 8): a caller compiled with a link to a
//! callee calls the callee's compiled code directly, in the callee's own
//! memory, and a trap in the callee unwinds the caller's whole call.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cellir::x64::{Ctx, Link, compile, compile_fused, trap_of};
use cellir::*;

#[allow(dead_code)]
mod common;

const EP: u64 = 7;
const BADGE: u64 = 40;

fn sig(params: &[Ty], result: Option<Ty>) -> Sig {
    Sig { params: params.to_vec(), result }
}

/// Callee: `fluid_op(badge, label, w0, w1, w2, w3)`. Label 1 stores w0 at
/// address 0 of its memory and returns badge + w0 + w3 with status 1;
/// label 2 traps (a crash inside the fused call).
fn callee() -> Module {
    use Ty::*;
    let mut locals = vec![I64; 6];
    locals.extend([I64, I32, I64, I32]);
    let (sum, zero, status, is2) = (6, 7, 8, 9);
    Module {
        sigs: vec![sig(&[I64], None), sig(&[I64; 6], Some(I64))],
        imports: vec![Import { name: b"fluid_aux_set".to_vec(), sig: 0 }],
        funcs: vec![Func {
            sig: 1,
            locals,
            blocks: vec![
                Block {
                    insts: vec![
                        Inst::Const { dst: sum, value: 2 },
                        Inst::Bin { op: BinOp::Eq, dst: is2, a: 1, b: sum },
                    ],
                    term: Term::Branch { cond: is2, then: 2, other: 1 },
                },
                Block {
                    insts: vec![
                        Inst::Const { dst: zero, value: 0 },
                        Inst::Store { src: 2, addr: zero, offset: 0, width: Width::W64 },
                        Inst::Bin { op: BinOp::Add, dst: sum, a: 0, b: 2 },
                        Inst::Bin { op: BinOp::Add, dst: sum, a: sum, b: 5 },
                        Inst::Const { dst: status, value: 1 },
                        Inst::Call { func: 0, args: vec![status], ret: None },
                    ],
                    term: Term::Return(Some(sum)),
                },
                Block { insts: vec![], term: Term::Trap },
            ],
        }],
        mem_min: 1,
        mem_max: 1,
        exports: vec![Export { name: b"fluid_op".to_vec(), func: 1 }],
        ..Default::default()
    }
}

/// Caller: `f(ep, label, w0)` calls `fluid_fused(ep, label, w0, 0, 0, 5)`
/// and returns value + 1000 * status. It also writes 99 at address 0 of
/// its own memory first, which the callee must not see.
fn caller() -> Module {
    use Ty::*;
    let mut locals = vec![I64; 3];
    locals.extend([I64, I64, I64, I64, I32]);
    let (zero, five, value, status, addr) = (3, 4, 5, 6, 7);
    Module {
        sigs: vec![sig(&[I64; 6], Some(I64)), sig(&[], Some(I64)), sig(&[I64; 3], Some(I64))],
        imports: vec![
            Import { name: b"fluid_fused".to_vec(), sig: 0 },
            Import { name: b"fluid_aux_get".to_vec(), sig: 1 },
        ],
        funcs: vec![Func {
            sig: 2,
            locals,
            blocks: vec![Block {
                insts: vec![
                    Inst::Const { dst: addr, value: 0 },
                    Inst::Const { dst: value, value: 99 },
                    Inst::Store { src: value, addr, offset: 0, width: Width::W64 },
                    Inst::Const { dst: zero, value: 0 },
                    Inst::Const { dst: five, value: 5 },
                    Inst::Call { func: 0, args: vec![0, 1, 2, zero, zero, five], ret: Some(value) },
                    Inst::Call { func: 1, args: vec![], ret: Some(status) },
                    Inst::Const { dst: zero, value: 1000 },
                    Inst::Bin { op: BinOp::Mul, dst: status, a: status, b: zero },
                    Inst::Bin { op: BinOp::Add, dst: value, a: value, b: status },
                ],
                term: Term::Return(Some(value)),
            }],
        }],
        mem_min: 1,
        mem_max: 1,
        ..Default::default()
    }
}

/// The host side of `fluid_fused` when the link does not apply: "not fused".
extern "sysv64" fn host(ctx: *mut Ctx, _import: u32, _args: *const u64, _n: u32) -> u32 {
    // SAFETY: the compiled code passes its own live context.
    unsafe {
        (*ctx).result = 0;
        (*ctx).aux = 0;
    }
    0
}

type Entry = extern "sysv64" fn(*mut Ctx, *const u64, u64, u64) -> u32;

fn load(code: &[u8]) -> u64 {
    let at = common::mmap(code.len(), 7);
    // SAFETY: a fresh mapping at least that long.
    unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len()) };
    at as u64
}

#[test]
fn fused_calls_go_straight_to_the_callee() {
    common::on_big_stack(|| {
        let (cm, km) = (caller(), callee());
        validate(&cm).expect("caller valid");
        validate(&km).expect("callee valid");
        let k = compile(&km);
        let kcode = load(&k.code);
        let mut kmem = vec![0u8; PAGE as usize];
        let probe = 0u8;
        let limit = (&probe as *const u8 as u64) - (3 << 20);
        let mut kctx = Box::new(Ctx {
            mem_base: kmem.as_mut_ptr() as u64,
            mem_size: PAGE,
            host: host as *const () as u64,
            stack_limit: 1, // its own thread's: must not apply in a fused call
            mem_max_pages: 1,
            fused_op: kcode + k.funcs[1] as u64,
            ..Ctx::default()
        });
        let link = Link { ep: EP, ctx: &mut *kctx as *mut Ctx as u64, badge: BADGE };
        let c = compile_fused(&cm, &[link]);
        let ccode = load(&c.code);
        let mut cmem = vec![0u8; PAGE as usize];
        let mut cctx = Ctx {
            mem_base: cmem.as_mut_ptr() as u64,
            mem_size: PAGE,
            host: host as *const () as u64,
            stack_limit: limit,
            mem_max_pages: 1,
            ..Ctx::default()
        };
        // SAFETY: offset 0 is the entry trampoline.
        let entry: Entry = unsafe { core::mem::transmute(ccode) };
        let f = ccode + c.funcs[2] as u64;
        let mut call = |args: [u64; 3]| {
            let s = entry(&mut cctx, args.as_ptr(), 3, f);
            (trap_of(s, cctx.result), cctx.result)
        };
        // Fused: value 40 + 11 + 5, status 1; the callee wrote its own memory.
        assert_eq!(call([EP, 1, 11]), (None, 56 + 1000));
        assert_eq!(kmem[0], 11);
        assert_eq!(cmem[0], 99);
        assert_eq!((kctx.stack_limit, kctx.fused_in), (1, 0), "the callee's context is restored");
        // Another endpoint is not fused: the host answers status 0.
        assert_eq!(call([EP + 1, 1, 11]), (None, 0));
        // A trap in the callee unwinds the caller's call.
        assert_eq!(call([EP, 2, 0]).0, Some(Trap::Unreachable));
        // Not ready (no fluid_op yet): falls back to the host.
        kctx.fused_op = 0;
        kctx.stack_limit = 1;
        assert_eq!(call([EP, 1, 11]), (None, 0));
    });
}
