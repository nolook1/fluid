// SPDX-License-Identifier: MPL-2.0
#![no_std]

mod prog;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

#[link(wasm_import_module = "test")]
unsafe extern "C" {
    fn put(b: u32);
}

#[unsafe(no_mangle)]
pub extern "C" fn run(n: u32) -> u64 {
    // SAFETY: the import takes a byte and has no other requirements.
    prog::run(n, &mut |b| unsafe { put(b as u32) })
}

#[unsafe(no_mangle)]
pub extern "C" fn boom(i: u32) -> u32 {
    prog::boom(i)
}
