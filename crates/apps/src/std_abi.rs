// SPDX-License-Identifier: MPL-2.0
//! The rest of what fluid's std platform layer (`std-fluid/std.patch`)
//! asks of an app cell: output, a clock, random bytes and exit. Memory is
//! in [`crate::alloc`].

/// Standard output and error both go to the debug console, which is what
/// `rt::println!` writes to.
#[unsafe(no_mangle)]
extern "C" fn __fluid_write(_fd: u32, p: *const u8, len: usize) {
    // SAFETY: std passes a valid byte slice.
    let bytes = unsafe { core::slice::from_raw_parts(p, len) };
    match core::str::from_utf8(bytes) {
        Ok(s) => rt::sys::print(s),
        Err(e) => {
            // SAFETY: the prefix up to `valid_up_to` is valid UTF-8.
            rt::sys::print(unsafe { core::str::from_utf8_unchecked(&bytes[..e.valid_up_to()]) });
            rt::sys::print("\u{fffd}");
        }
    }
}

/// `Instant::now`: the time-stamp counter, in nanoseconds at the
/// frequency the substrate calibrated at boot.
#[unsafe(no_mangle)]
extern "C" fn __fluid_monotonic_ns() -> u64 {
    let khz = rt::sys::tsc_khz().max(1);
    let t = rt::sys::rdtsc();
    (u128::from(t) * 1_000_000 / u128::from(khz)) as u64
}

/// Random bytes for std (`HashMap` keys). Not a source for secrets: the
/// time-stamp counter, mixed (splitmix64). fluid has no entropy service
/// yet; an app that needs real randomness must not rely on this.
#[unsafe(no_mangle)]
extern "C" fn __fluid_random(p: *mut u8, len: usize) {
    let mut x = rt::sys::rdtsc() ^ 0x9e37_79b9_7f4a_7c15;
    for i in 0..len {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        // SAFETY: std passes `len` writable bytes.
        unsafe { *p.add(i) = (z ^ (z >> 31)) as u8 };
    }
}

/// `std::process::exit`: the app is done (the supervisor stops it).
#[unsafe(no_mangle)]
extern "C" fn __fluid_exit(_code: i32) -> ! {
    rt::cell::exit()
}
