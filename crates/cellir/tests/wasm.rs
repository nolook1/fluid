// SPDX-License-Identifier: MPL-2.0
//! The Wasm translator on real rustc output: the fixture program is built
//! for wasm32, translated to IR, and run by the interpreter and by the
//! compiler; both must agree with the same program compiled natively.

use std::path::PathBuf;
use std::process::Command;

use cellir::interp::{Host, Instance};
use cellir::*;

mod common;

#[allow(dead_code)]
#[path = "fixture/src/prog.rs"]
mod prog;

fn fixture() -> Vec<u8> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture");
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixture");
    let status = Command::new(env!("CARGO"))
        .current_dir(&dir)
        .args(["build", "--quiet", "--release", "--target", "wasm32-unknown-unknown", "--target-dir"])
        .arg(&target)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .expect("cargo");
    assert!(status.success(), "building the wasm fixture failed (is the wasm32-unknown-unknown target installed?)");
    std::fs::read(target.join("wasm32-unknown-unknown/release/cellir_fixture.wasm")).expect("fixture output")
}

struct Out(Vec<u8>);

impl Host for Out {
    fn call(&mut self, _: u32, name: &[u8], args: &[u64], _: &mut [u8]) -> Result<Option<u64>, Trap> {
        assert_eq!(name, b"test.put");
        self.0.push(args[0] as u8);
        Ok(None)
    }
}

#[test]
fn rust_program_agrees() {
    let wasm = fixture();
    let m = wasm::translate(&wasm, 32).expect("translates");
    validate(&m).expect("valid");
    let run = m.export(b"run").expect("run");
    let boom = m.export(b"boom").expect("boom");
    eprintln!("fixture: {} bytes of wasm, {} functions, {} bytes of IR", wasm.len(), m.funcs.len(), encode(&m).len());
    for n in [0u32, 1, 7, 19, 1000, u32::MAX] {
        let mut want_out = Vec::new();
        let want = prog::run(n, &mut |b| want_out.push(b));
        let mut inst = Instance::new(&m).unwrap();
        let mut host = Out(Vec::new());
        let mut fuel = 50_000_000;
        let got = inst.invoke(run, &[n as u64], &mut host, &mut fuel);
        assert_eq!(got, Ok(Some(want)), "interpreter, n = {n}");
        assert_eq!(String::from_utf8_lossy(&host.0), String::from_utf8_lossy(&want_out));
    }
    for n in [0u32, 7, 1000] {
        let mut want_out = Vec::new();
        let want = prog::run(n, &mut |b| want_out.push(b));
        let m2 = m.clone();
        let (got, out) = common::on_big_stack(move || {
            let mut host = Out(Vec::new());
            let o = common::run(&m2, run, &[n as u64], &mut host);
            (o.result, host.0)
        });
        assert_eq!(got, Ok(Some(want)), "compiled, n = {n}");
        assert_eq!(out, want_out);
    }
    let m2 = m.clone();
    let trapped = common::on_big_stack(move || common::run(&m2, boom, &[9], &mut Out(vec![])).result);
    assert_eq!(trapped, Err(Trap::Unreachable), "compiled: a panic is a trap");
    let mut inst = Instance::new(&m).unwrap();
    let mut fuel = 1_000_000;
    assert_eq!(inst.invoke(boom, &[2], &mut Out(vec![]), &mut fuel), Ok(Some(3)));
    assert_eq!(inst.invoke(boom, &[4], &mut Out(vec![]), &mut fuel), Err(Trap::Unreachable), "a panic is a trap");
}
