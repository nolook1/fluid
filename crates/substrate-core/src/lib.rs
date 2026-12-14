// SPDX-License-Identifier: MPL-2.0
//! The substrate's pure logic, kept free of hardware access so it can be
//! unit-tested on the host and model-checked (Kani) or verified (Verus).
//! `crates/substrate` wires these structures to the machine.

#![no_std]
#![forbid(unsafe_code)]

pub mod abi;
pub mod cap;
pub mod frames;
pub mod passport;
pub mod tsc;
