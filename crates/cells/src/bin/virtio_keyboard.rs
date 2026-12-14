// SPDX-License-Identifier: MPL-2.0
//! Virtio keyboard driver cell (Phase 10): forwards its events to the
//! compositor (`cells::input`).

#![no_std]
#![no_main]

rt::manifest!(b"name=virtio-keyboard\nuses=display\npci=1af4:1052#0\nirq=msi\nheap=4\n");
rt::cell_main!(main);

fn main() -> ! {
    cells::input::run("virtio-keyboard")
}
