// SPDX-License-Identifier: MPL-2.0
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bin=init=-T{dir}/user.ld");
    println!("cargo:rustc-link-arg-bin=init=--orphan-handling=error");
    println!("cargo:rerun-if-changed=user.ld");
}
