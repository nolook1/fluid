// SPDX-License-Identifier: MPL-2.0
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // Only the substrate binary uses the kernel linker script.
    println!("cargo:rustc-link-arg-bin=substrate=-T{dir}/linker.ld");
    // Any section the script does not place is an error, so nothing can
    // silently land outside the three permission-checked segments.
    println!("cargo:rustc-link-arg-bin=substrate=--orphan-handling=error");
    println!("cargo:rerun-if-changed=linker.ld");
}
