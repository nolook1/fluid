// SPDX-License-Identifier: MPL-2.0
//! The IR linker: merges the IR objects of a cell and every crate it
//! uses into one IR module.
//!
//! Only what is reachable from the cell's exported functions is kept.
//! Memory layout: the shadow stack occupies `[0, STACK)` and grows down
//! from `STACK` (global 0 is its pointer), data follows, and the heap
//! starts after the data (`__heap_base`). Table slot 0 is the null
//! function pointer. Functions that no object defines become imports,
//! named by their symbol.
//!
//! Statics of the cell's own crate placed in a `.fluid_*` link section
//! (such as `rt::manifest!`'s `.fluid_manifest`) become custom sections
//! named `fluid.*`, which is where the supervisor reads the manifest.
//!
//! If the manifest asks for `heap=N` pages, they are reserved after the
//! data, 4 KiB-aligned, at the symbol `__fluid_heap` (`rt::cell::heap`),
//! and their offset is recorded in the custom section `fluid.heap` (u32,
//! little-endian) so the supervisor can back them with contiguous frames.

use std::collections::{HashMap, HashSet, VecDeque};

use cellir::{Custom, Data, Export, Global, Import, Inst, Module, Sig, Ty};

use crate::object::{Kind, Object};

pub const STACK: u32 = 0x1_0000;
/// Pages of heap the module may grow by beyond its data.
pub const HEAP_PAGES: u32 = 16;

/// Members of an `ar` archive (rlib) that are IR objects.
pub fn archive_objects(b: &[u8]) -> Vec<Object> {
    let mut out = Vec::new();
    if !b.starts_with(b"!<arch>\n") {
        return out;
    }
    let mut at = 8;
    while at + 60 <= b.len() {
        let size: usize =
            std::str::from_utf8(&b[at + 48..at + 58]).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let start = at + 60;
        let end = (start + size).min(b.len());
        if let Ok(o) = Object::read(&b[start..end]) {
            out.push(o);
        }
        at = end + (size & 1);
    }
    out
}

fn canon(sigs: &mut Vec<Sig>, s: &Sig) -> u32 {
    match sigs.iter().position(|x| x == s) {
        Some(i) => i as u32,
        None => {
            sigs.push(s.clone());
            (sigs.len() - 1) as u32
        }
    }
}

/// Links `roots` (the cell's own objects) with `libs` (everything else).
pub fn link(roots: &[Object], libs: &[Object]) -> Result<Module, String> {
    let objs: Vec<&Object> = roots.iter().chain(libs).collect();
    let mut funcs: HashMap<&str, (usize, usize)> = HashMap::new();
    let mut datas: HashMap<&str, (usize, usize)> = HashMap::new();
    for (oi, o) in objs.iter().enumerate() {
        for (fi, f) in o.funcs.iter().enumerate() {
            funcs.entry(f.name.as_str()).or_insert((oi, fi));
        }
        for (di, d) in o.data.iter().enumerate() {
            datas.entry(d.name.as_str()).or_insert((oi, di));
        }
    }
    // Reachability from the exports of the cell's own objects.
    let mut live_f: Vec<(usize, usize)> = Vec::new();
    let mut seen_f: HashSet<(usize, usize)> = HashSet::new();
    let mut live_d: Vec<(usize, usize)> = Vec::new();
    let mut seen_d: HashSet<(usize, usize)> = HashSet::new();
    let mut imports: Vec<(String, Sig)> = Vec::new();
    let mut import_ix: HashMap<String, u32> = HashMap::new();
    let mut work: VecDeque<(bool, usize, usize)> = VecDeque::new();
    for (oi, o) in objs.iter().enumerate().take(roots.len()) {
        for (fi, f) in o.funcs.iter().enumerate() {
            if f.exported && seen_f.insert((oi, fi)) {
                work.push_back((true, oi, fi));
            }
        }
    }
    let mut want_fn =
        |name: &str, sig: Option<&Sig>, work: &mut VecDeque<(bool, usize, usize)>| -> Result<(), String> {
            match funcs.get(name) {
                Some(&k) => {
                    if seen_f.insert(k) {
                        work.push_back((true, k.0, k.1));
                    }
                }
                None => {
                    if !import_ix.contains_key(name) {
                        let sig = sig.ok_or_else(|| format!("undefined function `{name}` used as a pointer"))?;
                        import_ix.insert(name.to_string(), imports.len() as u32);
                        imports.push((name.to_string(), sig.clone()));
                    }
                }
            }
            Ok(())
        };
    let want_data = |name: &str,
                     seen_d: &mut HashSet<(usize, usize)>,
                     work: &mut VecDeque<(bool, usize, usize)>|
     -> Result<(), String> {
        if name == "__heap_base" || name == "__fluid_heap" {
            return Ok(());
        }
        let k = *datas.get(name).ok_or_else(|| format!("undefined data symbol `{name}`"))?;
        if seen_d.insert(k) {
            work.push_back((false, k.0, k.1));
        }
        Ok(())
    };
    while let Some((is_fn, oi, i)) = work.pop_front() {
        let o = objs[oi];
        if is_fn {
            live_f.push((oi, i));
            for b in &o.funcs[i].func.blocks {
                for inst in &b.insts {
                    if let Inst::Call { func, .. } = inst {
                        let s = o.fn_sym_sigs[*func as usize];
                        want_fn(&o.fn_syms[*func as usize], Some(&o.sigs[s as usize]), &mut work)?;
                    }
                }
            }
            for r in o.code_relocs.iter().filter(|r| r.func as usize == i) {
                match r.kind {
                    Kind::Func => want_fn(&r.target, None, &mut work)?,
                    Kind::Addr => want_data(&r.target, &mut seen_d, &mut work)?,
                }
            }
        } else {
            live_d.push((oi, i));
            for r in &o.data[i].relocs {
                match r.kind {
                    Kind::Func => want_fn(&r.target, None, &mut work)?,
                    Kind::Addr => want_data(&r.target, &mut seen_d, &mut work)?,
                }
            }
        }
    }
    drop(want_fn);
    for &(oi, fi) in &live_f {
        let f = &objs[oi].funcs[fi];
        if !f.unsupported.is_empty() {
            eprintln!(
                "warning: cellir: {} is reachable but was not compiled ({}); calling it traps",
                f.name, f.unsupported
            );
        }
    }

    // Data layout.
    let mut addr: HashMap<&str, u32> = HashMap::new();
    let mut at = STACK as u64;
    for &(oi, di) in &live_d {
        let d = &objs[oi].data[di];
        at = at.next_multiple_of(d.align.max(1) as u64);
        addr.insert(d.name.as_str(), at as u32);
        at += d.bytes.len() as u64;
    }
    let heap_pages = manifest_heap(roots)?;
    let fluid_heap = at.next_multiple_of(4096);
    if heap_pages > 0 {
        at = fluid_heap + heap_pages * 4096;
    }
    let heap_base = at.next_multiple_of(16);
    if heap_base > u32::MAX as u64 / 2 {
        return Err("data too large".into());
    }
    // Function numbering: imports, then live functions; table slots.
    let nimports = imports.len() as u32;
    let mut index: HashMap<&str, u32> = HashMap::new();
    for (k, &(oi, fi)) in live_f.iter().enumerate() {
        index.insert(objs[oi].funcs[fi].name.as_str(), nimports + k as u32);
    }
    let fn_index =
        |name: &str| -> u32 { index.get(name).copied().or_else(|| import_ix.get(name).copied()).expect("resolved") };
    let mut table: Vec<Option<u32>> = vec![None];
    let mut slot: HashMap<u32, u32> = HashMap::new();
    let mut table_slot = |f: u32| -> u32 {
        *slot.entry(f).or_insert_with(|| {
            table.push(Some(f));
            (table.len() - 1) as u32
        })
    };
    let value = |kind: Kind, target: &str, addend: i64, table_slot: &mut dyn FnMut(u32) -> u32| -> u64 {
        match kind {
            Kind::Func => table_slot(fn_index(target)) as u64,
            Kind::Addr => {
                let base = match target {
                    "__heap_base" => heap_base as u32,
                    "__fluid_heap" => fluid_heap as u32,
                    _ => addr[target],
                };
                (base as i64 + addend) as u32 as u64
            }
        }
    };

    let mut m = Module::default();
    for (name, sig) in &imports {
        let s = canon(&mut m.sigs, sig);
        m.imports.push(Import { name: name.as_bytes().to_vec(), sig: s });
    }
    for &(oi, fi) in &live_f {
        let o = objs[oi];
        let mut f = o.funcs[fi].func.clone();
        f.sig = canon(&mut m.sigs, &o.sigs[f.sig as usize]);
        for b in &mut f.blocks {
            for inst in &mut b.insts {
                match inst {
                    Inst::Call { func, .. } => *func = fn_index(&o.fn_syms[*func as usize]),
                    Inst::CallIndirect { sig, .. } => *sig = canon(&mut m.sigs, &o.sigs[*sig as usize]),
                    _ => {}
                }
            }
        }
        for r in o.code_relocs.iter().filter(|r| r.func as usize == fi) {
            let v = value(r.kind, &r.target, r.addend, &mut table_slot);
            match &mut f.blocks[r.block as usize].insts[r.inst as usize] {
                Inst::Const { value, .. } => *value = v,
                _ => return Err("relocation on a non-constant".into()),
            }
        }
        if o.funcs[fi].exported {
            m.exports
                .push(Export { name: o.funcs[fi].name.as_bytes().to_vec(), func: index[o.funcs[fi].name.as_str()] });
        }
        m.funcs.push(f);
    }
    for &(oi, di) in &live_d {
        let d = &objs[oi].data[di];
        let mut bytes = d.bytes.clone();
        for r in &d.relocs {
            let v = value(r.kind, &r.target, r.addend, &mut table_slot) as u32;
            let o = r.offset as usize;
            bytes.get_mut(o..o + 4).ok_or("relocation outside its data")?.copy_from_slice(&v.to_le_bytes());
        }
        if !bytes.iter().all(|b| *b == 0) {
            m.data.push(Data { offset: addr[d.name.as_str()], bytes });
        }
    }
    for o in roots {
        for d in o.data.iter().filter(|d| d.section.starts_with(".fluid_")) {
            let name = format!("fluid.{}", &d.section[".fluid_".len()..]).into_bytes();
            if m.custom.iter().any(|c| c.name == name) {
                return Err(format!("two statics in section {}", d.section));
            }
            m.custom.push(Custom { name, bytes: d.bytes.clone() });
        }
    }
    if heap_pages > 0 {
        m.custom.push(Custom { name: b"fluid.heap".to_vec(), bytes: (fluid_heap as u32).to_le_bytes().to_vec() });
    }
    m.table = table;
    m.globals = vec![Global { ty: Ty::I32, mutable: true, init: STACK as u64 }];
    m.mem_min = (heap_base.div_ceil(cellir::PAGE) as u32).max(1);
    m.mem_max = m.mem_min + HEAP_PAGES;
    cellir::validate(&m).map_err(|e| {
        let cellir::validate::Error::At { func, .. } = e;
        let name = live_f
            .get((func as usize).wrapping_sub(m.imports.len()))
            .map_or("", |&(oi, fi)| objs[oi].funcs[fi].name.as_str());
        format!("linked module is invalid: {e:?} {name}")
    })?;
    Ok(m)
}

/// Pages the cell's manifest (`.fluid_manifest`) asks for with `heap=`.
fn manifest_heap(roots: &[Object]) -> Result<u64, String> {
    let Some(d) = roots.iter().flat_map(|o| &o.data).find(|d| d.section == ".fluid_manifest") else { return Ok(0) };
    let text = std::str::from_utf8(&d.bytes).map_err(|_| "the manifest is not UTF-8")?;
    match text.lines().find_map(|l| l.strip_prefix("heap=")) {
        Some(n) => n.trim().parse().map_err(|_| format!("bad heap= in the manifest: {n:?}")),
        None => Ok(0),
    }
}
