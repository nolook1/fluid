// SPDX-License-Identifier: MPL-2.0
//! init: the first user process.
//!
//! The substrate starts init with every resource there is. Started by a
//! test build (`r9` = 1), init runs the user-mode test suite and exits.
//! Otherwise it is the supervisor: it loads the cells built into it, each
//! in its own address space, and handles their faults.

#![no_std]
#![no_main]

extern crate alloc;

mod checkpoint;
mod codecache;
mod diskcache;
mod heap;
mod lowering;
mod sandbox;
mod supervisor;
mod tests;
mod tpm;

use rt::{println, sys};

/// What the substrate told init at entry.
pub struct Boot {
    pub image_first: u64,
    pub text_pages: u64,
    pub code_base: u64,
    pub ro_pages: u64,
}

/// Hands out free capability slots in init's own table.
pub struct Slots(pub u64);

impl Slots {
    pub fn take(&mut self) -> u64 {
        self.0 += 1;
        self.0 - 1
    }
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
extern "sysv64" fn _start(
    image_first: u64,
    text_pages: u64,
    code_base: u64,
    ro_pages: u64,
    free_slot: u64,
    test_mode: u64,
) -> ! {
    let boot = Boot { image_first, text_pages, code_base, ro_pages };
    let mut s = Slots(free_slot);
    println!("init: running in user mode, {text_pages} code pages at {code_base:#x}");
    if test_mode == 1 {
        tests::run(&boot, &mut s);
        println!("ktest: all tests passed");
        sys::debug_exit(0);
    }
    supervisor::run(&mut s, &boot)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("\nPANIC in init: {info}");
    sys::debug_exit(1);
    loop {
        sys::yield_now();
    }
}
