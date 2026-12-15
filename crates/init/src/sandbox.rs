// SPDX-License-Identifier: MPL-2.0
//! Starting the sandbox rung: the sandbox host (`cells/src/bin/sandbox.rs`)
//! and the IR cells placed in it, all in one address space.
//!
//! The supervisor is the only component that turns IR into executable
//! code (decided 2026-12-14): for each cell it decodes and validates the
//! IR, compiles it with `cellir::x64`, writes the code into fresh frames,
//! vouches for them with the `CodeSigning` capability (spec I7, O1), and
//! gives up its writable capabilities to them. Then it lays out the
//! cell's memory, its record for the host (`rt::sandbox::Instance`), its
//! capability window, and a host thread. The layout is in `rt::sandbox`.
//!
//! Each cell's memory (heap pages included) and globals also get a
//! shadow copy in the supervisor ([`Checkpoint`]): its initial state, and
//! for `checkpoint=yes` cells the state at its last commit, kept
//! copy-on-write as for native cells. Recovering one cell copies its
//! shadows back and restarts its thread (`Supervisor::recover_member`).

use crate::Slots;
use crate::checkpoint::Checkpoint;
use crate::supervisor::{self as sup, CHECKPOINT_BASE, CHECKPOINT_WINDOW, PAGE, R, SCRATCH, Service, W};
use alloc::vec;
use boot_abi::elf::Elf;
use cellir::{Module, Ty};
use rt::cell as abi;
use rt::sandbox::{self as sb, ATTACH_PAGES, Ctx, Instance, NONE, import};
use rt::sys::{self, init_slots as slots, kind, perm};

/// An IR cell placed in the sandbox.
#[derive(Clone, Copy, Default)]
pub struct Member {
    pub name: &'static str,
    pub image: &'static [u8],
    /// Its badge, as if it ran on its own.
    pub id: u64,
    /// The member it is fused into (fused rung, Phase 8): that member's
    /// calls to it are compiled into direct calls, and the two are one
    /// recovery unit.
    pub fused_into: Option<u8>,
}

/// The cells of one sandbox.
#[derive(Default)]
pub struct Members {
    pub items: [Member; sb::MAX_INSTANCES as usize],
    pub len: usize,
}

impl Members {
    pub fn get(&self) -> &[Member] {
        &self.items[..self.len]
    }
}

const TABLE_PAGES: u64 = 32;
const SPACE_PAGES: u64 = 96;

/// The manifest an IR cell carries (its `fluid.manifest` section), as a
/// string inside the image.
pub fn manifest(image: &'static [u8]) -> Result<&'static str, &'static str> {
    let m = cellir::decode(image).map_err(|_| "not a valid IR module")?;
    let text = m.custom(b"fluid.manifest").ok_or("IR cell has no manifest")?;
    let at = image.windows(text.len().max(1)).position(|w| w == text).ok_or("manifest not found")?;
    core::str::from_utf8(&image[at..at + text.len()]).map_err(|_| "manifest is not UTF-8")
}

/// The host's number for each of the module's imports.
fn imports(m: &Module) -> Result<[u8; import::MAX], &'static str> {
    let mut out = [0u8; import::MAX];
    if m.imports.len() > import::MAX {
        return Err("too many imports");
    }
    for (i, imp) in m.imports.iter().enumerate() {
        let sig = &m.sigs[imp.sig as usize];
        let (n, params, result): (u8, &[Ty], Option<Ty>) = match imp.name.as_slice() {
            b"fluid_syscall" => (import::SYSCALL, &[Ty::I64; 7], Some(Ty::I64)),
            b"fluid_rdtsc" => (import::RDTSC, &[], Some(Ty::I64)),
            // The panic message: its address in the cell's memory and its
            // length (i32 each).
            b"fluid_abort" => (import::ABORT, &[Ty::I32, Ty::I32], None),
            // Compiled inline (`cellir::x64::compile_fused`); the host only
            // answers `fluid_fused` when the call is not fused.
            b"fluid_fused" => (import::FUSED, &[Ty::I64; 6], Some(Ty::I64)),
            b"fluid_aux_get" => (import::NONE_HOST, &[], Some(Ty::I64)),
            b"fluid_aux_set" => (import::NONE_HOST, &[Ty::I64], None),
            // The planted compiler bug of the memory-key test.
            #[cfg(feature = "planted-bug")]
            b"fluid_poke" => (import::NONE_HOST, &[Ty::I64; 2], None),
            _ => return Err("imports a function the sandbox does not provide"),
        };
        // `fluid_syscall` also takes two pointers (i32) after the words.
        let ok = match n {
            import::SYSCALL => sig.params.len() == 9 && sig.params[..7] == *params && sig.params[7..] == [Ty::I32; 2],
            _ => sig.params == params,
        };
        if !ok || sig.result != result {
            return Err("an import has the wrong signature");
        }
        out[i] = n;
    }
    Ok(out)
}

/// Fills a fresh frame from `bytes` at `offset` within it (through the
/// scratch window).
fn fill(f: u64, offset: usize, bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.is_empty() {
        return Ok(());
    }
    let e = |_| "out of memory or slots";
    sys::map(slots::SELF_SPACE, f, SCRATCH, perm::READ | perm::WRITE).map_err(e)?;
    // SAFETY: the frame is mapped read-write at SCRATCH, and the caller
    // keeps `offset + bytes.len()` within the page.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), (SCRATCH as *mut u8).add(offset), bytes.len()) };
    sys::unmap(f).map_err(e)
}

/// Maps `bytes` (padded to whole pages) at `at` in `space`, from fresh
/// frames carved from `mem`; `each` gets every (frame, address).
fn map_bytes(
    bytes: &[u8],
    at: u64,
    space: u64,
    mem: u64,
    s: &mut Slots,
    key: &dyn Fn(usize) -> u64,
    each: &mut dyn FnMut(u64, u64),
) -> Result<(), &'static str> {
    let e = |_| "out of memory or slots";
    for (i, chunk) in bytes.chunks(PAGE as usize).enumerate() {
        let f = s.take();
        let v = at + i as u64 * PAGE;
        sys::retype(mem, kind::FRAME, 1, slots::SELF_CAP_TABLE, f).map_err(e)?;
        fill(f, 0, chunk)?;
        sys::map(space, f, v, perm::READ | perm::WRITE | key(i)).map_err(e)?;
        each(f, v);
    }
    Ok(())
}

/// What `start` set up, for recovering or moving one cell later.
#[derive(Clone, Copy, Default)]
pub struct Started {
    /// The host's entry point.
    pub entry: u64,
    /// The host's capability table (each instance has a window in it).
    pub table: u64,
    /// Instance `k`'s host thread.
    pub threads: [u64; sb::MAX_INSTANCES as usize],
    /// Offset of the trap exit in instance `k`'s code
    /// (`cellir::x64::Compiled::exit`).
    pub exits: [u32; sb::MAX_INSTANCES as usize],
    /// SHA-256 of instance `k`'s IR as shipped and of its compiled code,
    /// for bug reports (`crate::lowering::report`).
    pub ir_hash: [[u8; 32]; sb::MAX_INSTANCES as usize],
    pub code_hash: [[u8; 32]; sb::MAX_INSTANCES as usize],
}

/// Where the supervisor sees instance `k`'s record (`rt::sandbox::Instance`).
pub const fn record_view(k: u64) -> u64 {
    0x5000_0000 + k * RECORD_PAGES * PAGE
}

/// Pages of the record before the globals.
const RECORD_PAGES: u64 = sb::globals_offset() / PAGE;

/// Instance `k`'s record, through the supervisor's view of it. Fields the
/// host owns may change under it: only atomics and plain stores of
/// fields the host does not touch meanwhile (the cell is stopped).
pub fn record(k: usize) -> &'static mut Instance {
    // SAFETY: `start` mapped the record's pages there, read-write, for
    // the life of the sandbox; the record fits in them.
    unsafe { &mut *(record_view(k as u64) as *mut Instance) }
}

const _: () = assert!(size_of::<Instance>() as u64 <= RECORD_PAGES * PAGE);
const _: () = assert!(core::mem::offset_of!(Instance, index) as u64 == PAGE);

/// Where the supervisor maps an IR cell's pages, shadows and pristine
/// copies: the upper half of the cell's checkpoint window, so they do not
/// collide with its native placement's.
const fn ir_window(id: u64) -> u64 {
    CHECKPOINT_BASE + id * CHECKPOINT_WINDOW + CHECKPOINT_WINDOW / 2
}

/// Most pages of one IR cell that are checkpointed (memory, heap and
/// globals).
const MAX_SHADOWED: usize = crate::checkpoint::MAX_PAGES;

/// Starts the sandbox host with `members`, running those marked `active`;
/// the others stay dormant (compiled and laid out, thread not started)
/// until a placement moves them here. `ckpts` is indexed by cell id - 1,
/// like the supervisor's own table of cells.
#[allow(clippy::too_many_arguments)]
pub fn start(
    host: &'static [u8],
    members: &[Member],
    active: &[bool],
    host_id: u64,
    mem: u64,
    fault_ep: u64,
    services: &[Option<Service>],
    s: &mut Slots,
    ckpts: &mut [Checkpoint],
) -> Result<Started, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";
    if members.len() as u64 > sb::MAX_INSTANCES {
        return Err("too many cells for one sandbox");
    }
    let elf = Elf::parse(host).map_err(|_| "sandbox host is not a valid ELF executable")?;
    let (table, space) = (s.take(), s.take());
    sys::retype(mem, kind::CAP_TABLE, TABLE_PAGES, me, table).map_err(e)?;
    sys::retype(mem, kind::ADDRESS_SPACE, SPACE_PAGES, me, space).map_err(e)?;
    sup::load_elf(&elf, mem, space, s, true, &mut |_, _| {})?;
    sys::derive(space, table, abi::SELF_SPACE, R | W, 0).map_err(e)?;
    sys::derive(fault_ep, table, abi::SUPERVISOR, W, host_id).map_err(e)?;
    sys::derive(table, table, sb::HOST_TABLE, R | W, 0).map_err(e)?;

    // Parsed once, kept off the heap (see `crate::heap`).
    let mut manifests: [sup::Manifest<'static>; sb::MAX_INSTANCES as usize] = Default::default();
    for (k, m) in members.iter().enumerate() {
        manifests[k] = sup::parse(manifest(m.image)?)?;
    }
    let manifests = &manifests[..members.len()];
    let mut threads = [0u64; sb::MAX_INSTANCES as usize];
    let mut exits = [0u32; sb::MAX_INSTANCES as usize];
    let mut ir_hash = [[0u8; 32]; sb::MAX_INSTANCES as usize];
    let mut code_hash = [[0u8; 32]; sb::MAX_INSTANCES as usize];
    let mut scanned = 0;
    for (k, (member, man)) in members.iter().zip(manifests).enumerate() {
        let k64 = k as u64;
        // The memory-key rung: this cell's pages and its thread's stack get
        // their own protection keys when the CPU has them.
        let keyed = sb::keys_on();
        if keyed && k64 >= sb::KEYED {
            return Err("more IR cells than protection keys");
        }
        let (mem_key, stack_key) =
            if keyed { (perm::key(sb::memory_key(k64)), perm::key(sb::stack_key(k64))) } else { (0, 0) };
        if man.pci.is_some() {
            return Err("an IR cell asks for a PCI device, which the sandbox does not offer yet");
        }
        let module = cellir::decode(member.image).map_err(|_| "not a valid IR module")?;
        cellir::validate(&module).map_err(|_| "IR does not validate")?;
        // The IR optimiser is not trusted: its output is validated again.
        let lowering = crate::lowering::get();
        let (module, _) = cellir::opt::optimise(module, &lowering.profile);
        cellir::validate(&module).map_err(|_| "optimised IR does not validate")?;
        let imports = imports(&module)?;
        let export = |name: &[u8], params: &[Ty], result: Option<Ty>| -> Result<Option<u32>, &'static str> {
            match module.export(name) {
                Some(f) => {
                    let sig = module.sig_of(f).ok_or("bad export")?;
                    if sig.params != params || sig.result != result {
                        return Err("an export has the wrong signature");
                    }
                    Ok(Some(f))
                }
                None => Ok(None),
            }
        };
        let entry = export(b"_start", &[], None)?.ok_or("IR cell has no _start")?;
        let dispatch = export(b"fluid_dispatch", &[Ty::I64; 7], Some(Ty::I64))?;
        let resume = export(b"fluid_resume", &[], None)?;
        let resume_sp = export(b"fluid_resume_sp", &[], Some(Ty::I64))?;
        // Pages to checkpoint: (frame, address in the host).
        let mut shadowed = [(0u64, 0u64); MAX_SHADOWED];
        let mut nshadowed = 0;
        let mut shadow = |f: u64, v: u64| {
            if let Some(x) = shadowed.get_mut(nshadowed) {
                *x = (f, v);
            }
            nshadowed += 1;
        };

        // Calls to members fused into this one go straight to their code.
        let mut links = [cellir::x64::Link { ep: 0, ctx: 0, badge: 0 }; abi::MAX_USES as usize];
        let mut nlinks = 0;
        let mut fused = [NONE; 4];
        for (i, want) in man.uses.split(',').filter(|u| !u.is_empty()).enumerate().take(links.len()) {
            let want = want.trim_end_matches('?');
            let Some(j) = manifests.iter().position(|o| o.provides == Some(want)) else { continue };
            if members[j].fused_into == Some(k as u8) {
                links[nlinks] =
                    cellir::x64::Link { ep: abi::USES + i as u64, ctx: sb::info(j as u64), badge: member.id };
                if let Some(f) = fused.get_mut(nlinks) {
                    *f = j as u8;
                }
                nlinks += 1;
            }
        }
        let fused_op = match member.fused_into {
            Some(_) => export(b"fluid_op", &[Ty::I64; 6], Some(Ty::I64))?.ok_or("a fused cell has no fluid_op")?,
            None => 0,
        };
        // Code: compiled here, vouched for, read+execute in the host.
        ir_hash[k] = cellir::sha256::sha256(member.image);
        let compiled = crate::codecache::get(member.name, &ir_hash[k], &module, &links[..nlinks], lowering, s);
        exits[k] = compiled.exit;
        // No instruction that changes key rights or enters the substrate,
        // at any byte offset (ERIM's inspection): a hijacked cell finds
        // none in its own code, only the host's gated ones.
        if let Some((at, what)) = sandbox_core::scan(&compiled.code) {
            let around = &compiled.code[at.saturating_sub(8)..(at + 8).min(compiled.code.len())];
            rt::println!(
                "supervisor: refused {}: its compiled code holds `{}` at offset {at:#x} ({around:02x?})",
                member.name,
                what.name()
            );
            return Err("compiled code holds a forbidden instruction");
        }
        scanned += compiled.code.len();
        code_hash[k] = cellir::sha256::sha256(&compiled.code);
        for (i, chunk) in compiled.code.chunks(PAGE as usize).enumerate() {
            let f = s.take();
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            fill(f, 0, chunk)?;
            let t = sup::vouch(f, s)?;
            sys::map(space, t, sb::code(k64) + i as u64 * PAGE, perm::READ | perm::EXECUTE).map_err(e)?;
        }

        // Memory: the module's pages with its data and heap, then the
        // attach window (frames the host maps and swaps itself).
        let mem_bytes = u64::from(module.mem_min) * cellir::PAGE;
        let heap_at = match module.custom(b"fluid.heap") {
            Some(b) if b.len() == 4 => u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            _ if man.heap > sb::IR_HEAP_MAX => return Err("IR cell asks for more heap pages than the sandbox holds"),
            _ if man.heap == 0 => 0,
            _ => return Err("IR cell asks for heap pages but its module reserves none"),
        };
        if heap_at % PAGE != 0 || heap_at + man.heap * PAGE > mem_bytes {
            return Err("IR cell's heap is not inside its memory");
        }
        for i in 0..mem_bytes / PAGE {
            let (lo, hi) = (i * PAGE, (i + 1) * PAGE);
            let f = s.take();
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            for d in &module.data {
                let (start, end) = (u64::from(d.offset), u64::from(d.offset) + d.bytes.len() as u64);
                let (a, b) = (start.max(lo), end.min(hi));
                if a < b {
                    fill(f, (a - lo) as usize, &d.bytes[(a - start) as usize..(b - start) as usize])?;
                }
            }
            sys::map(space, f, sb::memory(k64) + lo, perm::READ | perm::WRITE | mem_key).map_err(e)?;
            if man.heap > 0 && (heap_at..heap_at + man.heap * PAGE).contains(&lo) {
                // Back to back from the same memory, so contiguous.
                let window = sb::SLOT_BASE + k64 * sb::WINDOW + abi::HEAP_FRAMES + (lo - heap_at) / PAGE;
                sys::derive(f, table, window, R | W, 0).map_err(e)?;
            }
            shadow(f, sb::memory(k64) + lo);
        }
        for n in 0..ATTACH_PAGES {
            let f = s.take();
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            sys::derive(f, table, sb::ATTACH_SLOTS + k64 * ATTACH_PAGES + n, R | W, 0).map_err(e)?;
        }

        // The record, then (on its own pages) the globals and the table.
        let globals_at = sb::globals_offset() as usize;
        let table_at = globals_at + 8 * module.globals.len();
        let size = table_at + size_of::<cellir::x64::Entry>() * module.table.len();
        let mut rec = vec![0u64; size.div_ceil(8)];
        let mut name = [0u8; 16];
        let n = member.name.len().min(16);
        name[..n].copy_from_slice(&member.name.as_bytes()[..n]);
        let mut routes = [NONE; abi::MAX_USES as usize];
        for (i, want) in man.uses.split(',').filter(|u| !u.is_empty()).enumerate().take(routes.len()) {
            let want = want.trim_end_matches('?');
            if let Some(j) = manifests.iter().position(|o| o.provides == Some(want)) {
                routes[i] = j as u8;
            }
        }
        let info = sb::info(k64);
        let instance = Instance {
            ctx: Ctx {
                mem_base: sb::memory(k64),
                mem_size: mem_bytes + ATTACH_PAGES * PAGE,
                globals: info + globals_at as u64,
                table: info + table_at as u64,
                // No growth: only the pages above are mapped.
                mem_max_pages: u64::from(module.mem_min) + 1,
                fused_op: if member.fused_into.is_some() {
                    sb::code(k64) + u64::from(compiled.funcs[fused_op as usize])
                } else {
                    0
                },
                ..Ctx::default()
            },
            index: k64,
            code: sb::code(k64),
            name,
            id: member.id,
            start: u64::from(compiled.funcs[entry as usize]),
            dispatch: dispatch.map_or(0, |f| u64::from(compiled.funcs[f as usize])),
            resume: resume.map_or(0, |f| u64::from(compiled.funcs[f as usize])),
            resume_sp: resume_sp.map_or(0, |f| u64::from(compiled.funcs[f as usize])),
            imports,
            routes,
            attach_base: mem_bytes,
            attach_used: 0,
            attached: [0; ATTACH_PAGES as usize],
            state: Default::default(),
            lock: Default::default(),
            nested: 0,
            ipc: 0,
            serving: 0,
            in_request: 0,
            deferred_calls: 0,
            direct_calls: 0,
            direct_cycles: 0,
            served_cycles: 0,
            handler_cycles: 0,
            fused,
            request: [0; 5],
            finished: 0,
            panic_len: 0,
            panic: [0; sb::PANIC_MAX],
            _pad: [0; sb::CTX_PAD],
        };
        let bytes = rec.as_mut_ptr() as *mut u8;
        // SAFETY: `rec` is at least `size` bytes and 8-byte aligned; the
        // record, globals and table entries are plain data laid out above.
        unsafe {
            (bytes as *mut Instance).write(instance);
            for (i, g) in module.globals.iter().enumerate() {
                (bytes.add(globals_at + 8 * i) as *mut u64).write(g.init);
            }
            for (i, entry) in compiled.table(&module, sb::code(k64)).iter().enumerate() {
                (bytes.add(table_at + 16 * i) as *mut cellir::x64::Entry).write(*entry);
            }
        }
        // SAFETY: as above.
        let rec_bytes = unsafe { core::slice::from_raw_parts(bytes, size) };
        let mut frames = [0; RECORD_PAGES as usize];
        // The context's page has the cell's key; the host's part key 0.
        let rec_key = |i: usize| if i == 0 { mem_key } else { 0 };
        map_bytes(&rec_bytes[..globals_at], info, space, mem, s, &rec_key, &mut |f, v| {
            frames[((v - info) / PAGE) as usize] = f;
        })?;
        for (n, f) in frames.into_iter().enumerate() {
            let view = s.take();
            sys::derive(f, me, view, R | W, 0).map_err(e)?;
            let at = record_view(k64) + n as u64 * PAGE;
            sys::map(slots::SELF_SPACE, view, at, perm::READ | perm::WRITE).map_err(e)?;
        }
        let globals = info + globals_at as u64;
        map_bytes(&rec_bytes[globals_at..], globals, space, mem, s, &|_| mem_key, &mut shadow)?;
        drop(rec);

        // The shadows: the supervisor's view of each page and a copy of it.
        if nshadowed > MAX_SHADOWED {
            return Err("IR cell has too many pages to checkpoint");
        }
        let ckpt = ckpts.get_mut(member.id as usize - 1).ok_or("bad cell id")?;
        ckpt.clear();
        for (n, &(f, v)) in shadowed[..nshadowed].iter().enumerate() {
            let (view, copy) = (s.take(), s.take());
            let at = ir_window(member.id) + n as u64 * 3 * PAGE;
            sys::derive(f, me, view, R | W, 0).map_err(e)?;
            sys::map(slots::SELF_SPACE, view, at, perm::READ | perm::WRITE).map_err(e)?;
            sys::retype(mem, kind::FRAME, 1, me, copy).map_err(e)?;
            sys::map(slots::SELF_SPACE, copy, at + PAGE, perm::READ | perm::WRITE).map_err(e)?;
            ckpt.add(f, v, at, at + PAGE)?;
        }
        // Initial content, for starting it afresh when it moves here again.
        ckpt.keep_pristine(&mut |n| {
            let f = s.take();
            let at = ir_window(member.id) + n as u64 * 3 * PAGE + 2 * PAGE;
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            sys::map(slots::SELF_SPACE, f, at, perm::READ | perm::WRITE).map_err(e)?;
            Ok(at)
        })?;
        ckpt.prime();
        if man.checkpoint {
            sys::derive(fault_ep, table, sb::SLOT_BASE + k64 * sb::WINDOW + abi::CHECKPOINT, W, member.id)
                .map_err(e)?;
        }

        // Capabilities, in the cell's window of the host's table.
        sup::grant(man, sb::SLOT_BASE + k64 * sb::WINDOW, member.id, table, mem, space, fault_ep, services, s)?;

        // The host thread that runs it.
        let thread = s.take();
        sys::retype(mem, kind::THREAD, 1, me, thread).map_err(e)?;
        let ipc = s.take();
        sys::retype(mem, kind::FRAME, 1, me, ipc).map_err(e)?;
        sys::map(space, ipc, sb::ipc_buffer(k64), perm::READ | perm::WRITE).map_err(e)?;
        for i in 0..sb::STACK_PAGES {
            let f = s.take();
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            let v = sb::stack_top(k64) - (sb::STACK_PAGES - i) * PAGE;
            sys::map(space, f, v, perm::READ | perm::WRITE | stack_key).map_err(e)?;
        }
        let fault = s.take();
        sys::derive(fault_ep, me, fault, W, sb::fault_badge(host_id, k64)).map_err(e)?;
        sys::thread_configure(thread, space, table, fault, sup::CELL_PRIORITY).map_err(|_| "thread configure")?;
        sys::set_ipc_buffer(thread, ipc).map_err(e)?;
        // The substrate keeps the cells' system calls inside their
        // windows. Every host thread gets every window: a thread runs
        // other cells' code in direct calls.
        sys::thread_window(thread, sb::SLOT_BASE, sb::WINDOW, sb::MAX_INSTANCES).map_err(e)?;
        threads[k] = thread;
        let (mut accesses, mut covered) = (0, 0);
        if lowering.options.optimise {
            for f in &module.funcs {
                let insts = f.blocks.iter().flat_map(|b| &b.insts);
                accesses +=
                    insts.filter(|i| matches!(i, cellir::Inst::Load { .. } | cellir::Inst::Store { .. })).count();
                covered += cellir::bounds::redundant(f).iter().flatten().filter(|x| **x).count();
            }
        }
        rt::println!(
            "supervisor: {} has {} KiB of code in the sandbox; {covered} of {accesses} bounds checks left out \
             (covered by earlier ones)",
            member.name,
            compiled.code.len().div_ceil(1024)
        );
    }
    rt::println!(
        "supervisor: scanned {} KiB of compiled cell code: no wrpkru, xrstor, syscall or wrfsbase at any byte offset",
        scanned.div_ceil(1024)
    );
    for (k, &t) in threads.iter().enumerate().take(members.len()) {
        if !active.get(k).copied().unwrap_or(false) {
            // Dormant (placed elsewhere): nothing may call into it directly.
            record(k).state.store(sb::state::MOVING, core::sync::atomic::Ordering::Release);
            continue;
        }
        let arg = sb::entry_arg(k as u64, sb::START);
        sys::thread_start(t, elf.entry, sb::stack_top(k as u64) - 8, arg).map_err(|_| "thread start")?;
    }
    Ok(Started { entry: elf.entry, table, threads, exits, ir_hash, code_hash })
}
