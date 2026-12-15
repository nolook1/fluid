// SPDX-License-Identifier: MPL-2.0
//! App cells built with `std` and egui (0.2.0).
//!
//! * [`alloc`] and `std_abi`: what fluid's std platform layer
//!   (`std-fluid/`) needs from the cell: memory from its arena, console
//!   output, a clock, exit.
//! * [`app_main!`]: the entry point. It moves the stack into the arena
//!   (a native cell's own stack is 64 KiB; egui wants more) and runs
//!   `main`.
//! * [`platform`]: egui in a window: input from the compositor's events,
//!   frames drawn by [`render`] only when something changed, and the
//!   system's fonts.
//! * [`docs`] and [`prefs`]: the documents and settings services.
//!
//! egui and its dependencies are third-party code, the project's first.
//! They run only in app cells, which have no authority beyond their
//! window and the app-facing services their manifest names.

pub mod alloc;
pub mod docs;
pub mod platform;
pub mod prefs;
pub mod render;
mod std_abi;

pub use egui;

/// Entry point of an app cell: `app_main!(main)` where `fn main() -> !`.
/// The cell's manifest must say `fpu=yes` and give it an `arena=` (the
/// stack and the allocator's memory).
#[macro_export]
macro_rules! app_main {
    ($main:path) => {
        #[unsafe(no_mangle)]
        #[unsafe(link_section = ".text.entry")]
        extern "sysv64" fn _start() -> ! {
            $crate::start(&MANIFEST, $main)
        }
    };
}

#[doc(hidden)]
pub fn start(manifest: &'static [u8], main: fn() -> !) -> ! {
    rt::cell::set_manifest(manifest);
    let top = alloc::init();
    if top == 0 {
        rt::println!("{}: no arena for its stack (arena= in its manifest)", rt::cell::name());
        rt::cell::exit();
    }
    // SAFETY: `top` is the top of STACK_PAGES mapped, writable pages that
    // nothing else uses; it is page-aligned, so the call below leaves the
    // stack aligned as the ABI wants. Nothing returns to the old stack.
    unsafe {
        core::arch::asm!(
            "mov rsp, {top}",
            "call {entry}",
            "ud2",
            top = in(reg) top,
            entry = sym entry,
            in("rdi") main,
            options(noreturn)
        )
    }
}

// Called only from the `asm!` above, with a Rust function pointer in rdi:
// no C code ever sees the type.
#[allow(improper_ctypes_definitions)]
extern "sysv64" fn entry(main: fn() -> !) -> ! {
    main()
}
