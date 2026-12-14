// SPDX-License-Identifier: MPL-2.0
//! Translate a Wasm file and validate the result: `cargo run -p cellir --example wasm2ir -- file.wasm`.
fn main() {
    let b = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    let m = cellir::wasm::translate(&b, 32);
    match m {
        Err(e) => println!("translate error {:?}", e),
        Ok(m) => {
            println!(
                "funcs {} imports {:?} validate {:?}",
                m.funcs.len(),
                m.imports.iter().map(|i| String::from_utf8_lossy(&i.name).to_string()).collect::<Vec<_>>(),
                cellir::validate(&m)
            );
        }
    }
}
