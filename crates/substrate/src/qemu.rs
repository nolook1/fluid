// SPDX-License-Identifier: MPL-2.0
//! Leaving QEMU from inside the guest, for automated tests.
//!
//! QEMU's `isa-debug-exit` device at port 0xf4 terminates the emulator with
//! exit status `(value << 1) | 1`. Only compiled in with the `qemu-exit`
//! feature: on real hardware port 0xf4 may belong to something else.

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum ExitCode {
    /// Host sees exit status 33.
    Success = 0x10,
    /// Host sees exit status 35.
    Failure = 0x11,
}

pub fn exit(code: ExitCode) -> ! {
    // SAFETY: with the `qemu-exit` feature the build only runs under QEMU
    // with isa-debug-exit at 0xf4 (see xtask).
    unsafe { crate::arch::outl(0xf4, code as u32) };
    // If the device is missing, stop here instead.
    crate::arch::halt_forever()
}
