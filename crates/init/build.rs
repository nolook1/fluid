// SPDX-License-Identifier: MPL-2.0
//! Links init with the shared user layout and embeds the cells.
//!
//! `FLUID_CELLS_DIR` (set by `cargo xtask build`) is the directory holding
//! the cell executables. Without it (clippy, `cargo check`) empty
//! placeholders are embedded and the supervisor has nothing to start.
use std::{env, fs, path::PathBuf};

const CELLS: [&str; 7] = ["console", "virtio-blk", "virtio-net", "framebuffer", "kv", "fs", "shell"];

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
}
