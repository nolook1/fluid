// SPDX-License-Identifier: MPL-2.0
//! Code shared by the Phase 2 cells. Each cell is a binary in `src/bin`.

#![no_std]

pub mod virtio;

/// A shared 4 KiB frame mapped in this cell, viewed as bytes.
pub struct Shared(pub u64);

impl Shared {
    pub fn bytes(&self) -> &'static mut [u8; 4096] {
        // SAFETY: the supervisor (heap frames) or `rt::cell::map_attached`
        // mapped a whole read-write page at this address for the life of
        // the cell. The peer may change it concurrently only while this
        // cell is blocked in a call or waiting for a request, never while
        // the returned slice is in use, because the interfaces are
        // synchronous.
        unsafe { &mut *(self.0 as *mut [u8; 4096]) }
    }
}
