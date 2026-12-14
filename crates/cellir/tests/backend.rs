// SPDX-License-Identifier: MPL-2.0
//! The rustc backend end to end: the fixture program is built for the
//! fluid-cell target by codegen/ (with core built by it too), and the
//! linked IR module is run by the interpreter and as compiled code. Both
//! must agree with the same source compiled natively, output included.
//!
//! Needs the toolchain pinned in codegen/rust-toolchain.toml; rustup
//! installs it on first use.

use std::path::PathBuf;
use std::process::Command;

use cellir::interp::{Host, Instance};
use cellir::*;

mod common;

#[allow(dead_code)]
#[path = "fixture/src/prog.rs"]
mod prog;

fn cargo(dir: &PathBuf) -> Command {
    // The rustup proxy, so that the directory's toolchain file applies.
    let mut c = Command::new("cargo");
    c.current_dir(dir)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC");
    c
}

fn fixture() -> Module {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let codegen = root.join("codegen");
    let status = cargo(&codegen).args(["build", "--quiet"]).status().expect("cargo");
    assert!(status.success(), "building the backend failed");
    let backend = codegen.join("target/debug/librustc_codegen_cellir.so");
    let target = root.join("target/fixture");
    // A fresh build: cargo does not notice when the backend changes.
    let _ = std::fs::remove_dir_all(&target);
    let status = cargo(&root.join("crates/cellir/tests/fixture"))
        .args(["build", "--quiet", "--release", "-Zbuild-std=core", "-Zjson-target-spec", "--target"])
        .arg(codegen.join("targets/fluid-cell.json"))
        .arg("--target-dir")
        .arg(&target)
        .env("RUSTFLAGS", format!("-Zcodegen-backend={}", backend.display()))
        .status()
        .expect("cargo");
    assert!(status.success(), "building the fixture with the backend failed");
    let bytes = std::fs::read(target.join("fluid-cell/release/cellir-fixture")).expect("linked module");
    decode(&bytes).expect("decodes")
}

struct Out(Vec<u8>);

impl Host for Out {
    fn call(&mut self, _: u32, name: &[u8], args: &[u64], _: &mut [u8]) -> Result<Option<u64>, Trap> {
        assert_eq!(name, b"put");
        self.0.push(args[0] as u8);
        Ok(None)
    }
}

#[test]
fn rust_program_agrees() {
    let plain = fixture();
    validate(&plain).expect("valid");
    // The IR optimiser's output must agree too.
    let (opt, st) = opt::optimise(plain.clone(), &opt::Profile::DEFAULT);
    validate(&opt).expect("optimised module valid");
    eprintln!("fixture optimised: {st:?}");
    assert!(st.inlined > 0 && st.insts_after < st.insts_before);
    for m in [plain, opt] {
        agrees(m);
    }
}

fn agrees(m: Module) {
    let run = m.export(b"run").expect("run");
    let boom = m.export(b"boom").expect("boom");
    eprintln!("fixture: {} functions, {} bytes of IR", m.funcs.len(), encode(&m).len());
    // Register allocation of real code passes its validation everywhere.
    for (i, f) in m.funcs.iter().enumerate() {
        let n = m.sigs[f.sig as usize].params.len();
        let al = regalloc::allocate(f, n);
        assert_eq!(regalloc::check(f, n, &al), Ok(()), "allocation of function {i} rejected");
    }
    for n in [0u32, 1, 7, 19, 1000, u32::MAX] {
        let mut want_out = Vec::new();
        let want = prog::run(n, &mut |b| want_out.push(b));
        let mut inst = Instance::new(&m).unwrap();
        let mut host = Out(Vec::new());
        let mut fuel = 100_000_000;
        let got = inst.invoke(run, &[n as u64], &mut host, &mut fuel);
        assert_eq!(got, Ok(Some(want)), "interpreter, n = {n}");
        assert_eq!(String::from_utf8_lossy(&host.0), String::from_utf8_lossy(&want_out));
        let m2 = m.clone();
        let (got, out) = common::on_big_stack(move || {
            let mut host = Out(Vec::new());
            let o = common::run(&m2, run, &[n as u64], &mut host);
            (o.result, host.0)
        });
        assert_eq!(got, Ok(Some(want)), "compiled, n = {n}");
        assert_eq!(out, want_out);
    }
    let mut inst = Instance::new(&m).unwrap();
    let mut fuel = 1_000_000;
    assert_eq!(inst.invoke(boom, &[2], &mut Out(vec![]), &mut fuel), Ok(Some(3)));
    assert_eq!(inst.invoke(boom, &[4], &mut Out(vec![]), &mut fuel), Err(Trap::Unreachable), "a panic is a trap");
    let m2 = m.clone();
    let trapped = common::on_big_stack(move || common::run(&m2, boom, &[9], &mut Out(vec![])).result);
    assert_eq!(trapped, Err(Trap::Unreachable), "compiled: a panic is a trap");
}
