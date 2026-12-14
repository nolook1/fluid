// SPDX-License-Identifier: MPL-2.0
//! MIR to cell IR.
//!
//! Version 1 favours simplicity over speed: every MIR local lives in a
//! frame on the shadow stack in linear memory (global 0 is the stack
//! pointer), and IR locals only carry values between a load and a store.
//! Values are kept zero-extended to their size; operations that care
//! about the sign extend first. Calls pass each argument by its layout:
//! scalars as one IR value, scalar pairs as two, anything else by a
//! pointer to a copy the caller made; results come back as one IR value
//! or through a pointer the caller passes first.
//!
//! What is not supported yet compiles to a trap and is counted (see
//! `FLUID_CG_VERBOSE`): floating point, 128-bit arithmetic, inline
//! assembly, coroutines, thread locals. A failed assertion (bounds,
//! overflow) traps instead of calling the panic machinery, so its message
//! is lost; a panic is a trap either way.

use std::collections::HashMap;

use cellir::{BinOp as B, Block, Func, Inst, Local, Sig, Term, Ty as T, UnOp as U, Width};
use rustc_abi::{BackendRepr, FieldIdx, HasDataLayout, Size, TagEncoding, VariantIdx, Variants};
use rustc_middle::mir::interpret::{AllocId, ConstAllocation, GlobalAlloc, Scalar};
use rustc_middle::mir::{
    self, BasicBlock, ConstValue, Operand, Place, ProjectionElem, Rvalue, StatementKind, TerminatorKind,
};
use rustc_middle::ty::layout::{LayoutCx, LayoutOf, TyAndLayout};
use rustc_middle::ty::{self, EarlyBinder, Instance, InstanceKind, List, Ty, TyCtxt, TypingEnv};
use rustc_span::Span;

use crate::object::{CodeReloc, DataReloc, DataSym, FuncSym, Kind, Object};

type R<X> = Result<X, &'static str>;

/// How a value of some layout crosses a call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pass {
    Skip,
    One(T),
    Two(T, T),
    Ptr,
}

fn scalar_ty(size: u64) -> Option<T> {
    match size {
        1 | 2 | 4 => Some(T::I32),
        8 => Some(T::I64),
        _ => None,
    }
}

fn pass_of(l: TyAndLayout<'_>, dl: &rustc_abi::TargetDataLayout) -> Pass {
    if l.is_zst() {
        return Pass::Skip;
    }
    match l.backend_repr {
        BackendRepr::Scalar(s) => scalar_ty(s.size(dl).bytes()).map_or(Pass::Ptr, Pass::One),
        BackendRepr::ScalarPair { a, b, .. } => match (scalar_ty(a.size(dl).bytes()), scalar_ty(b.size(dl).bytes())) {
            (Some(x), Some(y)) => Pass::Two(x, y),
            _ => Pass::Ptr,
        },
        _ => Pass::Ptr,
    }
}

fn width(size: u64) -> Width {
    match size {
        1 => Width::W8,
        2 => Width::W16,
        4 => Width::W32,
        _ => Width::W64,
    }
}

/// A value: nothing, one or two IR locals, or the address of a copy in
/// memory.
#[derive(Clone, Copy, Debug)]
enum V {
    Zst,
    Imm(Local),
    Pair(Local, Local),
    Mem(Local),
}

/// A place: its address, metadata if unsized, and layout.
#[derive(Clone, Copy)]
struct P<'tcx> {
    addr: Local,
    meta: Option<Local>,
    layout: TyAndLayout<'tcx>,
    /// The IR locals holding the whole value, for a MIR local kept out of
    /// memory (see [`promotable`]); `addr` is then meaningless.
    reg: Option<Reg>,
}

/// A value kept in IR locals: one for a scalar, two for a scalar pair.
#[derive(Clone, Copy, Debug)]
struct Reg {
    a: Local,
    b: Option<Local>,
}

/// Per-codegen-unit state: the object being built.
pub struct Cgu<'tcx> {
    pub tcx: TyCtxt<'tcx>,
    pub obj: Object,
    prefix: String,
    fn_syms: HashMap<String, u32>,
    sigs: HashMap<Sig, u32>,
    allocs: HashMap<AllocId, String>,
    pub unsupported: HashMap<&'static str, usize>,
}

impl<'tcx> Cgu<'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, prefix: String) -> Self {
        Cgu {
            tcx,
            obj: Object::default(),
            prefix,
            fn_syms: HashMap::new(),
            sigs: HashMap::new(),
            allocs: HashMap::new(),
            unsupported: HashMap::new(),
        }
    }

    fn sig(&mut self, s: Sig) -> u32 {
        if let Some(&i) = self.sigs.get(&s) {
            return i;
        }
        self.obj.sigs.push(s.clone());
        let i = (self.obj.sigs.len() - 1) as u32;
        self.sigs.insert(s, i);
        i
    }

    fn fn_sym(&mut self, name: &str, sig: u32) -> u32 {
        if let Some(&i) = self.fn_syms.get(name) {
            return i;
        }
        self.obj.fn_syms.push(name.to_string());
        self.obj.fn_sym_sigs.push(sig);
        let i = (self.obj.fn_syms.len() - 1) as u32;
        self.fn_syms.insert(name.to_string(), i);
        i
    }

    /// The symbol (and its kind) that a pointer into `id` refers to,
    /// emitting the allocation as data if it is ours to emit.
    fn alloc_target(&mut self, id: AllocId) -> R<(Kind, String)> {
        let tcx = self.tcx;
        match tcx.global_alloc(id) {
            GlobalAlloc::Function { instance } => Ok((Kind::Func, tcx.symbol_name(instance).name.to_string())),
            GlobalAlloc::Static(def_id) => {
                Ok((Kind::Addr, tcx.symbol_name(Instance::mono(tcx, def_id)).name.to_string()))
            }
            GlobalAlloc::Memory(alloc) => Ok((Kind::Addr, self.memory(id, alloc)?)),
            GlobalAlloc::VTable(ty, preds) => {
                let principal = preds.principal().map(|p| tcx.instantiate_bound_regions_with_erased(p));
                let vid = tcx.vtable_allocation((ty, principal));
                match tcx.global_alloc(vid) {
                    GlobalAlloc::Memory(alloc) => Ok((Kind::Addr, self.memory(vid, alloc)?)),
                    _ => Err("vtable allocation"),
                }
            }
            GlobalAlloc::TypeId { .. } => Err("type id pointers"),
        }
    }

    fn memory(&mut self, id: AllocId, alloc: ConstAllocation<'tcx>) -> R<String> {
        if let Some(n) = self.allocs.get(&id) {
            return Ok(n.clone());
        }
        let name = format!("{}$a{}", self.prefix, self.allocs.len());
        self.allocs.insert(id, name.clone());
        let a = alloc.inner();
        let bytes = a.inspect_with_uninit_and_ptr_outside_interpreter(0..a.len()).to_vec();
        let align = a.align.bytes() as u32;
        let ptrs: Vec<(Size, AllocId)> = a.provenance().ptrs().iter().map(|(o, p)| (*o, p.alloc_id())).collect();
        self.emit_data(name.clone(), String::new(), align, bytes, ptrs)?;
        Ok(name)
    }

    fn emit_data(
        &mut self,
        name: String,
        section: String,
        align: u32,
        bytes: Vec<u8>,
        ptrs: Vec<(Size, AllocId)>,
    ) -> R<()> {
        let mut relocs = Vec::new();
        for (off, target) in ptrs {
            let o = off.bytes() as usize;
            let addend = u32::from_le_bytes(bytes[o..o + 4].try_into().map_err(|_| "pointer")?) as i64;
            let (kind, target) = self.alloc_target(target)?;
            relocs.push(DataReloc { offset: o as u32, kind, target, addend });
        }
        self.obj.data.push(DataSym { name, align, bytes, relocs, section });
        Ok(())
    }

    pub fn codegen_static(&mut self, def_id: rustc_hir::def_id::DefId) {
        let tcx = self.tcx;
        let name = tcx.symbol_name(Instance::mono(tcx, def_id)).name.to_string();
        let Ok(alloc) = tcx.eval_static_initializer(def_id) else {
            *self.unsupported.entry("static initializer").or_default() += 1;
            return;
        };
        let a = alloc.inner();
        let bytes = a.inspect_with_uninit_and_ptr_outside_interpreter(0..a.len()).to_vec();
        let ptrs: Vec<(Size, AllocId)> = a.provenance().ptrs().iter().map(|(o, p)| (*o, p.alloc_id())).collect();
        let section = tcx.codegen_fn_attrs(def_id).link_section.map(|s| s.to_string()).unwrap_or_default();
        if self.emit_data(name, section, a.align.bytes() as u32, bytes, ptrs).is_err() {
            *self.unsupported.entry("static relocation").or_default() += 1;
        }
    }

    pub fn codegen_fn(&mut self, instance: Instance<'tcx>) {
        let tcx = self.tcx;
        let name = tcx.symbol_name(instance).name.to_string();
        let exported = match instance.def {
            InstanceKind::Item(def_id) => tcx.codegen_fn_attrs(def_id).contains_extern_indicator(),
            _ => false,
        };
        let env = TypingEnv::fully_monomorphized();
        let abi = tcx.fn_abi_of_instance(env.as_query_input((instance, List::empty()))).expect("fn abi");
        let (sig, params) = lower_sig(tcx, abi);
        let sig_ix = self.sig(sig.clone());
        let relocs_before = self.obj.code_relocs.len();
        let func_ix = self.obj.funcs.len() as u32;
        let mut fx = Fx::new(self, instance, func_ix, &params);
        let mut unsupported = String::new();
        let body = match fx.body(abi) {
            Ok(()) => fx.finish(),
            Err(what) => {
                *fx.cgu.unsupported.entry(what).or_default() += 1;
                if std::env::var_os("FLUID_CG_VERBOSE").is_some() {
                    eprintln!("cellir: {name}: unsupported: {what}");
                }
                unsupported = what.to_string();
                None
            }
        };
        let func = match body {
            Some(f) => f,
            None => {
                self.obj.code_relocs.truncate(relocs_before);
                Func { sig: 0, locals: sig.params.clone(), blocks: vec![Block { insts: vec![], term: Term::Trap }] }
            }
        };
        self.obj.funcs.push(FuncSym { name, exported, func: Func { sig: sig_ix, ..func }, unsupported });
    }
}

/// IR signature of a Rust function, and how each argument is passed.
fn lower_sig<'tcx>(tcx: TyCtxt<'tcx>, abi: &rustc_target::callconv::FnAbi<'tcx, Ty<'tcx>>) -> (Sig, Vec<Pass>) {
    let dl = tcx.data_layout();
    let mut params = Vec::new();
    let mut passes = Vec::new();
    let ret = pass_of(abi.ret.layout, dl);
    let result = match ret {
        Pass::One(t) => Some(t),
        Pass::Skip => None,
        _ => {
            params.push(T::I32);
            None
        }
    };
    for a in abi.args.iter() {
        let p = pass_of(a.layout, dl);
        match p {
            Pass::Skip => {}
            Pass::One(t) => params.push(t),
            Pass::Two(x, y) => params.extend([x, y]),
            Pass::Ptr => params.push(T::I32),
        }
        passes.push(p);
    }
    (Sig { params, result }, passes)
}

struct Fx<'a, 'tcx> {
    cgu: &'a mut Cgu<'tcx>,
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
    func_ix: u32,
    locals: Vec<T>,
    blocks: Vec<Block>,
    cur: u32,
    /// IR parameters, in order.
    params: Vec<Local>,
    passes: Vec<Pass>,
    fp: Local,
    frame_size: Local,
    frame: u64,
    mir: Option<&'tcx mir::Body<'tcx>>,
    local_addr: Vec<Local>,
    /// For each MIR local kept out of memory, the IR local holding it.
    reg: Vec<Option<Reg>>,
    /// Addresses computed as another address plus a constant inside the
    /// same object (a field, a frame slot): loads and stores through them
    /// use the base and the instruction's offset instead. Rust guarantees
    /// such offsets stay inside the object, so the sum never wraps.
    derived: HashMap<Local, (Local, u64)>,
    local_layout: Vec<TyAndLayout<'tcx>>,
    bb: Vec<u32>,
    caller_location: Option<Local>,
    /// The address of the sret buffer, when results come back through one.
    sret: Option<Local>,
}

impl<'a, 'tcx> Fx<'a, 'tcx> {
    fn new(cgu: &'a mut Cgu<'tcx>, instance: Instance<'tcx>, func_ix: u32, passes: &[Pass]) -> Self {
        let tcx = cgu.tcx;
        Fx {
            cgu,
            tcx,
            instance,
            func_ix,
            locals: Vec::new(),
            blocks: Vec::new(),
            cur: 0,
            params: Vec::new(),
            passes: passes.to_vec(),
            fp: 0,
            frame_size: 0,
            frame: 0,
            mir: None,
            local_addr: Vec::new(),
            reg: Vec::new(),
            derived: HashMap::new(),
            local_layout: Vec::new(),
            bb: Vec::new(),
            caller_location: None,
            sret: None,
        }
    }

    fn cx(&self) -> LayoutCx<'tcx> {
        LayoutCx::new(self.tcx, TypingEnv::fully_monomorphized())
    }
    fn layout(&self, ty: Ty<'tcx>) -> R<TyAndLayout<'tcx>> {
        self.cx().layout_of(ty).map_err(|_| "layout")
    }
    fn mono<X: ty::TypeFoldable<TyCtxt<'tcx>> + Copy>(&self, x: X) -> X {
        self.instance.instantiate_mir_and_normalize_erasing_regions(
            self.tcx,
            TypingEnv::fully_monomorphized(),
            EarlyBinder::bind(self.tcx, x),
        )
    }
    fn dl(&self) -> &rustc_abi::TargetDataLayout {
        self.tcx.data_layout()
    }

    // --- IR building ---------------------------------------------------

    fn local(&mut self, t: T) -> Local {
        self.locals.push(t);
        (self.locals.len() - 1) as Local
    }
    fn block(&mut self) -> u32 {
        self.blocks.push(Block { insts: Vec::new(), term: Term::Trap });
        (self.blocks.len() - 1) as u32
    }
    fn emit(&mut self, i: Inst) {
        self.blocks[self.cur as usize].insts.push(i);
    }
    fn term(&mut self, t: Term) {
        self.blocks[self.cur as usize].term = t;
    }
    fn ty_of(&self, l: Local) -> T {
        self.locals[l as usize]
    }
    fn konst(&mut self, t: T, v: u64) -> Local {
        let dst = self.local(t);
        self.emit(Inst::Const { dst, value: v & t.mask() });
        dst
    }
    fn bin(&mut self, op: B, a: Local, b: Local) -> Local {
        let t = if op.is_compare() { T::I32 } else { self.ty_of(a) };
        let dst = self.local(t);
        self.emit(Inst::Bin { op, dst, a, b });
        dst
    }
    fn bin_k(&mut self, op: B, a: Local, k: u64) -> Local {
        let t = self.ty_of(a);
        let b = self.konst(t, k);
        self.bin(op, a, b)
    }
    fn un(&mut self, op: U, src: Local, to: T) -> Local {
        let dst = self.local(to);
        self.emit(Inst::Un { op, dst, src });
        dst
    }
    fn select(&mut self, cond: Local, a: Local, b: Local) -> Local {
        let dst = self.local(self.ty_of(a));
        self.emit(Inst::Select { dst, cond, a, b });
        dst
    }
    /// An address constant with a relocation.
    fn reloc(&mut self, kind: Kind, target: String, addend: i64) -> Local {
        let dst = self.local(T::I32);
        let inst = self.blocks[self.cur as usize].insts.len() as u32;
        self.cgu.obj.code_relocs.push(CodeReloc { func: self.func_ix, block: self.cur, inst, kind, target, addend });
        self.emit(Inst::Const { dst, value: 0 });
        dst
    }
    /// An address inside the same object as `a` (see `derived`).
    fn add(&mut self, a: Local, off: u64) -> Local {
        if off == 0 {
            return a;
        }
        let t = self.bin_k(B::Add, a, off);
        let (base, k) = self.derived.get(&a).copied().unwrap_or((a, 0));
        self.derived.insert(t, (base, k + off));
        t
    }
    /// The base and offset to address `addr + offset` with.
    fn based(&self, addr: Local, offset: u64) -> (Local, u32) {
        match self.derived.get(&addr) {
            Some(&(base, k)) if k + offset <= u32::MAX as u64 => (base, (k + offset) as u32),
            _ => (addr, offset as u32),
        }
    }
    fn load(&mut self, addr: Local, offset: u64, size: u64) -> R<Local> {
        let t = scalar_ty(size).ok_or("128-bit values")?;
        let dst = self.local(t);
        let (addr, offset) = self.based(addr, offset);
        self.emit(Inst::Load { dst, addr, offset, width: width(size), signed: false });
        Ok(dst)
    }
    fn store(&mut self, addr: Local, offset: u64, size: u64, src: Local) {
        let (addr, offset) = self.based(addr, offset);
        self.emit(Inst::Store { src, addr, offset, width: width(size) });
    }
    fn memcopy(&mut self, dst: Local, src: Local, size: u64) {
        if size > 0 {
            let len = self.konst(T::I32, size);
            self.emit(Inst::MemCopy { dst, src, len });
        }
    }
    /// A fresh slot in the frame for a value of this layout.
    fn temp(&mut self, l: TyAndLayout<'tcx>) -> Local {
        self.temp_bytes(l.size.bytes(), l.align.abi.bytes())
    }
    fn temp_bytes(&mut self, size: u64, align: u64) -> Local {
        self.frame = self.frame.next_multiple_of(align.max(1));
        let off = self.frame;
        self.frame += size.max(1);
        self.slot_addr(off)
    }
    /// The address of the frame slot at `off`: `fp + off`, in the frame.
    fn slot_addr(&mut self, off: u64) -> Local {
        let k = self.konst(T::I32, off);
        let a = self.bin(B::Add, self.fp, k);
        self.derived.insert(a, (self.fp, off));
        a
    }
    /// A 128-bit value from its halves, in a fresh temporary.
    fn make128(&mut self, lo: Local, hi: Local) -> V {
        let t = self.temp_bytes(16, 16);
        self.store(t, 0, 8, lo);
        self.store(t, 8, 8, hi);
        V::Mem(t)
    }
    fn halves(&mut self, v: V, l: TyAndLayout<'tcx>) -> R<(Local, Local)> {
        let m = self.in_mem(v, l)?;
        Ok((self.load(m, 0, 8)?, self.load(m, 8, 8)?))
    }

    /// Keeps a value's low `size` bytes (zero-extended).
    fn trunc(&mut self, v: Local, size: u64) -> Local {
        if size < 4 { self.bin_k(B::And, v, (1u64 << (size * 8)) - 1) } else { v }
    }
    /// Sign-extends the low `size` bytes within the value's IR type.
    fn sext(&mut self, v: Local, size: u64) -> Local {
        match size {
            1 => self.un(U::Extend8, v, self.ty_of(v)),
            2 => self.un(U::Extend16, v, self.ty_of(v)),
            _ => v,
        }
    }
    /// Converts an IR value to type `t` (zero-extending or wrapping).
    fn convert(&mut self, v: Local, t: T) -> Local {
        match (self.ty_of(v), t) {
            (T::I32, T::I64) => self.un(U::ExtendU, v, T::I64),
            (T::I64, T::I32) => self.un(U::Wrap, v, T::I32),
            _ => v,
        }
    }

    // --- values --------------------------------------------------------

    fn load_val(&mut self, addr: Local, l: TyAndLayout<'tcx>) -> R<V> {
        if l.is_zst() {
            return Ok(V::Zst);
        }
        let dl = self.dl();
        match l.backend_repr {
            BackendRepr::Scalar(s) if scalar_ty(s.size(dl).bytes()).is_some() => {
                let size = s.size(dl).bytes();
                Ok(V::Imm(self.load(addr, 0, size)?))
            }
            BackendRepr::ScalarPair { a, b, b_offset }
                if scalar_ty(a.size(dl).bytes()).is_some() && scalar_ty(b.size(dl).bytes()).is_some() =>
            {
                let (sa, sb) = (a.size(dl), b.size(dl));
                let off = b_offset.bytes();
                let x = self.load(addr, 0, sa.bytes())?;
                let y = self.load(addr, off, sb.bytes())?;
                Ok(V::Pair(x, y))
            }
            _ => Ok(V::Mem(addr)),
        }
    }

    fn store_val(&mut self, v: V, addr: Local, l: TyAndLayout<'tcx>) -> R<()> {
        let dl = self.dl();
        match (v, l.backend_repr) {
            (V::Zst, _) => {}
            (V::Imm(x), _) => self.store(addr, 0, l.size.bytes(), x),
            (V::Pair(x, y), BackendRepr::ScalarPair { a, b, b_offset }) => {
                let (sa, sb) = (a.size(dl), b.size(dl));
                let off = b_offset.bytes();
                self.store(addr, 0, sa.bytes(), x);
                self.store(addr, off, sb.bytes(), y);
            }
            (V::Pair(..), _) => return Err("pair stored to a non-pair layout"),
            (V::Mem(src), _) => self.memcopy(addr, src, l.size.bytes()),
        }
        Ok(())
    }

    /// Writes a value to a place, in memory or in its IR local.
    fn put(&mut self, v: V, dest: P<'tcx>) -> R<()> {
        let Some(r) = dest.reg else {
            return self.store_val(v, dest.addr, dest.layout);
        };
        // Values are kept zero-extended to their size, as a load from
        // memory would give them.
        let set = |s: &mut Self, dst: Local, x: Local, size: u64| {
            let x = s.convert(x, s.ty_of(dst));
            let x = s.trunc(x, size);
            s.emit(Inst::Copy { dst, src: x });
        };
        match (r.b, dest.layout.backend_repr) {
            (None, _) => {
                let x = self.imm(v, dest.layout)?;
                set(self, r.a, x, dest.layout.size.bytes());
            }
            (Some(rb), BackendRepr::ScalarPair { a, b, .. }) => {
                let dl = self.dl();
                let (sa, sb) = (a.size(dl).bytes(), b.size(dl).bytes());
                let (x, y) = self.pair(v, dest.layout)?;
                // `y` must not be read after `r.a` is overwritten.
                let y = if y == r.a {
                    let t = self.local(self.ty_of(y));
                    self.emit(Inst::Copy { dst: t, src: y });
                    t
                } else {
                    y
                };
                set(self, r.a, x, sa);
                set(self, rb, y, sb);
            }
            _ => return Err("pair in IR locals with a non-pair layout"),
        }
        Ok(())
    }

    /// The value as a scalar IR local.
    fn imm(&mut self, v: V, l: TyAndLayout<'tcx>) -> R<Local> {
        match v {
            V::Imm(x) => Ok(x),
            V::Mem(a) => match self.load_val(a, l)? {
                V::Imm(x) => Ok(x),
                _ => Err("non-scalar where a scalar is needed"),
            },
            _ => Err("non-scalar where a scalar is needed"),
        }
    }
    fn pair(&mut self, v: V, l: TyAndLayout<'tcx>) -> R<(Local, Local)> {
        match v {
            V::Pair(x, y) => Ok((x, y)),
            V::Mem(a) => match self.load_val(a, l)? {
                V::Pair(x, y) => Ok((x, y)),
                _ => Err("non-pair where a pair is needed"),
            },
            _ => Err("non-pair where a pair is needed"),
        }
    }
    /// The value in memory (a copy for non-memory values).
    fn in_mem(&mut self, v: V, l: TyAndLayout<'tcx>) -> R<Local> {
        match v {
            V::Mem(a) => Ok(a),
            _ => {
                let t = self.temp(l);
                self.store_val(v, t, l)?;
                Ok(t)
            }
        }
    }

    fn operand(&mut self, op: &Operand<'tcx>) -> R<(V, TyAndLayout<'tcx>)> {
        match op {
            Operand::Copy(p) | Operand::Move(p) => {
                let p = self.place(p)?;
                if p.meta.is_some() {
                    return Err("unsized operand");
                }
                if let Some(r) = p.reg {
                    let v = match r.b {
                        None => V::Imm(r.a),
                        Some(b) => V::Pair(r.a, b),
                    };
                    return Ok((v, p.layout));
                }
                let v = self.load_val(p.addr, p.layout)?;
                let v = match v {
                    V::Mem(a) => {
                        let t = self.temp(p.layout);
                        self.memcopy(t, a, p.layout.size.bytes());
                        V::Mem(t)
                    }
                    v => v,
                };
                Ok((v, p.layout))
            }
            Operand::Constant(c) => {
                let ty = self.mono(c.ty());
                let l = self.layout(ty)?;
                let cv = self
                    .mono(c.const_)
                    .eval(self.tcx, TypingEnv::fully_monomorphized(), c.span)
                    .map_err(|_| "constant evaluation")?;
                Ok((self.const_value(cv, l)?, l))
            }
            Operand::RuntimeChecks(rc) => {
                let l = self.layout(self.tcx.types.bool)?;
                let v = rc.value(self.tcx.sess) as u64;
                Ok((V::Imm(self.konst(T::I32, v)), l))
            }
        }
    }

    fn scalar(&mut self, s: Scalar, size: u64) -> R<Local> {
        let t = scalar_ty(size).ok_or("128-bit constants")?;
        match s {
            Scalar::Int(i) => Ok(self.konst(t, i.to_bits_unchecked() as u64)),
            Scalar::Ptr(p, _) => {
                let (prov, off) = p.into_raw_parts();
                let (kind, target) = self.cgu.alloc_target(prov.alloc_id())?;
                Ok(self.reloc(kind, target, off.bytes() as i64))
            }
        }
    }

    fn const_value(&mut self, cv: ConstValue, l: TyAndLayout<'tcx>) -> R<V> {
        if l.is_zst() {
            return Ok(V::Zst);
        }
        let dl = self.dl();
        match cv {
            ConstValue::ZeroSized => Ok(V::Zst),
            ConstValue::Scalar(s) => match l.backend_repr {
                BackendRepr::Scalar(sc) if sc.size(dl).bytes() == 16 => {
                    let Scalar::Int(i) = s else { return Err("128-bit pointer") };
                    let bits = i.to_bits_unchecked();
                    let lo = self.konst(T::I64, bits as u64);
                    let hi = self.konst(T::I64, (bits >> 64) as u64);
                    Ok(self.make128(lo, hi))
                }
                BackendRepr::Scalar(sc) => Ok(V::Imm(self.scalar(s, sc.size(dl).bytes())?)),
                _ => Err("scalar constant with a non-scalar layout"),
            },
            ConstValue::Slice { alloc_id, meta } => {
                let (kind, target) = self.cgu.alloc_target(alloc_id)?;
                let a = self.reloc(kind, target, 0);
                let m = self.konst(T::I32, meta);
                Ok(V::Pair(a, m))
            }
            ConstValue::Indirect { alloc_id, offset } => {
                let (kind, target) = self.cgu.alloc_target(alloc_id)?;
                let a = self.reloc(kind, target, offset.bytes() as i64);
                self.load_val(a, l)
            }
        }
    }

    // --- places --------------------------------------------------------

    fn place(&mut self, place: &Place<'tcx>) -> R<P<'tcx>> {
        let i = place.local.as_usize();
        let layout = self.local_layout[i];
        let mut p = match self.reg[i] {
            None => P { addr: self.local_addr[i], meta: None, layout, reg: None },
            Some(r) => P { addr: r.a, meta: None, layout, reg: Some(r) },
        };
        for elem in place.projection.iter() {
            p = match p.reg {
                Some(r) => self.project_reg(r, p.layout, elem)?,
                None => self.project(p, elem)?,
            };
        }
        Ok(p)
    }

    /// A projection of a value in IR locals: a deref reads the pointer
    /// whole; a field of a pair is one of its halves (`promotable` allows
    /// nothing else).
    fn project_reg(&mut self, r: Reg, layout: TyAndLayout<'tcx>, elem: mir::PlaceElem<'tcx>) -> R<P<'tcx>> {
        match elem {
            ProjectionElem::Deref => {
                let pointee = layout.ty.builtin_deref(true).ok_or("deref of a non-pointer")?;
                let pl = self.layout(self.mono(pointee))?;
                Ok(P { addr: r.a, meta: r.b, layout: pl, reg: None })
            }
            ProjectionElem::Field(f, _) => {
                let half = pair_half(&self.cx(), layout, f.as_usize()).ok_or("field of a value in IR locals")?;
                let fl = layout.field(&self.cx(), f.as_usize());
                let l = if half == 0 { r.a } else { r.b.ok_or("second half of a scalar")? };
                Ok(P { addr: l, meta: None, layout: fl, reg: Some(Reg { a: l, b: None }) })
            }
            _ => Err("projection of a value in IR locals"),
        }
    }

    fn project(&mut self, p: P<'tcx>, elem: mir::PlaceElem<'tcx>) -> R<P<'tcx>> {
        let cx = self.cx();
        Ok(match elem {
            ProjectionElem::Deref => {
                let pointee = p.layout.ty.builtin_deref(true).ok_or("deref of a non-pointer")?;
                let layout = self.layout(self.mono(pointee))?;
                match self.load_val(p.addr, p.layout)? {
                    V::Imm(a) => P { addr: a, meta: None, layout, reg: None },
                    V::Pair(a, m) => P { addr: a, meta: Some(m), layout, reg: None },
                    _ => return Err("pointer representation"),
                }
            }
            ProjectionElem::Field(f, fty) => {
                let _ = fty;
                let layout = p.layout.field(&cx, f.as_usize());
                let off = p.layout.fields.offset(f.as_usize()).bytes();
                if layout.is_unsized() {
                    if let ty::Dynamic(..) = layout.ty.kind() {
                        // Align the offset dynamically with the vtable's alignment.
                        let m = p.meta.ok_or("missing metadata")?;
                        let align = self.load(m, 8, 4)?;
                        let o = self.konst(T::I32, off);
                        let a1 = self.bin_k(B::Sub, align, 1);
                        let s = self.bin(B::Add, o, a1);
                        let inv = self.bin_k(B::Xor, a1, u32::MAX as u64);
                        let aligned = self.bin(B::And, s, inv);
                        let addr = self.bin(B::Add, p.addr, aligned);
                        return Ok(P { addr, meta: p.meta, layout, reg: None });
                    }
                    P { addr: self.add(p.addr, off), meta: p.meta, layout, reg: None }
                } else {
                    P { addr: self.add(p.addr, off), meta: None, layout, reg: None }
                }
            }
            ProjectionElem::Index(local) => {
                let elem = p.layout.field(&cx, 0);
                let idx_place = Place::from(local);
                let ip = self.place(&idx_place)?;
                let idx = match ip.reg {
                    Some(r) => r.a,
                    None => self.load(ip.addr, 0, 4)?,
                };
                let scaled = self.bin_k(B::Mul, idx, elem.size.bytes());
                P { addr: self.bin(B::Add, p.addr, scaled), meta: None, layout: elem, reg: None }
            }
            ProjectionElem::ConstantIndex { offset, from_end, .. } => {
                let elem = p.layout.field(&cx, 0);
                let idx = if from_end {
                    let len = match p.meta {
                        Some(m) => m,
                        None => self.konst(T::I32, p.layout.fields.count() as u64),
                    };
                    self.bin_k(B::Sub, len, offset)
                } else {
                    self.konst(T::I32, offset)
                };
                let scaled = self.bin_k(B::Mul, idx, elem.size.bytes());
                P { addr: self.bin(B::Add, p.addr, scaled), meta: None, layout: elem, reg: None }
            }
            ProjectionElem::Subslice { from, to, from_end } => {
                let elem = p.layout.field(&cx, 0);
                let addr = self.add(p.addr, from * elem.size.bytes());
                let pty = mir::PlaceTy::from_ty(p.layout.ty)
                    .projection_ty(self.tcx, elem_owned(elem_sub(from, to, from_end)));
                let layout = self.layout(self.mono(pty.ty))?;
                let meta = match p.meta {
                    Some(m) if from_end => Some(self.bin_k(B::Sub, m, from + to)),
                    _ => None,
                };
                P { addr, meta, layout, reg: None }
            }
            ProjectionElem::Downcast(_, v) => P { layout: p.layout.for_variant(&cx, v), ..p },
            ProjectionElem::OpaqueCast(ty) | ProjectionElem::UnwrapUnsafeBinder(ty) => {
                P { layout: self.layout(self.mono(ty))?, ..p }
            }
        })
    }

    // --- body ----------------------------------------------------------

    fn body(&mut self, abi: &rustc_target::callconv::FnAbi<'tcx, Ty<'tcx>>) -> R<()> {
        let tcx = self.tcx;
        // Parameters first: they are the first IR locals.
        let dl = tcx.data_layout();
        if matches!(pass_of(abi.ret.layout, dl), Pass::Two(..) | Pass::Ptr) {
            let s = self.local(T::I32);
            self.params.push(s);
            self.sret = Some(s);
        }
        let mut arg_vals: Vec<(Pass, Vec<Local>)> = Vec::new();
        for p in self.passes.clone() {
            let ls = match p {
                Pass::Skip => vec![],
                Pass::One(t) => vec![self.local(t)],
                Pass::Two(x, y) => vec![self.local(x), self.local(y)],
                Pass::Ptr => vec![self.local(T::I32)],
            };
            self.params.extend(&ls);
            arg_vals.push((p, ls));
        }
        let entry = self.block();
        let _ = entry;
        self.fp = self.local(T::I32);
        self.frame_size = self.local(T::I32);
        let mir = tcx.instance_mir(self.instance.def);
        self.mir = Some(mir);
        for _ in mir.basic_blocks.iter() {
            let b = self.block();
            self.bb.push(b);
        }
        // Frame slots for locals; arguments passed by pointer use the
        // caller's copy.
        let nargs = mir.arg_count;
        let promote = promotable(mir);
        let mut slots: Vec<Option<u64>> = Vec::new();
        let mut from_param: Vec<Option<Local>> = Vec::new();
        for (i, decl) in mir.local_decls.iter_enumerated() {
            let layout = self.layout(self.mono(decl.ty))?;
            if layout.is_unsized() {
                return Err("unsized locals");
            }
            self.local_layout.push(layout);
            let i = i.as_usize();
            let by_ptr = i >= 1
                && i <= nargs
                && mir.spread_arg.map(|s| s.as_usize()) != Some(i)
                && matches!(arg_vals.get(i - 1), Some((Pass::Ptr, _)));
            let spread = mir.spread_arg.map(|s| s.as_usize()) == Some(i);
            let reg_ty = match (layout.backend_repr, &promote[i]) {
                _ if layout.is_zst() || spread || by_ptr => None,
                (BackendRepr::Scalar(sc), Some(fields)) if fields.is_empty() => {
                    scalar_ty(sc.size(dl).bytes()).map(|t| (t, None))
                }
                (BackendRepr::ScalarPair { a, b, .. }, Some(fields))
                    if fields.iter().all(|&f| pair_half(&self.cx(), layout, f).is_some()) =>
                {
                    match (scalar_ty(a.size(dl).bytes()), scalar_ty(b.size(dl).bytes())) {
                        (Some(x), Some(y)) => Some((x, Some(y))),
                        _ => None,
                    }
                }
                _ => None,
            };
            self.reg.push(None);
            if i == 0 && self.sret.is_some() {
                slots.push(None);
                from_param.push(self.sret);
            } else if let Some((ta, tb)) = reg_ty {
                let a = self.local(ta);
                let b = tb.map(|t| self.local(t));
                self.reg[i] = Some(Reg { a, b });
                slots.push(None);
                from_param.push(None);
            } else if by_ptr {
                slots.push(None);
                from_param.push(Some(arg_vals[i - 1].1[0]));
            } else {
                let align = layout.align.abi.bytes().max(1);
                self.frame = self.frame.next_multiple_of(align);
                slots.push(Some(self.frame));
                self.frame += layout.size.bytes();
                from_param.push(None);
            }
        }
        // Block 0 is the prologue (filled in last); local addresses and
        // arguments are set up in `start`.
        let start = self.block();
        self.cur = start;
        for i in 0..slots.len() {
            let a = match (slots[i], from_param[i], self.reg[i]) {
                (Some(off), _, _) => self.slot_addr(off),
                (None, Some(p), _) => p,
                (None, None, Some(r)) => r.a,
                _ => unreachable!(),
            };
            self.local_addr.push(a);
        }
        // Store incoming arguments.
        let requires_loc = self.instance.def.requires_caller_location(tcx);
        let mut k = 0usize;
        for i in 1..=nargs {
            let layout = self.local_layout[i];
            if mir.spread_arg.map(|s| s.as_usize()) == Some(i) {
                // A tupled argument: each field came as its own argument.
                for f in 0..layout.fields.count() {
                    let fl = layout.field(&self.cx(), f);
                    let off = layout.fields.offset(f).bytes();
                    let dst = self.add(self.local_addr[i], off);
                    let (p, ls) = arg_vals[k].clone();
                    k += 1;
                    self.store_arg(p, &ls, dst, fl)?;
                }
                continue;
            }
            let (p, ls) = arg_vals[k].clone();
            k += 1;
            if let Some(r) = self.reg[i] {
                let v = match (p, &ls[..]) {
                    (Pass::One(_), &[x]) => V::Imm(x),
                    (Pass::Two(..), &[x, y]) => V::Pair(x, y),
                    _ => return Err("argument in IR locals"),
                };
                let dest = P { addr: r.a, meta: None, layout, reg: Some(r) };
                self.put(v, dest)?;
            } else if p != Pass::Ptr {
                self.store_arg(p, &ls, self.local_addr[i], layout)?;
            }
        }
        if requires_loc {
            let (_, ls) = arg_vals.get(k).ok_or("caller location argument")?.clone();
            self.caller_location = ls.first().copied();
        }
        let setup_tail = self.cur;
        // Blocks behind branches that are constant after monomorphization
        // (such as `ub_checks()` in core) are left as traps, as rustc's
        // own collector skips them: what they call may not exist.
        let live = rustc_middle::mir::traversal::mono_reachable_as_bitset(mir, tcx, self.instance);
        for (bb, data) in mir.basic_blocks.iter_enumerated() {
            self.cur = self.bb[bb.as_usize()];
            if !live.contains(bb) {
                self.term(Term::Trap);
                continue;
            }
            for s in &data.statements {
                self.statement(s)?;
            }
            self.terminator(data.terminator(), bb)?;
        }
        self.cur = setup_tail;
        let first = self.bb[0];
        self.term(Term::Jump(first));
        // The prologue: allocate the frame, and trap if the stack pointer
        // wrapped or came within 16 bytes of address 0.
        let frame = self.frame.next_multiple_of(16);
        self.cur = 0;
        let old = self.local(T::I32);
        self.emit(Inst::Const { dst: self.frame_size, value: frame });
        self.emit(Inst::GlobalGet { dst: old, global: 0 });
        self.emit(Inst::Bin { op: B::Sub, dst: self.fp, a: old, b: self.frame_size });
        self.emit(Inst::GlobalSet { global: 0, src: self.fp });
        let low = self.bin_k(B::LtU, self.fp, 16);
        let wrapped = self.bin(B::GtU, self.fp, old);
        let bad = self.bin(B::Or, low, wrapped);
        let trap = self.block();
        self.cur = 0;
        self.term(Term::Branch { cond: bad, then: trap, other: start });
        Ok(())
    }

    fn store_arg(&mut self, p: Pass, ls: &[Local], dst: Local, l: TyAndLayout<'tcx>) -> R<()> {
        match p {
            Pass::Skip => Ok(()),
            Pass::One(_) => self.store_val(V::Imm(ls[0]), dst, l),
            Pass::Two(..) => self.store_val(V::Pair(ls[0], ls[1]), dst, l),
            Pass::Ptr => self.store_val(V::Mem(ls[0]), dst, l),
        }
    }

    fn finish(self) -> Option<Func> {
        Some(Func { sig: 0, locals: self.locals, blocks: self.blocks })
    }

    fn statement(&mut self, s: &mir::Statement<'tcx>) -> R<()> {
        match &s.kind {
            StatementKind::Assign(b) => {
                let (place, rv) = &**b;
                let dest = self.place(place)?;
                let piecewise = matches!(rv, Rvalue::Repeat(..))
                    || matches!(rv, Rvalue::Aggregate(k, _) if !matches!(**k, mir::AggregateKind::RawPtr(..)));
                if dest.reg.is_some() && piecewise {
                    // Built field by field: in a frame slot, then loaded whole.
                    let t = self.temp(dest.layout);
                    self.rvalue(rv, P { addr: t, reg: None, ..dest })?;
                    let v = self.load_val(t, dest.layout)?;
                    return self.put(v, dest);
                }
                self.rvalue(rv, dest)
            }
            StatementKind::SetDiscriminant { place, variant_index } => {
                let p = self.place(place)?;
                self.set_discr(p, *variant_index)
            }
            StatementKind::Intrinsic(i) => match &**i {
                mir::NonDivergingIntrinsic::Assume(_) => Ok(()),
                mir::NonDivergingIntrinsic::CopyNonOverlapping(c) => {
                    let (src, sl) = self.operand(&c.src)?;
                    let (dst, _) = self.operand(&c.dst)?;
                    let (count, cl) = self.operand(&c.count)?;
                    let pointee = self.layout(sl.ty.builtin_deref(true).ok_or("copy pointer")?)?;
                    let (s, d, n) = (self.imm(src, sl)?, self.imm(dst, sl)?, self.imm(count, cl)?);
                    let len = self.bin_k(B::Mul, n, pointee.size.bytes());
                    self.emit(Inst::MemCopy { dst: d, src: s, len });
                    Ok(())
                }
            },
            _ => Ok(()),
        }
    }

    // --- discriminants -------------------------------------------------

    fn discr_value(&self, l: TyAndLayout<'tcx>, v: VariantIdx) -> u128 {
        match l.ty.discriminant_for_variant(self.tcx, v) {
            Some(d) => d.val,
            None => v.as_u32() as u128,
        }
    }

    fn set_discr(&mut self, p: P<'tcx>, v: VariantIdx) -> R<()> {
        let dl = self.dl();
        match &p.layout.variants {
            Variants::Empty | Variants::Single { .. } => Ok(()),
            Variants::Multiple { tag, tag_encoding, tag_field, .. } => {
                let size = tag.size(dl).bytes();
                let off = p.layout.fields.offset(tag_field.as_usize()).bytes();
                let t = scalar_ty(size).ok_or("128-bit tags")?;
                let value = match tag_encoding {
                    TagEncoding::Direct => self.discr_value(p.layout, v),
                    TagEncoding::Niche { untagged_variant, niche_variants, niche_start } => {
                        if v == *untagged_variant {
                            return Ok(());
                        }
                        ((v.as_u32() - niche_variants.start.as_u32()) as u128).wrapping_add(*niche_start)
                    }
                };
                let k = self.konst(t, value as u64);
                self.store(p.addr, off, size, k);
                Ok(())
            }
        }
    }

    /// The discriminant of the value at `p`, as an IR value of `size` bytes.
    fn get_discr(&mut self, p: P<'tcx>, size: u64) -> R<Local> {
        let dl = self.dl();
        let t = scalar_ty(size).ok_or("128-bit discriminants")?;
        match &p.layout.variants {
            // No value of the type exists, so this code never runs; any
            // value will do (rustc's own backends produce poison).
            Variants::Empty => Ok(self.konst(t, 0)),
            Variants::Single { index } => {
                let d = self.discr_value(p.layout, *index);
                Ok(self.konst(t, d as u64))
            }
            Variants::Multiple { tag, tag_encoding, tag_field, variants } => {
                let tsize = tag.size(dl).bytes();
                let off = p.layout.fields.offset(tag_field.as_usize()).bytes();
                let raw = self.load(p.addr, off, tsize)?;
                match tag_encoding {
                    TagEncoding::Direct => {
                        let signed = matches!(tag.primitive(), rustc_abi::Primitive::Int(_, true));
                        let v = if signed && tsize < size {
                            let s = self.sext(raw, tsize);
                            let s = if size == 8 && tsize <= 4 { self.un(U::ExtendS, s, T::I64) } else { s };
                            self.trunc(s, size)
                        } else {
                            let r = self.convert(raw, t);
                            self.trunc(r, size)
                        };
                        Ok(v)
                    }
                    TagEncoding::Niche { untagged_variant, niche_variants, niche_start } => {
                        for (i, _) in variants.iter_enumerated() {
                            if self.discr_value(p.layout, i) != i.as_u32() as u128 {
                                return Err("niche enum with explicit discriminants");
                            }
                        }
                        let tt = self.ty_of(raw);
                        let start = self.konst(tt, *niche_start as u64);
                        let rel = self.bin(B::Sub, raw, start);
                        let rel = self.trunc(rel, tsize);
                        let span = (niche_variants.last.as_u32() - niche_variants.start.as_u32()) as u64;
                        let inr = self.bin_k(B::LeU, rel, span);
                        let rel = self.convert(rel, t);
                        let var = self.bin_k(B::Add, rel, niche_variants.start.as_u32() as u64);
                        let un = self.konst(t, untagged_variant.as_u32() as u64);
                        Ok(self.select(inr, var, un))
                    }
                }
            }
        }
    }

    // --- rvalues -------------------------------------------------------

    fn int_info(&self, ty: Ty<'tcx>) -> (u64, bool) {
        let l = self.cx().layout_of(ty).map(|l| l.size.bytes()).unwrap_or(4);
        let signed = matches!(ty.kind(), ty::Int(_));
        (l, signed)
    }

    fn rvalue(&mut self, rv: &Rvalue<'tcx>, dest: P<'tcx>) -> R<()> {
        match rv {
            Rvalue::Use(op, ..) | Rvalue::WrapUnsafeBinder(op, _) => {
                let (v, _) = self.operand(op)?;
                self.put(v, dest)
            }
            Rvalue::CopyForDeref(p) => {
                let (v, _) = self.operand(&Operand::Copy(*p))?;
                self.put(v, dest)
            }
            Rvalue::Repeat(op, count) => {
                let (v, l) = self.operand(op)?;
                let n = self.mono(*count).try_to_target_usize(self.tcx).ok_or("repeat count")?;
                let size = l.size.bytes();
                if size == 0 || n == 0 {
                    return Ok(());
                }
                // A loop storing the element n times.
                let i = self.local(T::I32);
                self.emit(Inst::Const { dst: i, value: 0 });
                let head = self.block();
                let body = self.block();
                let done = self.block();
                self.term(Term::Jump(head));
                self.cur = head;
                let more = self.bin_k(B::LtU, i, n);
                self.term(Term::Branch { cond: more, then: body, other: done });
                self.cur = body;
                let off = self.bin_k(B::Mul, i, size);
                let at = self.bin(B::Add, dest.addr, off);
                self.store_val(v, at, l)?;
                let one = self.konst(T::I32, 1);
                self.emit(Inst::Bin { op: B::Add, dst: i, a: i, b: one });
                self.term(Term::Jump(head));
                self.cur = done;
                Ok(())
            }
            Rvalue::Ref(_, _, place) | Rvalue::RawPtr(_, place) | Rvalue::Reborrow(_, _, place) => {
                let p = self.place(place)?;
                let v = match p.meta {
                    Some(m) => V::Pair(p.addr, m),
                    None => V::Imm(p.addr),
                };
                self.put(v, dest)
            }
            Rvalue::ThreadLocalRef(_) => Err("thread locals"),
            Rvalue::Discriminant(place) => {
                let p = self.place(place)?;
                let d = self.get_discr(p, dest.layout.size.bytes())?;
                self.put(V::Imm(d), dest)
            }
            Rvalue::Cast(kind, op, ty) => {
                let _ = ty;
                let v = self.cast(*kind, op, dest.layout)?;
                self.put(v, dest)
            }
            Rvalue::UnaryOp(op, a) => {
                let (v, l) = self.operand(a)?;
                let r = match op {
                    mir::UnOp::PtrMetadata => match v {
                        V::Pair(_, m) => V::Imm(m),
                        V::Mem(a) => match self.load_val(a, l)? {
                            V::Pair(_, m) => V::Imm(m),
                            _ => V::Zst,
                        },
                        _ => V::Zst,
                    },
                    mir::UnOp::Not | mir::UnOp::Neg if l.size.bytes() == 16 => {
                        let (lo, hi) = self.halves(v, l)?;
                        if *op == mir::UnOp::Not {
                            let a = self.bin_k(B::Xor, lo, u64::MAX);
                            let b = self.bin_k(B::Xor, hi, u64::MAX);
                            self.make128(a, b)
                        } else {
                            let z = self.konst(T::I64, 0);
                            let (a, b) = self.add128((z, z), (lo, hi), true);
                            self.make128(a, b)
                        }
                    }
                    mir::UnOp::Not => {
                        let x = self.imm(v, l)?;
                        let size = l.size.bytes();
                        let mask = if l.ty.is_bool() {
                            1
                        } else if size >= 8 {
                            u64::MAX
                        } else {
                            (1u64 << (size * 8)) - 1
                        };
                        V::Imm(self.bin_k(B::Xor, x, mask))
                    }
                    mir::UnOp::Neg => {
                        let x = self.imm(v, l)?;
                        let z = self.konst(self.ty_of(x), 0);
                        let n = self.bin(B::Sub, z, x);
                        V::Imm(self.trunc(n, l.size.bytes()))
                    }
                };
                self.put(r, dest)
            }
            Rvalue::BinaryOp(op, ab) => {
                let (a, b) = &**ab;
                let v = self.binop(*op, a, b)?;
                self.put(v, dest)
            }
            Rvalue::Aggregate(kind, ops) => self.aggregate(kind, ops, dest),
        }
    }

    fn aggregate(
        &mut self,
        kind: &mir::AggregateKind<'tcx>,
        ops: &rustc_index::IndexSlice<FieldIdx, Operand<'tcx>>,
        dest: P<'tcx>,
    ) -> R<()> {
        let cx = self.cx();
        match kind {
            mir::AggregateKind::Adt(def_id, variant, _, _, active) => {
                let adt = self.tcx.adt_def(*def_id);
                if let Some(f) = active {
                    let (v, _) = self.operand(&ops[FieldIdx::from_u32(0)])?;
                    let fl = dest.layout.field(&cx, f.as_usize());
                    let at = self.add(dest.addr, dest.layout.fields.offset(f.as_usize()).bytes());
                    return self.store_val(v, at, fl);
                }
                let vl = if adt.is_enum() { dest.layout.for_variant(&cx, *variant) } else { dest.layout };
                for (i, op) in ops.iter_enumerated() {
                    let (v, _) = self.operand(op)?;
                    let fl = vl.field(&cx, i.as_usize());
                    let at = self.add(dest.addr, vl.fields.offset(i.as_usize()).bytes());
                    self.store_val(v, at, fl)?;
                }
                if adt.is_enum() {
                    self.set_discr(dest, *variant)?;
                }
                Ok(())
            }
            mir::AggregateKind::Tuple | mir::AggregateKind::Closure(..) | mir::AggregateKind::Array(_) => {
                for (i, op) in ops.iter_enumerated() {
                    let (v, _) = self.operand(op)?;
                    let i = i.as_usize();
                    let (fl, off) = if let mir::AggregateKind::Array(_) = kind {
                        let el = dest.layout.field(&cx, 0);
                        (el, el.size.bytes() * i as u64)
                    } else {
                        (dest.layout.field(&cx, i), dest.layout.fields.offset(i).bytes())
                    };
                    let at = self.add(dest.addr, off);
                    self.store_val(v, at, fl)?;
                }
                Ok(())
            }
            mir::AggregateKind::RawPtr(..) => {
                let (d, dl) = self.operand(&ops[FieldIdx::from_u32(0)])?;
                let (m, ml) = self.operand(&ops[FieldIdx::from_u32(1)])?;
                let d = self.imm(d, dl)?;
                let v = if ml.is_zst() { V::Imm(d) } else { V::Pair(d, self.imm(m, ml)?) };
                self.put(v, dest)
            }
            _ => Err("coroutines"),
        }
    }

    fn cast(&mut self, kind: mir::CastKind, op: &Operand<'tcx>, tl: TyAndLayout<'tcx>) -> R<V> {
        use mir::CastKind as C;
        use rustc_middle::ty::adjustment::PointerCoercion as PC;
        let (v, fl) = self.operand(op)?;
        match kind {
            C::IntToInt if fl.size.bytes() == 16 || tl.size.bytes() == 16 => {
                let (s, signed) = self.int_info(fl.ty);
                let d = tl.size.bytes();
                if s == 16 && d == 16 {
                    return Ok(v);
                }
                if s == 16 {
                    let (lo, _) = self.halves(v, fl)?;
                    let t = scalar_ty(d).ok_or("cast")?;
                    let w = self.convert(lo, t);
                    return Ok(V::Imm(self.trunc(w, d)));
                }
                let signed = signed && !fl.ty.is_bool() && !fl.ty.is_char();
                let x = self.imm(v, fl)?;
                let lo = if signed {
                    let e = self.sext(x, s);
                    if self.ty_of(e) == T::I32 { self.un(U::ExtendS, e, T::I64) } else { e }
                } else {
                    self.convert(x, T::I64)
                };
                let hi = if signed { self.bin_k(B::ShrS, lo, 63) } else { self.konst(T::I64, 0) };
                Ok(self.make128(lo, hi))
            }
            C::IntToInt => {
                let (s, signed) = self.int_info(fl.ty);
                let signed = signed && !fl.ty.is_bool() && !fl.ty.is_char();
                let d = tl.size.bytes();
                let x = self.imm(v, fl)?;
                let dt = scalar_ty(d).ok_or("128-bit casts")?;
                let r = if d > s {
                    if signed {
                        let e = self.sext(x, s);
                        let e =
                            if dt == T::I64 && self.ty_of(e) == T::I32 { self.un(U::ExtendS, e, T::I64) } else { e };
                        self.trunc(e, d)
                    } else {
                        self.convert(x, dt)
                    }
                } else {
                    let w = self.convert(x, dt);
                    self.trunc(w, d)
                };
                Ok(V::Imm(r))
            }
            // `ptr as u64` and `u64 as *const T`: pointers are 32 bits, so
            // the integer may be wider or narrower.
            C::PointerExposeProvenance | C::PointerWithExposedProvenance
                if fl.size != tl.size && matches!(v, V::Imm(_)) =>
            {
                let x = self.imm(v, fl)?;
                let t = scalar_ty(tl.size.bytes()).ok_or("pointer cast")?;
                let w = self.convert(x, t);
                Ok(V::Imm(self.trunc(w, tl.size.bytes())))
            }
            C::PtrToPtr | C::FnPtrToPtr | C::PointerExposeProvenance | C::PointerWithExposedProvenance => {
                match (v, pass_of(tl, self.dl())) {
                    (V::Pair(a, _), Pass::One(_)) => Ok(V::Imm(a)),
                    (V::Mem(a), Pass::One(_)) if matches!(pass_of(fl, self.dl()), Pass::Two(..)) => {
                        let (x, _) = self.pair(V::Mem(a), fl)?;
                        Ok(V::Imm(x))
                    }
                    (v, _) => Ok(v),
                }
            }
            C::Transmute | C::Subtype | C::BoxDerefTransmute => {
                if fl.size != tl.size {
                    return Err("transmute between sizes");
                }
                let m = self.in_mem(v, fl)?;
                self.load_val(m, tl)
            }
            C::PointerCoercion(pc, _) => match pc {
                PC::ReifyFnPointer(_) => {
                    let ty::FnDef(def_id, args) = *fl.ty.kind() else { return Err("reify of a non-function") };
                    let inst = Instance::resolve_for_fn_ptr(
                        self.tcx,
                        TypingEnv::fully_monomorphized(),
                        def_id,
                        args.skip_binder(),
                    )
                    .ok_or("reify")?;
                    let name = self.tcx.symbol_name(inst).name.to_string();
                    Ok(V::Imm(self.reloc(Kind::Func, name, 0)))
                }
                PC::ClosureFnPointer(_) => {
                    let ty::Closure(def_id, args) = *fl.ty.kind() else { return Err("closure pointer") };
                    let inst = Instance::resolve_closure(self.tcx, def_id, args, ty::ClosureKind::FnOnce);
                    let name = self.tcx.symbol_name(inst).name.to_string();
                    Ok(V::Imm(self.reloc(Kind::Func, name, 0)))
                }
                PC::UnsafeFnPointer | PC::MutToConstPointer | PC::ArrayToPointer => Ok(v),
                PC::Unsize => self.unsize(v, fl, tl),
            },
            _ => Err("floating point"),
        }
    }

    /// Thin-to-fat (and smart-pointer) unsizing.
    fn unsize(&mut self, v: V, fl: TyAndLayout<'tcx>, tl: TyAndLayout<'tcx>) -> R<V> {
        let (src_pointee, dst_pointee) = match (fl.ty.builtin_deref(true), tl.ty.builtin_deref(true)) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                // A struct wrapping a pointer (NonNull, Unique, Rc...): unsize
                // the one field that changes.
                let cx = self.cx();
                let m = self.in_mem(v, fl)?;
                let out = self.temp(tl);
                for i in 0..fl.fields.count() {
                    let (a, b) = (fl.field(&cx, i), tl.field(&cx, i));
                    let src = self.add(m, fl.fields.offset(i).bytes());
                    let dst = self.add(out, tl.fields.offset(i).bytes());
                    let fv = self.load_val(src, a)?;
                    let nv = if a.ty == b.ty { fv } else { self.unsize(fv, a, b)? };
                    self.store_val(nv, dst, b)?;
                }
                return self.load_val(out, tl);
            }
        };
        let data = self.imm(v, fl)?;
        let (a, b) =
            self.tcx.struct_lockstep_tails_for_codegen(src_pointee, dst_pointee, TypingEnv::fully_monomorphized());
        let meta = match (a.kind(), b.kind()) {
            (ty::Array(_, n), ty::Slice(_)) => {
                let n = self.mono(*n).try_to_target_usize(self.tcx).ok_or("array length")?;
                self.konst(T::I32, n)
            }
            (_, ty::Dynamic(preds, ..)) => {
                if let ty::Dynamic(..) = a.kind() {
                    return Ok(v); // dyn to dyn: same vtable (no upcasting yet)
                }
                let principal = preds.principal().map(|p| self.tcx.instantiate_bound_regions_with_erased(p));
                let vid = self.tcx.vtable_allocation((a, principal));
                let (kind, target) = self.cgu.alloc_target(vid)?;
                self.reloc(kind, target, 0)
            }
            _ => return Err("unsizing"),
        };
        Ok(V::Pair(data, meta))
    }

    fn binop(&mut self, op: mir::BinOp, a: &Operand<'tcx>, b: &Operand<'tcx>) -> R<V> {
        let a = self.operand(a)?;
        let b = self.operand(b)?;
        self.binop_on(op, a, b)
    }

    fn binop_on(&mut self, op: mir::BinOp, (av, al): (V, TyAndLayout<'tcx>), (bv, bl): (V, TyAndLayout<'tcx>)) -> R<V> {
        use mir::BinOp as M;
        if al.ty.is_floating_point() {
            return Err("floating point");
        }
        // Fat pointers: equality compares both halves.
        if let Pass::Two(..) = pass_of(al, self.dl()) {
            let (x0, x1) = self.pair(av, al)?;
            let (y0, y1) = self.pair(bv, bl)?;
            let e0 = self.bin(B::Eq, x0, y0);
            let e1 = self.bin(B::Eq, x1, y1);
            let both = self.bin(B::And, e0, e1);
            return Ok(V::Imm(match op {
                M::Eq => both,
                M::Ne => self.bin_k(B::Xor, both, 1),
                M::Lt => self.bin(B::LtU, x0, y0),
                M::Le => self.bin(B::LeU, x0, y0),
                M::Gt => self.bin(B::GtU, x0, y0),
                M::Ge => self.bin(B::GeU, x0, y0),
                _ => return Err("arithmetic on fat pointers"),
            }));
        }
        if al.size.bytes() == 16 && !al.ty.is_raw_ptr() {
            let signed = matches!(al.ty.kind(), ty::Int(_));
            return self.binop128(op, (av, al), (bv, bl), signed);
        }
        let x = self.imm(av, al)?;
        let y = self.imm(bv, bl)?;
        if op == M::Offset {
            let pointee = self.layout(al.ty.builtin_deref(true).ok_or("offset")?)?;
            let y = self.convert(y, T::I32);
            let s = self.bin_k(B::Mul, y, pointee.size.bytes());
            return Ok(V::Imm(self.bin(B::Add, x, s)));
        }
        let (size, signed) =
            if al.ty.is_raw_ptr() || al.ty.is_ref() || al.ty.is_fn_ptr() { (4, false) } else { self.int_info(al.ty) };
        let signed = signed && !al.ty.is_bool() && !al.ty.is_char();
        let bits = size * 8;
        let arith = |s: &mut Self, o: B| -> Local {
            let r = s.bin(o, x, y);
            s.trunc(r, size)
        };
        let sx = |s: &mut Self, v: Local| s.sext(v, size);
        Ok(V::Imm(match op {
            M::Add | M::AddUnchecked => arith(self, B::Add),
            M::Sub | M::SubUnchecked => arith(self, B::Sub),
            M::Mul | M::MulUnchecked => arith(self, B::Mul),
            M::BitAnd => self.bin(B::And, x, y),
            M::BitOr => self.bin(B::Or, x, y),
            M::BitXor => self.bin(B::Xor, x, y),
            M::Div | M::Rem => {
                let o = match (op, signed) {
                    (M::Div, true) => B::DivS,
                    (M::Div, false) => B::DivU,
                    (_, true) => B::RemS,
                    _ => B::RemU,
                };
                let (p, q) = if signed { (sx(self, x), sx(self, y)) } else { (x, y) };
                let r = self.bin(o, p, q);
                self.trunc(r, size)
            }
            M::Shl | M::ShlUnchecked | M::Shr | M::ShrUnchecked => {
                let t = self.ty_of(x);
                let y = self.convert(y, t);
                let amt = self.bin_k(B::And, y, bits - 1);
                let r = match op {
                    M::Shl | M::ShlUnchecked => self.bin(B::Shl, x, amt),
                    _ if signed => {
                        let e = sx(self, x);
                        self.bin(B::ShrS, e, amt)
                    }
                    _ => self.bin(B::ShrU, x, amt),
                };
                self.trunc(r, size)
            }
            M::Eq => self.bin(B::Eq, x, y),
            M::Ne => self.bin(B::Ne, x, y),
            M::Lt | M::Le | M::Gt | M::Ge | M::Cmp => {
                let (p, q) = if signed { (sx(self, x), sx(self, y)) } else { (x, y) };
                let pick = |s: bool, a: B, b: B| if s { a } else { b };
                match op {
                    M::Lt => self.bin(pick(signed, B::LtS, B::LtU), p, q),
                    M::Le => self.bin(pick(signed, B::LeS, B::LeU), p, q),
                    M::Gt => self.bin(pick(signed, B::GtS, B::GtU), p, q),
                    M::Ge => self.bin(pick(signed, B::GeS, B::GeU), p, q),
                    _ => {
                        let lt = self.bin(pick(signed, B::LtS, B::LtU), p, q);
                        let gt = self.bin(pick(signed, B::GtS, B::GtU), p, q);
                        let d = self.bin(B::Sub, gt, lt);
                        self.trunc(d, 1)
                    }
                }
            }
            M::AddWithOverflow | M::SubWithOverflow | M::MulWithOverflow => {
                let (r, ov) = self.overflow(op, x, y, size, signed)?;
                return Ok(V::Pair(r, ov));
            }
            M::Offset => unreachable!(),
        }))
    }

    /// The full 128-bit product of two u64 values, from 32-bit limbs.
    fn mul_wide(&mut self, a: Local, b: Local) -> (Local, Local) {
        let m = self.konst(T::I64, 0xffff_ffff);
        let a0 = self.bin(B::And, a, m);
        let a1 = self.bin_k(B::ShrU, a, 32);
        let b0 = self.bin(B::And, b, m);
        let b1 = self.bin_k(B::ShrU, b, 32);
        let p00 = self.bin(B::Mul, a0, b0);
        let p01 = self.bin(B::Mul, a0, b1);
        let p10 = self.bin(B::Mul, a1, b0);
        let p11 = self.bin(B::Mul, a1, b1);
        let c = self.bin_k(B::ShrU, p00, 32);
        let x = self.bin(B::And, p01, m);
        let y = self.bin(B::And, p10, m);
        let mid = self.bin(B::Add, c, x);
        let mid = self.bin(B::Add, mid, y);
        let lo0 = self.bin(B::And, p00, m);
        let mids = self.bin_k(B::Shl, mid, 32);
        let lo = self.bin(B::Or, lo0, mids);
        let h1 = self.bin_k(B::ShrU, p01, 32);
        let h2 = self.bin_k(B::ShrU, p10, 32);
        let h3 = self.bin_k(B::ShrU, mid, 32);
        let hi = self.bin(B::Add, p11, h1);
        let hi = self.bin(B::Add, hi, h2);
        let hi = self.bin(B::Add, hi, h3);
        (lo, hi)
    }

    fn lt128(&mut self, (al, ah): (Local, Local), (bl, bh): (Local, Local), signed: bool) -> Local {
        let hl = self.bin(if signed { B::LtS } else { B::LtU }, ah, bh);
        let he = self.bin(B::Eq, ah, bh);
        let ll = self.bin(B::LtU, al, bl);
        let both = self.bin(B::And, he, ll);
        self.bin(B::Or, hl, both)
    }

    fn add128(&mut self, (al, ah): (Local, Local), (bl, bh): (Local, Local), sub: bool) -> (Local, Local) {
        if sub {
            let lo = self.bin(B::Sub, al, bl);
            let borrow = self.bin(B::LtU, al, bl);
            let borrow = self.convert(borrow, T::I64);
            let hi = self.bin(B::Sub, ah, bh);
            (lo, self.bin(B::Sub, hi, borrow))
        } else {
            let lo = self.bin(B::Add, al, bl);
            let carry = self.bin(B::LtU, lo, al);
            let carry = self.convert(carry, T::I64);
            let hi = self.bin(B::Add, ah, bh);
            (lo, self.bin(B::Add, hi, carry))
        }
    }

    fn shift128(&mut self, op: B, (al, ah): (Local, Local), s: Local) -> (Local, Local) {
        let s = self.convert(s, T::I64);
        let s = self.bin_k(B::And, s, 127);
        let sl = self.bin_k(B::And, s, 63);
        let big = self.bin_k(B::GeU, s, 64);
        let zero = self.konst(T::I64, 0);
        let sz = self.bin(B::Eq, sl, zero);
        let k64 = self.konst(T::I64, 64);
        let inv = self.bin(B::Sub, k64, sl);
        match op {
            B::Shl => {
                let lo_s = self.bin(B::Shl, al, sl);
                let a = self.bin(B::Shl, ah, sl);
                let carry = self.bin(B::ShrU, al, inv);
                let carry = self.select(sz, zero, carry);
                let hi_s = self.bin(B::Or, a, carry);
                let lo = self.select(big, zero, lo_s);
                let hi = self.select(big, lo_s, hi_s);
                (lo, hi)
            }
            _ => {
                let hi_s = self.bin(op, ah, sl);
                let a = self.bin(B::ShrU, al, sl);
                let carry = self.bin(B::Shl, ah, inv);
                let carry = self.select(sz, zero, carry);
                let lo_s = self.bin(B::Or, a, carry);
                let fill = if op == B::ShrS { self.bin_k(B::ShrS, ah, 63) } else { zero };
                let lo = self.select(big, hi_s, lo_s);
                let hi = self.select(big, fill, hi_s);
                (lo, hi)
            }
        }
    }

    fn binop128(
        &mut self,
        op: mir::BinOp,
        (av, al): (V, TyAndLayout<'tcx>),
        (bv, bl): (V, TyAndLayout<'tcx>),
        signed: bool,
    ) -> R<V> {
        use mir::BinOp as M;
        let a = self.halves(av, al)?;
        // Shift amounts may be any integer type.
        if matches!(op, M::Shl | M::ShlUnchecked | M::Shr | M::ShrUnchecked) {
            let s = if bl.size.bytes() == 16 { self.halves(bv, bl)?.0 } else { self.imm(bv, bl)? };
            let o = match op {
                M::Shl | M::ShlUnchecked => B::Shl,
                _ if signed => B::ShrS,
                _ => B::ShrU,
            };
            let (lo, hi) = self.shift128(o, a, s);
            return Ok(self.make128(lo, hi));
        }
        let b = self.halves(bv, bl)?;
        let pair = |s: &mut Self, o: B| {
            let lo = s.bin(o, a.0, b.0);
            let hi = s.bin(o, a.1, b.1);
            s.make128(lo, hi)
        };
        Ok(match op {
            M::Add | M::AddUnchecked | M::Sub | M::SubUnchecked => {
                let (lo, hi) = self.add128(a, b, matches!(op, M::Sub | M::SubUnchecked));
                self.make128(lo, hi)
            }
            M::BitAnd => pair(self, B::And),
            M::BitOr => pair(self, B::Or),
            M::BitXor => pair(self, B::Xor),
            M::Mul | M::MulUnchecked => {
                let (lo, hi) = self.mul_wide(a.0, b.0);
                let c1 = self.bin(B::Mul, a.0, b.1);
                let c2 = self.bin(B::Mul, a.1, b.0);
                let hi = self.bin(B::Add, hi, c1);
                let hi = self.bin(B::Add, hi, c2);
                self.make128(lo, hi)
            }
            M::Div | M::Rem => {
                // compiler_builtins provides these, compiled by this backend.
                let name = match (op, signed) {
                    (M::Div, false) => "__udivti3",
                    (M::Div, true) => "__divti3",
                    (_, false) => "__umodti3",
                    _ => "__modti3",
                };
                let out = self.temp_bytes(16, 16);
                let pa = self.make128(a.0, a.1);
                let pb = self.make128(b.0, b.1);
                let (V::Mem(pa), V::Mem(pb)) = (pa, pb) else { unreachable!() };
                let sig = self.cgu.sig(Sig { params: vec![T::I32, T::I32, T::I32], result: None });
                let f = self.cgu.fn_sym(name, sig);
                self.emit(Inst::Call { func: f, args: vec![out, pa, pb], ret: None });
                V::Mem(out)
            }
            M::Eq | M::Ne => {
                let e0 = self.bin(B::Eq, a.0, b.0);
                let e1 = self.bin(B::Eq, a.1, b.1);
                let e = self.bin(B::And, e0, e1);
                V::Imm(if op == M::Eq { e } else { self.bin_k(B::Xor, e, 1) })
            }
            M::Lt | M::Ge => {
                let lt = self.lt128(a, b, signed);
                V::Imm(if op == M::Lt { lt } else { self.bin_k(B::Xor, lt, 1) })
            }
            M::Gt | M::Le => {
                let gt = self.lt128(b, a, signed);
                V::Imm(if op == M::Gt { gt } else { self.bin_k(B::Xor, gt, 1) })
            }
            M::Cmp => {
                let lt = self.lt128(a, b, signed);
                let gt = self.lt128(b, a, signed);
                let d = self.bin(B::Sub, gt, lt);
                V::Imm(self.trunc(d, 1))
            }
            M::AddWithOverflow | M::SubWithOverflow => {
                let sub = op == M::SubWithOverflow;
                let r = self.add128(a, b, sub);
                let ov = if signed {
                    let t = if sub {
                        let p = self.bin(B::Xor, a.1, b.1);
                        let q = self.bin(B::Xor, a.1, r.1);
                        self.bin(B::And, p, q)
                    } else {
                        let p = self.bin(B::Xor, a.1, r.1);
                        let q = self.bin(B::Xor, b.1, r.1);
                        self.bin(B::And, p, q)
                    };
                    let sh = self.bin_k(B::ShrU, t, 63);
                    self.convert(sh, T::I32)
                } else if sub {
                    self.lt128(a, b, false)
                } else {
                    self.lt128(r, a, false)
                };
                let t = self.temp_bytes(32, 16);
                self.store(t, 0, 8, r.0);
                self.store(t, 8, 8, r.1);
                self.store(t, 16, 1, ov);
                V::Mem(t)
            }
            _ => return Err("128-bit multiplication with overflow"),
        })
    }

    fn overflow(&mut self, op: mir::BinOp, x: Local, y: Local, size: u64, signed: bool) -> R<(Local, Local)> {
        use mir::BinOp as M;
        let bits = size * 8;
        let sign = |s: &mut Self, v: Local| {
            let sh = s.bin_k(B::ShrU, v, bits - 1);
            let one = s.bin_k(B::And, sh, 1);
            s.convert(one, T::I32)
        };
        match op {
            M::AddWithOverflow | M::SubWithOverflow => {
                let o = if op == M::AddWithOverflow { B::Add } else { B::Sub };
                let r = self.bin(o, x, y);
                let r = self.trunc(r, size);
                let ov = if signed {
                    let t = if o == B::Add {
                        let p = self.bin(B::Xor, x, r);
                        let q = self.bin(B::Xor, y, r);
                        self.bin(B::And, p, q)
                    } else {
                        let p = self.bin(B::Xor, x, y);
                        let q = self.bin(B::Xor, x, r);
                        self.bin(B::And, p, q)
                    };
                    sign(self, t)
                } else if o == B::Add {
                    self.bin(B::LtU, r, x)
                } else {
                    self.bin(B::LtU, x, y)
                };
                Ok((r, ov))
            }
            _ => {
                if size <= 4 {
                    let (p, q) = if signed {
                        let a = self.sext(x, size);
                        let b = self.sext(y, size);
                        (self.un(U::ExtendS, a, T::I64), self.un(U::ExtendS, b, T::I64))
                    } else {
                        (self.convert(x, T::I64), self.convert(y, T::I64))
                    };
                    let wide = self.bin(B::Mul, p, q);
                    let r = self.un(U::Wrap, wide, T::I32);
                    let r = self.trunc(r, size);
                    let ov = if signed {
                        let back = self.sext(r, size);
                        let back = self.un(U::ExtendS, back, T::I64);
                        self.bin(B::Ne, back, wide)
                    } else {
                        let hi = self.bin_k(B::ShrU, wide, bits);
                        let z = self.konst(T::I64, 0);
                        self.bin(B::Ne, hi, z)
                    };
                    Ok((r, ov))
                } else {
                    let r = self.bin(B::Mul, x, y);
                    let zero = self.konst(T::I64, 0);
                    let one = self.konst(T::I64, 1);
                    let az = self.bin(B::Eq, x, zero);
                    if signed {
                        let m1 = self.konst(T::I64, u64::MAX);
                        let is_m1 = self.bin(B::Eq, x, m1);
                        let bad = self.bin(B::Or, az, is_m1);
                        let safe = self.select(bad, one, x);
                        let q = self.bin(B::DivS, r, safe);
                        let ne = self.bin(B::Ne, q, y);
                        let min = self.konst(T::I64, 1 << 63);
                        let bmin = self.bin(B::Eq, y, min);
                        let nz = self.bin_k(B::Xor, az, 1);
                        let general = self.bin(B::And, nz, ne);
                        Ok((r, self.select(is_m1, bmin, general)))
                    } else {
                        let safe = self.select(az, one, x);
                        let q = self.bin(B::DivU, r, safe);
                        let ne = self.bin(B::Ne, q, y);
                        let nz = self.bin_k(B::Xor, az, 1);
                        Ok((r, self.bin(B::And, nz, ne)))
                    }
                }
            }
        }
    }

    // --- terminators ---------------------------------------------------

    fn trap_block(&mut self) -> u32 {
        self.block()
    }

    fn terminator(&mut self, t: &mir::Terminator<'tcx>, _bb: BasicBlock) -> R<()> {
        let goto = |s: &Self, b: BasicBlock| s.bb[b.as_usize()];
        match &t.kind {
            TerminatorKind::Goto { target } => self.term(Term::Jump(goto(self, *target))),
            TerminatorKind::FalseEdge { real_target, .. } | TerminatorKind::FalseUnwind { real_target, .. } => {
                self.term(Term::Jump(goto(self, *real_target)))
            }
            TerminatorKind::SwitchInt { discr, targets } => {
                let (v, l) = self.operand(discr)?;
                let wide = if l.size.bytes() == 16 { Some(self.halves(v, l)?) } else { None };
                let x = match wide {
                    Some((lo, _)) => lo,
                    None => self.imm(v, l)?,
                };
                let t = self.ty_of(x);
                for (val, target) in targets.iter() {
                    let k = self.konst(t, val as u64);
                    let eq = self.bin(B::Eq, x, k);
                    let eq = match wide {
                        Some((_, hi)) => {
                            let kh = self.konst(T::I64, (val >> 64) as u64);
                            let e2 = self.bin(B::Eq, hi, kh);
                            self.bin(B::And, eq, e2)
                        }
                        None => eq,
                    };
                    let next = self.block();
                    let to = goto(self, target);
                    self.term(Term::Branch { cond: eq, then: to, other: next });
                    self.cur = next;
                }
                let o = goto(self, targets.otherwise());
                self.term(Term::Jump(o));
            }
            TerminatorKind::Return => {
                let sp = self.bin(B::Add, self.fp, self.frame_size);
                self.emit(Inst::GlobalSet { global: 0, src: sp });
                let l0 = self.local_layout[0];
                let r = match pass_of(l0, self.dl()) {
                    Pass::One(_) => match self.reg[0] {
                        Some(r) => Some(r.a),
                        None => match self.load_val(self.local_addr[0], l0)? {
                            V::Imm(x) => Some(x),
                            _ => return Err("return value"),
                        },
                    },
                    _ => None,
                };
                self.term(Term::Return(r));
            }
            TerminatorKind::Unreachable | TerminatorKind::UnwindResume | TerminatorKind::UnwindTerminate(_) => {
                self.term(Term::Trap)
            }
            TerminatorKind::Assert { cond, expected, target, .. } => {
                let (v, l) = self.operand(cond)?;
                let c = self.imm(v, l)?;
                let ok = goto(self, *target);
                let bad = self.trap_block();
                self.term(if *expected {
                    Term::Branch { cond: c, then: ok, other: bad }
                } else {
                    Term::Branch { cond: c, then: bad, other: ok }
                });
            }
            TerminatorKind::Drop { place, target, .. } => {
                let p = self.place(place)?;
                let ty = p.layout.ty;
                let inst = Instance::resolve_drop_glue(self.tcx, ty);
                let next = goto(self, *target);
                let noop = matches!(inst.def, InstanceKind::Shim(ty::ShimKind::DropGlue(_, None)));
                if noop || !ty.needs_drop(self.tcx, TypingEnv::fully_monomorphized()) {
                    self.term(Term::Jump(next));
                    return Ok(());
                }
                if let ty::Dynamic(..) = ty.kind() {
                    // The vtable's first entry is the drop glue.
                    let m = p.meta.ok_or("dyn drop without a vtable")?;
                    let f = self.load(m, 0, 4)?;
                    let skip = self.block();
                    let call = self.block();
                    let z = self.konst(T::I32, 0);
                    let isnull = self.bin(B::Eq, f, z);
                    self.term(Term::Branch { cond: isnull, then: skip, other: call });
                    self.cur = call;
                    let sig = self.cgu.sig(Sig { params: vec![T::I32], result: None });
                    self.emit(Inst::CallIndirect { sig, index: f, args: vec![p.addr], ret: None });
                    self.term(Term::Jump(next));
                    self.cur = skip;
                    self.term(Term::Jump(next));
                    return Ok(());
                }
                let ptr_ty = Ty::new_mut_ptr(self.tcx, ty);
                let pl = self.layout(ptr_ty)?;
                let v = match p.meta {
                    Some(m) => V::Pair(p.addr, m),
                    None => V::Imm(p.addr),
                };
                self.call_instance(inst, vec![(v, pl)], None, t.source_info.span)?;
                self.term(Term::Jump(next));
            }
            TerminatorKind::Call { func, args, destination, target, .. } => {
                self.call(func, args, destination, t.source_info.span)?;
                match target {
                    Some(b) => {
                        let to = goto(self, *b);
                        self.term(Term::Jump(to));
                    }
                    None => self.term(Term::Trap),
                }
            }
            TerminatorKind::TailCall { func, args, .. } => {
                let ret = Place::return_place();
                self.call(func, args, &ret, t.source_info.span)?;
                return self.terminator(
                    &mir::Terminator {
                        source_info: t.source_info,
                        kind: TerminatorKind::Return,
                        attributes: Default::default(),
                    },
                    _bb,
                );
            }
            TerminatorKind::InlineAsm { .. } => return Err("inline assembly"),
            TerminatorKind::Yield { .. } | TerminatorKind::CoroutineDrop => return Err("coroutines"),
        }
        Ok(())
    }

    fn call(
        &mut self,
        func: &Operand<'tcx>,
        args: &[rustc_span::Spanned<Operand<'tcx>>],
        dest: &Place<'tcx>,
        span: Span,
    ) -> R<()> {
        let fty = self.mono(func.ty(self.mir.expect("body"), self.tcx));
        let mut vals = Vec::new();
        for a in args {
            vals.push(self.operand(&a.node)?);
        }
        let dest = self.place(dest)?;
        match *fty.kind() {
            ty::FnDef(def_id, gargs) => {
                let inst = Instance::expect_resolve(
                    self.tcx,
                    TypingEnv::fully_monomorphized(),
                    def_id,
                    gargs.skip_binder(),
                    span,
                );
                // Rust-call: the last argument is a tuple of the real ones.
                let sig = fty.fn_sig(self.tcx);
                if sig.abi() == rustc_abi::ExternAbi::RustCall && !vals.is_empty() {
                    let (tv, tl) = vals.pop().expect("tuple");
                    let m = self.in_mem(tv, tl)?;
                    let cx = self.cx();
                    for f in 0..tl.fields.count() {
                        let fl = tl.field(&cx, f);
                        let at = self.add(m, tl.fields.offset(f).bytes());
                        let v = self.load_val(at, fl)?;
                        vals.push((v, fl));
                    }
                }
                if let InstanceKind::Shim(ty::ShimKind::DropGlue(_, t)) = inst.def
                    && t.is_none_or(|t| !t.needs_drop(self.tcx, TypingEnv::fully_monomorphized()))
                {
                    return Ok(()); // dropping this type does nothing
                }
                if let InstanceKind::Intrinsic(idef) = inst.def {
                    if self.intrinsic(inst, idef, &vals, dest, span)? {
                        return Ok(());
                    }
                    let fallback = self.tcx.intrinsic(idef).ok_or("intrinsic")?;
                    if fallback.must_be_overridden {
                        if std::env::var_os("FLUID_CG_VERBOSE").is_some() {
                            eprintln!("cellir: missing intrinsic {}", fallback.name);
                        }
                        return Err("intrinsic without a fallback");
                    }
                    let inst = Instance::new_raw(idef, inst.args);
                    return self.call_instance(inst, vals, Some(dest), span);
                }
                if let InstanceKind::Virtual(_, idx) = inst.def {
                    let (sv, sl) = vals[0];
                    let (data, vt) = self.pair(sv, sl)?;
                    let f = self.load(vt, idx as u64 * 4, 4)?;
                    let abi = self
                        .tcx
                        .fn_abi_of_instance(TypingEnv::fully_monomorphized().as_query_input((inst, List::empty())))
                        .map_err(|_| "abi")?;
                    let thin = abi.args[0].layout;
                    vals[0] = (V::Imm(data), thin);
                    return self.emit_call(abi, Callee::Indirect(f), vals, Some(dest), false, span);
                }
                self.call_instance(inst, vals, Some(dest), span)
            }
            ty::FnPtr(sig_tys, hdr) => {
                let (fv, fl) = self.operand(func)?;
                let f = self.imm(fv, fl)?;
                let sig = sig_tys.with(hdr);
                let abi = self
                    .tcx
                    .fn_abi_of_fn_ptr(TypingEnv::fully_monomorphized().as_query_input((sig, List::empty())))
                    .map_err(|_| "abi")?;
                if sig.abi() == rustc_abi::ExternAbi::RustCall {
                    return Err("rust-call through a pointer");
                }
                self.emit_call(abi, Callee::Indirect(f), vals, Some(dest), false, span)
            }
            _ => Err("call of a non-function"),
        }
    }

    fn call_instance(
        &mut self,
        inst: Instance<'tcx>,
        vals: Vec<(V, TyAndLayout<'tcx>)>,
        dest: Option<P<'tcx>>,
        span: Span,
    ) -> R<()> {
        // LLVM intrinsics behind `core::arch` (declared with the
        // "unadjusted" ABI; reachable through hints such as `spin_loop`):
        // the IR has no use for them.
        if let InstanceKind::LlvmIntrinsic(def_id) = inst.def {
            return match self.tcx.item_name(def_id).as_str() {
                "pause" => {
                    let _ = (vals, dest);
                    Ok(())
                }
                _ => Err("LLVM intrinsic"),
            };
        }
        let abi = self
            .tcx
            .fn_abi_of_instance(TypingEnv::fully_monomorphized().as_query_input((inst, List::empty())))
            .map_err(|_| "abi")?;
        let name = self.tcx.symbol_name(inst).name.to_string();
        let loc = inst.def.requires_caller_location(self.tcx);
        self.emit_call(abi, Callee::Direct(name), vals, dest, loc, span)
    }

    fn emit_call(
        &mut self,
        abi: &rustc_target::callconv::FnAbi<'tcx, Ty<'tcx>>,
        callee: Callee,
        mut vals: Vec<(V, TyAndLayout<'tcx>)>,
        dest: Option<P<'tcx>>,
        caller_location: bool,
        span: Span,
    ) -> R<()> {
        let (sig, passes) = lower_sig(self.tcx, abi);
        if caller_location {
            let loc = self.location(span)?;
            vals.push(loc);
        }
        if vals.len() != passes.len() {
            return Err("argument count");
        }
        let mut args = Vec::new();
        let ret_pass = pass_of(abi.ret.layout, self.dl());
        let sret = if matches!(ret_pass, Pass::Two(..) | Pass::Ptr) {
            let t = self.temp(abi.ret.layout);
            args.push(t);
            Some(t)
        } else {
            None
        };
        for ((v, l), p) in vals.into_iter().zip(&passes) {
            match p {
                Pass::Skip => {}
                Pass::One(t) => {
                    let x = self.imm(v, l)?;
                    args.push(self.convert(x, *t));
                }
                Pass::Two(..) => {
                    let (x, y) = self.pair(v, l)?;
                    args.extend([x, y]);
                }
                Pass::Ptr => {
                    let m = self.in_mem(v, l)?;
                    // The callee may write to its argument: give it a copy.
                    let c = self.temp(l);
                    self.memcopy(c, m, l.size.bytes());
                    args.push(c);
                }
            }
        }
        let ret = sig.result.map(|t| self.local(t));
        let sig_ix = self.cgu.sig(sig);
        match callee {
            Callee::Direct(name) => {
                let f = self.cgu.fn_sym(&name, sig_ix);
                self.emit(Inst::Call { func: f, args, ret });
            }
            Callee::Indirect(index) => self.emit(Inst::CallIndirect { sig: sig_ix, index, args, ret }),
        }
        if let Some(d) = dest {
            match (ret, sret) {
                (Some(r), _) => {
                    let r = if d.layout.size.bytes() <= 4 { self.convert(r, T::I32) } else { r };
                    self.put(V::Imm(r), d)?
                }
                (None, Some(t)) => self.put(V::Mem(t), d)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// `&'static Location` for a span, or the caller's when this function
    /// is `#[track_caller]`.
    fn location(&mut self, span: Span) -> R<(V, TyAndLayout<'tcx>)> {
        let ty = self.tcx.caller_location_ty();
        let l = self.layout(ty)?;
        if let Some(c) = self.caller_location {
            return Ok((V::Imm(c), l));
        }
        let cv = self.tcx.span_as_caller_location(span);
        Ok((self.const_value(cv, l)?, l))
    }

    /// Intrinsics the backend implements; `false` to use the fallback body.
    fn intrinsic(
        &mut self,
        inst: Instance<'tcx>,
        def_id: rustc_hir::def_id::DefId,
        vals: &[(V, TyAndLayout<'tcx>)],
        dest: P<'tcx>,
        span: Span,
    ) -> R<bool> {
        let name = self.tcx.item_name(def_id);
        let n = name.as_str();
        let arg = |s: &mut Self, i: usize| -> R<Local> { s.imm(vals[i].0, vals[i].1) };
        let tyarg = |i: usize| inst.args.type_at(i);
        match n {
            "black_box" | "transmute" | "transmute_unchecked" | "likely" | "unlikely" => {
                if vals[0].1.size != dest.layout.size {
                    return Err("transmute between sizes");
                }
                let m = self.in_mem(vals[0].0, vals[0].1)?;
                self.put(V::Mem(m), dest)?;
            }
            "assume"
            | "cold_path"
            | "assert_inhabited"
            | "assert_zero_valid"
            | "assert_mem_uninitialized_valid"
            | "atomic_fence"
            | "atomic_singlethreadfence" => {}
            "abort" | "unreachable" => {
                let after = self.block();
                self.term(Term::Trap);
                self.cur = after;
            }
            "copy_nonoverlapping" | "copy" => {
                let l = self.layout(tyarg(0))?;
                let (s, d, c) = (arg(self, 0)?, arg(self, 1)?, arg(self, 2)?);
                let len = self.bin_k(B::Mul, c, l.size.bytes());
                self.emit(Inst::MemCopy { dst: d, src: s, len });
            }
            "write_bytes" => {
                let l = self.layout(tyarg(0))?;
                let (d, v, c) = (arg(self, 0)?, arg(self, 1)?, arg(self, 2)?);
                let len = self.bin_k(B::Mul, c, l.size.bytes());
                self.emit(Inst::MemFill { dst: d, value: v, len });
            }
            "volatile_load" | "unaligned_volatile_load" | "read_via_copy" | "atomic_load" => {
                let p = arg(self, 0)?;
                let l = self.layout(tyarg(0))?;
                let v = self.load_val(p, l)?;
                self.put(v, dest)?;
            }
            "volatile_store" | "unaligned_volatile_store" | "write_via_move" | "atomic_store" => {
                let p = arg(self, 0)?;
                self.store_val(vals[1].0, p, vals[1].1)?;
            }
            "ctpop" | "ctlz" | "cttz" | "ctlz_nonzero" | "cttz_nonzero" => {
                let size = vals[0].1.size.bytes();
                let x = arg(self, 0)?;
                let r = match n {
                    "ctpop" => self.un(U::Popcnt, x, self.ty_of(x)),
                    "ctlz" | "ctlz_nonzero" => {
                        let c = self.un(U::Clz, x, self.ty_of(x));
                        if size < 4 { self.bin_k(B::Sub, c, 32 - size * 8) } else { c }
                    }
                    _ => {
                        let x = if size < 4 { self.bin_k(B::Or, x, 1 << (size * 8)) } else { x };
                        self.un(U::Ctz, x, self.ty_of(x))
                    }
                };
                let r = self.convert(r, T::I32);
                self.put(V::Imm(r), dest)?;
            }
            "rotate_left" | "rotate_right" => {
                let size = vals[0].1.size.bytes();
                let x = arg(self, 0)?;
                let s = arg(self, 1)?;
                let t = self.ty_of(x);
                let s = self.convert(s, t);
                let r = if size >= 4 {
                    self.bin(if n == "rotate_left" { B::Rotl } else { B::Rotr }, x, s)
                } else {
                    let bits = size * 8;
                    let s = self.bin_k(B::RemU, s, bits);
                    let bk = self.konst(t, bits);
                    let back = self.bin(B::Sub, bk, s);
                    let (l, r) = if n == "rotate_left" { (s, back) } else { (back, s) };
                    let a = self.bin(B::Shl, x, l);
                    let b = self.bin(B::ShrU, x, r);
                    let o = self.bin(B::Or, a, b);
                    self.trunc(o, size)
                };
                self.put(V::Imm(r), dest)?;
            }
            "bswap" => {
                let size = vals[0].1.size.bytes();
                let x = arg(self, 0)?;
                let t = self.ty_of(x);
                let mut acc = self.konst(t, 0);
                for i in 0..size {
                    let b = self.bin_k(B::ShrU, x, i * 8);
                    let b = self.bin_k(B::And, b, 0xff);
                    let b = self.bin_k(B::Shl, b, (size - 1 - i) * 8);
                    acc = self.bin(B::Or, acc, b);
                }
                self.put(V::Imm(acc), dest)?;
            }
            "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "unchecked_add" | "unchecked_sub" | "unchecked_mul"
            | "unchecked_div" | "unchecked_rem" | "exact_div" | "unchecked_shl" | "unchecked_shr"
            | "three_way_compare" | "add_with_overflow" | "sub_with_overflow" | "mul_with_overflow" => {
                use mir::BinOp as M;
                let op = match n {
                    "wrapping_add" | "unchecked_add" => M::Add,
                    "wrapping_sub" | "unchecked_sub" => M::Sub,
                    "wrapping_mul" | "unchecked_mul" => M::Mul,
                    "unchecked_div" | "exact_div" => M::Div,
                    "unchecked_rem" => M::Rem,
                    "unchecked_shl" => M::Shl,
                    "unchecked_shr" => M::Shr,
                    "three_way_compare" => M::Cmp,
                    "add_with_overflow" => M::AddWithOverflow,
                    "sub_with_overflow" => M::SubWithOverflow,
                    _ => M::MulWithOverflow,
                };
                let v = self.binop_vals(op, vals[0], vals[1])?;
                self.put(v, dest)?;
            }
            "saturating_add" | "saturating_sub" if vals[0].1.size.bytes() <= 8 => {
                use mir::BinOp as M;
                let size = vals[0].1.size.bytes();
                let signed = matches!(vals[0].1.ty.kind(), ty::Int(_));
                let (x, y) = (arg(self, 0)?, arg(self, 1)?);
                let op = if n == "saturating_add" { M::AddWithOverflow } else { M::SubWithOverflow };
                let (r, ov) = self.overflow(op, x, y, size, signed)?;
                let t = self.ty_of(r);
                let bits = size * 8;
                let all = if size >= 8 { u64::MAX } else { (1u64 << bits) - 1 };
                let sat = if signed {
                    // Overflow towards the sign of x: MIN if x < 0, else MAX.
                    let xs = self.bin_k(B::ShrU, x, bits - 1);
                    let xs = self.bin_k(B::And, xs, 1);
                    let max = self.konst(t, all >> 1);
                    let min = self.konst(t, (all >> 1) + 1);
                    let neg = self.convert(xs, T::I32);
                    self.select(neg, min, max)
                } else if n == "saturating_add" {
                    self.konst(t, all)
                } else {
                    self.konst(t, 0)
                };
                let r = self.select(ov, sat, r);
                self.put(V::Imm(r), dest)?;
            }
            "compare_bytes" | "raw_eq" => {
                // A byte loop: the first difference decides.
                let (a, b, len) = if n == "raw_eq" {
                    let l = self.layout(tyarg(0))?;
                    (arg(self, 0)?, arg(self, 1)?, self.konst(T::I32, l.size.bytes()))
                } else {
                    (arg(self, 0)?, arg(self, 1)?, arg(self, 2)?)
                };
                let i = self.local(T::I32);
                let res = self.local(T::I32);
                self.emit(Inst::Const { dst: i, value: 0 });
                self.emit(Inst::Const { dst: res, value: 0 });
                let head = self.block();
                let body = self.block();
                let differ = self.block();
                let done = self.block();
                self.term(Term::Jump(head));
                self.cur = head;
                let more = self.bin(B::LtU, i, len);
                self.term(Term::Branch { cond: more, then: body, other: done });
                self.cur = body;
                let pa = self.bin(B::Add, a, i);
                let pb = self.bin(B::Add, b, i);
                let x = self.load(pa, 0, 1)?;
                let y = self.load(pb, 0, 1)?;
                let one = self.konst(T::I32, 1);
                self.emit(Inst::Bin { op: B::Add, dst: i, a: i, b: one });
                let ne = self.bin(B::Ne, x, y);
                let next = head;
                self.term(Term::Branch { cond: ne, then: differ, other: next });
                self.cur = differ;
                let lt = self.bin(B::LtU, x, y);
                let m1 = self.konst(T::I32, u32::MAX as u64);
                let r = self.select(lt, m1, one);
                self.emit(Inst::Copy { dst: res, src: r });
                self.term(Term::Jump(done));
                self.cur = done;
                let out = if n == "raw_eq" { self.un(U::Eqz, res, T::I32) } else { res };
                self.put(V::Imm(out), dest)?;
            }
            "ptr_offset_from" | "ptr_offset_from_unsigned" => {
                let l = self.layout(tyarg(0))?;
                let (a, b) = (arg(self, 0)?, arg(self, 1)?);
                let d = self.bin(B::Sub, a, b);
                let r = self.bin_k(if n == "ptr_offset_from" { B::DivS } else { B::DivU }, d, l.size.bytes().max(1));
                self.put(V::Imm(r), dest)?;
            }
            "arith_offset" => {
                let l = self.layout(tyarg(0))?;
                let (p, k) = (arg(self, 0)?, arg(self, 1)?);
                let s = self.bin_k(B::Mul, k, l.size.bytes());
                let r = self.bin(B::Add, p, s);
                self.put(V::Imm(r), dest)?;
            }
            "ptr_guaranteed_cmp" => {
                let (a, b) = (arg(self, 0)?, arg(self, 1)?);
                let r = self.bin(B::Eq, a, b);
                self.put(V::Imm(r), dest)?;
            }
            "select_unpredictable" => {
                let c = arg(self, 0)?;
                let (a, b) = (self.in_mem(vals[1].0, vals[1].1)?, self.in_mem(vals[2].0, vals[2].1)?);
                let p = self.select(c, a, b);
                self.put(V::Mem(p), dest)?;
            }
            "discriminant_value" => {
                let p = arg(self, 0)?;
                let l = self.layout(tyarg(0))?;
                let d = self.get_discr(P { addr: p, meta: None, layout: l, reg: None }, dest.layout.size.bytes())?;
                self.put(V::Imm(d), dest)?;
            }
            "caller_location" => {
                let (v, _) = self.location(span)?;
                self.put(v, dest)?;
            }
            "ptr_metadata" => {
                let v = match vals[0].0 {
                    V::Pair(_, m) => V::Imm(m),
                    V::Mem(a) if !dest.layout.is_zst() => {
                        let (_, m) = self.pair(V::Mem(a), vals[0].1)?;
                        V::Imm(m)
                    }
                    _ => V::Zst,
                };
                self.put(v, dest)?;
            }
            "aggregate_raw_ptr" => {
                let d = arg(self, 0)?;
                let v = if vals[1].1.is_zst() { V::Imm(d) } else { V::Pair(d, arg(self, 1)?) };
                self.put(v, dest)?;
            }
            "const_eval_select" => {
                // (args tuple, const fn, runtime fn): call the runtime one.
                let ty::FnDef(def, gargs) = *vals[2].1.ty.kind() else { return Err("const_eval_select") };
                let rt = Instance::expect_resolve(
                    self.tcx,
                    TypingEnv::fully_monomorphized(),
                    def,
                    gargs.skip_binder(),
                    span,
                );
                let (tv, tl) = vals[0];
                let m = self.in_mem(tv, tl)?;
                let cx = self.cx();
                let mut args = Vec::new();
                for f in 0..tl.fields.count() {
                    let fl = tl.field(&cx, f);
                    let at = self.add(m, tl.fields.offset(f).bytes());
                    args.push((self.load_val(at, fl)?, fl));
                }
                self.call_instance(rt, args, Some(dest), span)?;
            }
            "atomic_xchg" | "atomic_xadd" | "atomic_xsub" | "atomic_and" | "atomic_or" | "atomic_xor"
            | "atomic_nand" => {
                let p = arg(self, 0)?;
                let size = vals[1].1.size.bytes();
                let old = self.load(p, 0, size)?;
                let v = arg(self, 1)?;
                let v = self.convert(v, self.ty_of(old));
                let new = match n {
                    "atomic_xchg" => v,
                    "atomic_xadd" => self.bin(B::Add, old, v),
                    "atomic_xsub" => self.bin(B::Sub, old, v),
                    "atomic_and" => self.bin(B::And, old, v),
                    "atomic_or" => self.bin(B::Or, old, v),
                    "atomic_xor" => self.bin(B::Xor, old, v),
                    _ => {
                        let a = self.bin(B::And, old, v);
                        self.bin_k(B::Xor, a, u64::MAX)
                    }
                };
                self.store(p, 0, size, new);
                self.put(V::Imm(old), dest)?;
            }
            "atomic_cxchg" | "atomic_cxchgweak" => {
                let p = arg(self, 0)?;
                let size = vals[1].1.size.bytes();
                let old = self.load(p, 0, size)?;
                let (e, nv) = (arg(self, 1)?, arg(self, 2)?);
                let ok = self.bin(B::Eq, old, e);
                let w = self.select(ok, nv, old);
                self.store(p, 0, size, w);
                self.put(V::Pair(old, ok), dest)?;
            }
            "size_of" | "align_of" | "min_align_of" | "needs_drop" | "type_name" | "type_id" | "variant_count"
            | "size_of_val" | "align_of_val"
                if vals.is_empty() || !matches!(n, "size_of_val" | "align_of_val") =>
            {
                let cv = self
                    .tcx
                    .const_eval_instance(TypingEnv::fully_monomorphized(), inst, span)
                    .map_err(|_| "intrinsic constant")?;
                let v = self.const_value(cv, dest.layout)?;
                self.put(v, dest)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn binop_vals(&mut self, op: mir::BinOp, a: (V, TyAndLayout<'tcx>), b: (V, TyAndLayout<'tcx>)) -> R<V> {
        // Reuse `binop` through temporaries holding the operand values.
        self.binop_on(op, a, b)
    }
}

/// Which MIR locals can live in an IR local instead of the shadow
/// stack: those used only whole (read, assigned, or a call's
/// destination) or through a leading deref, which reads the pointer
/// whole. A local that is borrowed, projected into, dropped or has its
/// discriminant read or set needs an address, so it stays in memory.
/// Rust guarantees that nothing else can reach a local that is never
/// borrowed, so keeping it out of linear memory changes nothing a
/// well-defined program can see. This is the backend's own analysis (the
/// IR has no aliasing rules, so it cannot be done on the IR); its output
/// is validated IR like any other, so a mistake here can break the cell
/// but not the isolation of others.
///
/// A scalar pair can also be used one half at a time, through a field
/// projection; the result lists the fields so used (the caller checks
/// that each is a half, with [`pair_half`]). `None`: needs memory.
///
/// Callers also require a scalar layout of 1, 2, 4 or 8 bytes, or a pair
/// of them.
fn promotable(mir: &mir::Body<'_>) -> Vec<Option<Vec<usize>>> {
    use rustc_middle::mir::visit::{
        MutatingUseContext as Mu, NonMutatingUseContext as Nu, PlaceContext as Pc, Visitor,
    };
    struct Uses(Vec<Option<Vec<usize>>>);
    fn whole(ctx: Pc) -> bool {
        matches!(ctx, Pc::NonMutatingUse(Nu::Copy | Nu::Move) | Pc::MutatingUse(Mu::Store | Mu::Call) | Pc::NonUse(_))
    }
    impl<'tcx> Visitor<'tcx> for Uses {
        fn visit_place(&mut self, place: &Place<'tcx>, ctx: Pc, _: mir::Location) {
            let i = place.local.as_usize();
            let p = &place.projection;
            let field = match (p.first(), p.get(1)) {
                (None, _) => whole(ctx).then_some(None),
                (Some(ProjectionElem::Deref), _) => Some(None),
                (Some(ProjectionElem::Field(f, _)), None) => whole(ctx).then_some(Some(f.as_usize())),
                (Some(ProjectionElem::Field(f, _)), Some(ProjectionElem::Deref)) => Some(Some(f.as_usize())),
                _ => None,
            };
            match (field, &mut self.0[i]) {
                (None, slot) => *slot = None,
                (Some(Some(f)), Some(fields)) if !fields.contains(&f) => fields.push(f),
                _ => {}
            }
            // Index locals inside the projection are read whole: fine.
        }
    }
    let mut u = Uses(vec![Some(Vec::new()); mir.local_decls.len()]);
    u.visit_body(mir);
    u.0
}

/// Which half (0 or 1) of a scalar pair field `f` is, if it is exactly
/// one: a scalar at the half's offset with the half's size.
fn pair_half<'tcx>(cx: &LayoutCx<'tcx>, l: TyAndLayout<'tcx>, f: usize) -> Option<u8> {
    let BackendRepr::ScalarPair { a, b, b_offset } = l.backend_repr else { return None };
    if !matches!(l.variants, Variants::Single { .. }) || f >= l.fields.count() {
        return None;
    }
    let fl = l.field(cx, f);
    if fl.is_zst() || !matches!(fl.backend_repr, BackendRepr::Scalar(_)) {
        return None;
    }
    let off = l.fields.offset(f);
    let dl = cx.data_layout();
    if off == Size::ZERO && fl.size == a.size(dl) {
        Some(0)
    } else if off == b_offset && fl.size == b.size(dl) {
        Some(1)
    } else {
        None
    }
}

enum Callee {
    Direct(String),
    Indirect(Local),
}

fn elem_sub<'tcx>(from: u64, to: u64, from_end: bool) -> mir::PlaceElem<'tcx> {
    ProjectionElem::Subslice { from, to, from_end }
}
fn elem_owned<'tcx>(e: mir::PlaceElem<'tcx>) -> mir::PlaceElem<'tcx> {
    e
}
