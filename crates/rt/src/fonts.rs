// SPDX-License-Identifier: MPL-2.0
//! The system's fonts, shared read-only with every cell whose manifest
//! says `fonts=yes` (0.2.0, for app cells whose toolkit reads font files
//! itself: egui). The supervisor holds one copy, in its own image, and
//! maps the same pages at [`BASE`] in each such cell, so a font costs its
//! memory once however many apps are open. Apps may use only these
//! fonts.
//!
//! Each file starts on a page of its own, in the order of [`FILES`]; the
//! layout is computed here from the files' sizes, so the supervisor and
//! the apps agree on it without anything being sent.

/// Where the fonts are mapped in a cell, read-only.
pub const BASE: u64 = 0x0000_6000_0000_0000;

/// A font file: its name, and where it lies from [`BASE`].
#[derive(Clone, Copy, Debug)]
pub struct File {
    pub name: &'static str,
    pub offset: usize,
    pub len: usize,
}

const fn pages(len: usize) -> usize {
    len.div_ceil(4096) * 4096
}

const SANS: usize = include_bytes!("../../../assets/fonts/DejaVuSans.ttf").len();
const SANS_BOLD: usize = include_bytes!("../../../assets/fonts/DejaVuSans-Bold.ttf").len();
const MONO: usize = include_bytes!("../../../assets/fonts/DejaVuSansMono.ttf").len();

/// The font files, in the order they are laid out. The paths are
/// relative to `assets/fonts`.
pub const FILES: [File; 3] = [
    File { name: "DejaVuSans.ttf", offset: 0, len: SANS },
    File { name: "DejaVuSans-Bold.ttf", offset: pages(SANS), len: SANS_BOLD },
    File { name: "DejaVuSansMono.ttf", offset: pages(SANS) + pages(SANS_BOLD), len: MONO },
];

/// Pages the fonts take.
pub const PAGES: usize = (pages(SANS) + pages(SANS_BOLD) + pages(MONO)) / 4096;

/// A font's bytes, in a cell whose manifest says `fonts=yes`.
#[cfg(not(target_arch = "x86"))]
pub fn get(f: &File) -> &'static [u8] {
    // SAFETY: the supervisor maps PAGES read-only pages at BASE in every
    // `fonts=yes` cell before it starts, and never unmaps them while it
    // runs; the file lies inside them.
    unsafe { core::slice::from_raw_parts((BASE as usize + f.offset) as *const u8, f.len) }
}
