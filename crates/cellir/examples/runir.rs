// SPDX-License-Identifier: MPL-2.0
//! Run an exported function of an IR module in the reference
//! interpreter: `cargo run -p cellir --example runir -- module.fir name args...`.
//! Imports print their arguments and return 0.

use cellir::Trap;
use cellir::interp::{Host, Instance};

struct Print;

impl Host for Print {
    fn call(&mut self, _: u32, name: &[u8], args: &[u64], _: &mut [u8]) -> Result<Option<u64>, Trap> {
        if name == b"put" {
            print!("{}", args[0] as u8 as char);
        } else {
            println!("import {}{args:?}", String::from_utf8_lossy(name));
        }
        Ok(Some(0))
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&a[1]).expect("module");
    let m = cellir::decode(&bytes).expect("decode");
    let f = m.export(a[2].as_bytes()).expect("export");
    let args: Vec<u64> = a[3..].iter().map(|s| s.parse().expect("number")).collect();
    let mut inst = Instance::new(&m).expect("valid");
    let mut fuel = 100_000_000;
    println!("{} functions; {:?}", m.funcs.len(), inst.invoke(f, &args, &mut Print, &mut fuel));
}
