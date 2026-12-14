// SPDX-License-Identifier: MPL-2.0
//! Prints the functions reachable from one export of an IR module, after
//! the IR optimiser, with their sizes: where the instructions of a call
//! path go.
//!
//! `cargo run --package cellir --example irdump -- module.fir fluid_op [depth]`

use cellir::*;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: irdump <module> <export> [depth] [full]");
    let name = args.next().expect("export name");
    let depth: usize = args.next().map(|d| d.parse().expect("depth")).unwrap_or(3);
    let full = args.next().is_some();
    let m = decode(&std::fs::read(&path).expect("read")).expect("decode");
    validate(&m).expect("valid");
    let (m, st) = opt::optimise(m, &opt::Profile::DEFAULT);
    println!("{st:?}");
    let root = m.export(name.as_bytes()).expect("no such export");
    let nimp = m.imports.len() as u32;
    let mut seen = std::collections::BTreeSet::new();
    let mut work = vec![(root, 0usize)];
    while let Some((f, d)) = work.pop() {
        if !seen.insert(f) || f < nimp {
            continue;
        }
        let func = &m.funcs[(f - nimp) as usize];
        let size: usize = func.blocks.iter().map(|b| b.insts.len() + 1).sum();
        let calls: Vec<String> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                Inst::Call { func, .. } => Some(format!("f{func}")),
                Inst::CallIndirect { .. } => Some("indirect".into()),
                _ => None,
            })
            .collect();
        println!(
            "{}f{f}: {} blocks, {size} instructions, {} locals; calls {calls:?}",
            "  ".repeat(d),
            func.blocks.len(),
            func.locals.len()
        );
        if full {
            for (i, b) in func.blocks.iter().enumerate() {
                println!("    b{i}: {:?} -> {:?}", b.insts, b.term);
            }
        }
        if d < depth {
            for i in func.blocks.iter().flat_map(|b| &b.insts) {
                if let Inst::Call { func, .. } = i {
                    work.push((*func, d + 1));
                }
            }
        }
    }
    for (i, imp) in m.imports.iter().enumerate() {
        println!("import f{i}: {}", String::from_utf8_lossy(&imp.name));
    }
}
