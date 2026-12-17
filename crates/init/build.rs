// SPDX-License-Identifier: MPL-2.0
//! Links init with the shared user layout and embeds the cells.
//!
//! `FLUID_CELLS_DIR` (set by `cargo xtask build`) is the directory holding
//! the cell executables. Without it (clippy, `cargo check`) empty
//! placeholders are embedded and the supervisor has nothing to start.
use std::{env, fs, path::PathBuf};

const CELLS: [&str; 25] = [
    "console",
    "virtio-blk",
    "virtio-net",
    "compositor",
    "kv",
    "fs",
    "ping",
    "pinger",
    "shell",
    "sandbox",
    "placement",
    "pager",
    "pressure",
    "ramdisk",
    "store",
    "virtio-keyboard",
    "virtio-tablet",
    "audio",
    "documents",
    "intruder",
    "access",
    "reader",
    "prefs",
    "clipboard",
    "notify",
];
/// App cells built with std and egui (`crates/apps`, `FLUID_APPS_DIR`).
const APPS: [&str; 5] = ["notes", "monitor", "files", "terminal", "settings"];
/// Cells also built to IR (`FLUID_IR_DIR`), for the sandbox rung.
const IR_CELLS: [&str; 7] = ["console", "kv", "ping", "pinger", "shell", "ramdisk", "store"];

fn main() {
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bin=init=-T{dir}/../rt/user.ld");
    println!("cargo:rustc-link-arg-bin=init=--orphan-handling=error");
    println!("cargo:rerun-if-changed=../rt/user.ld");
    println!("cargo:rerun-if-env-changed=FLUID_CELLS_DIR");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let cells = env::var("FLUID_CELLS_DIR").ok().map(PathBuf::from);
    for name in CELLS {
        let path = match &cells {
            Some(d) => {
                let p = d.join(name);
                println!("cargo:rerun-if-changed={}", p.display());
                p
            }
            None => {
                let p = out.join(format!("{name}.empty"));
                fs::write(&p, []).unwrap();
                p
            }
        };
        let var = name.to_uppercase().replace('-', "_");
        println!("cargo:rustc-env=FLUID_CELL_{var}={}", path.display());
    }
    println!("cargo:rerun-if-env-changed=FLUID_APPS_DIR");
    let apps = env::var("FLUID_APPS_DIR").ok().map(PathBuf::from);
    for name in APPS {
        let path = match &apps {
            Some(d) => {
                let p = d.join(name);
                println!("cargo:rerun-if-changed={}", p.display());
                p
            }
            None => {
                let p = out.join(format!("{name}.empty"));
                fs::write(&p, []).unwrap();
                p
            }
        };
        let var = name.to_uppercase().replace('-', "_");
        println!("cargo:rustc-env=FLUID_CELL_{var}={}", path.display());
    }
    // The system's fonts, laid out as `rt::fonts` says: each file from a
    // page of its own. The supervisor maps these pages into `fonts=yes`
    // cells.
    let fonts = PathBuf::from(&dir).join("../../assets/fonts");
    let mut blob = Vec::new();
    for f in ["DejaVuSans.ttf", "DejaVuSans-Bold.ttf", "DejaVuSansMono.ttf"] {
        let p = fonts.join(f);
        println!("cargo:rerun-if-changed={}", p.display());
        blob.extend(fs::read(&p).unwrap());
        blob.resize(blob.len().div_ceil(4096) * 4096, 0);
    }
    fs::write(out.join("system-fonts.bin"), blob).unwrap();
    // The IR builds, and which cells the supervisor places in the sandbox
    // (comma-separated names; empty: none).
    println!("cargo:rerun-if-env-changed=FLUID_IR_DIR");
    println!("cargo:rerun-if-env-changed=FLUID_SANDBOX");
    let ir = env::var("FLUID_IR_DIR").ok().map(PathBuf::from);
    for name in IR_CELLS {
        let path = match &ir {
            Some(d) => {
                let p = d.join(name);
                println!("cargo:rerun-if-changed={}", p.display());
                p
            }
            None => {
                let p = out.join(format!("{name}.ir.empty"));
                fs::write(&p, []).unwrap();
                p
            }
        };
        println!("cargo:rustc-env=FLUID_IR_{}={}", name.to_uppercase(), path.display());
    }
    println!("cargo:rustc-env=FLUID_SANDBOX={}", env::var("FLUID_SANDBOX").unwrap_or_default());
    // Placement: `policy` (the placement cell moves cells at run time, the
    // default) or `fixed`; and which cells are third-party code.
    println!("cargo:rerun-if-env-changed=FLUID_PLACEMENT");
    println!("cargo:rerun-if-env-changed=FLUID_THIRD_PARTY");
    let placement = env::var("FLUID_PLACEMENT").unwrap_or_else(|_| "policy".into());
    assert!(placement == "policy" || placement == "fixed", "FLUID_PLACEMENT must be policy or fixed");
    println!("cargo:rustc-env=FLUID_PLACEMENT={placement}");
    println!("cargo:rustc-env=FLUID_THIRD_PARTY={}", env::var("FLUID_THIRD_PARTY").unwrap_or_default());
    // Fused groups (Phase 8): `client>server` pairs, comma-separated.
    println!("cargo:rerun-if-env-changed=FLUID_FUSE");
    println!("cargo:rustc-env=FLUID_FUSE={}", env::var("FLUID_FUSE").unwrap_or_default());
}
