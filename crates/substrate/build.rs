// SPDX-License-Identifier: MPL-2.0
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // Only the substrate binary uses the kernel linker script.
    println!("cargo:rustc-link-arg-bin=substrate=-T{dir}/linker.ld");
    // Any section the script does not place is an error, so nothing can
    // silently land outside the three permission-checked segments.
    println!("cargo:rustc-link-arg-bin=substrate=--orphan-handling=error");
    println!("cargo:rerun-if-changed=linker.ld");
    // The init program is built first by `cargo xtask` and embedded.
    // Without it (plain `cargo build`/`clippy`), embed an empty file and
    // the substrate reports that no init was built in.
    println!("cargo:rerun-if-env-changed=FLUID_INIT_ELF");
    let path = match std::env::var("FLUID_INIT_ELF") {
        Ok(p) => {
            println!("cargo:rerun-if-changed={p}");
            p
        }
        Err(_) => {
            let p = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("no-init");
            std::fs::write(&p, b"").unwrap();
            p.display().to_string()
        }
    };
    println!("cargo:rustc-env=FLUID_INIT_PATH={path}");
}
