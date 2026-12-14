// SPDX-License-Identifier: MPL-2.0
//! Prints what an IR module holds: imports, exports, custom sections,
//! memory, and the size of its compiled code.
//!
//! `cargo run --package cellir --example irinfo -- module.fir`

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Counts the heap the compiler needs at its peak.
struct Peak;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
// SAFETY: forwards to the system allocator.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let n = NOW.fetch_add(l.size(), Relaxed) + l.size();
        PEAK.fetch_max(n, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        NOW.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Peak = Peak;

fn main() {
    let path = std::env::args().nth(1).expect("usage: irinfo <module>");
    let bytes = std::fs::read(&path).expect("read module");
    let m = cellir::decode(&bytes).expect("decode");
    cellir::validate(&m).expect("validate");
    let insts: usize = m.funcs.iter().flat_map(|f| &f.blocks).map(|b| b.insts.len() + 1).sum();
    println!("{path}: {} bytes, {} functions, {insts} instructions", bytes.len(), m.funcs.len());
    for i in &m.imports {
        println!("  import {} {:?}", String::from_utf8_lossy(&i.name), m.sigs[i.sig as usize]);
    }
    for e in &m.exports {
        println!("  export {} {:?}", String::from_utf8_lossy(&e.name), m.sig_of(e.func).unwrap());
    }
    for c in &m.custom {
        println!("  custom {}: {:?}", String::from_utf8_lossy(&c.name), String::from_utf8_lossy(&c.bytes));
    }
    let data: usize = m.data.iter().map(|d| d.bytes.len()).sum();
    println!("  memory {}..{} pages, {data} bytes of data, table {}", m.mem_min, m.mem_max, m.table.len());
    let before = NOW.load(Relaxed);
    PEAK.store(before, Relaxed);
    let t = std::time::Instant::now();
    let (o, st) = cellir::opt::optimise(m.clone(), &cellir::opt::Profile::DEFAULT);
    let peak = PEAK.load(Relaxed) - before;
    println!("  IR optimiser: {st:?} in {:?}, peak heap {} KiB", t.elapsed(), peak / 1024);
    cellir::validate(&o).expect("optimised module validates");
    let before = NOW.load(Relaxed);
    PEAK.store(before, Relaxed);
    let t = std::time::Instant::now();
    let c = cellir::x64::compile_with(&o, &[], &cellir::x64::Options::DEFAULT);
    let peak = PEAK.load(Relaxed) - before;
    println!(
        "  optimised IR, optimised lowering: {} bytes in {:?}, peak heap {} KiB",
        c.code.len(),
        t.elapsed(),
        peak / 1024
    );
    for (what, opts) in
        [("unoptimised", cellir::x64::Options::UNOPTIMISED), ("optimised", cellir::x64::Options::DEFAULT)]
    {
        let before = NOW.load(Relaxed);
        PEAK.store(before, Relaxed);
        let t = std::time::Instant::now();
        let c = cellir::x64::compile_with(&m, &[], &opts);
        let peak = PEAK.load(Relaxed) - before;
        println!("  {what}: {} bytes of x86-64 in {:?}, peak heap {} KiB", c.code.len(), t.elapsed(), peak / 1024);
    }
}
