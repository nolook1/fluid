// SPDX-License-Identifier: MPL-2.0
//! Prints what an IR module holds: imports, exports, custom sections,
//! memory, and the size of its compiled code.
//!
//! `cargo run --package cellir --example irinfo -- module.fir`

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
    let t = std::time::Instant::now();
    let c = cellir::x64::compile(&m);
    println!("  compiled: {} bytes of x86-64 in {:?}", c.code.len(), t.elapsed());
}
