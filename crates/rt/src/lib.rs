// SPDX-License-Identifier: MPL-2.0
//! User-mode runtime for fluid cells.
//!
//! * [`sys`]: one wrapper per system call.
//! * [`ipc`]: messages longer than four words, capability transfer and the
//!   passport, through the thread's IPC buffer.
//! * [`cell`]: the capability-slot layout every cell starts with.
//! * [`interface!`]: the interface definition language. One declaration
//!   produces a Rust trait, an IPC client implementing it and a server
//!   loop, so cell code does not know whether a call crosses an
//!   address-space boundary (the sandbox rung will make the same trait a
//!   direct call). Each operation is marked replayable, idempotent or
//!   irreversible for kernel undo (Phase 3).

#![no_std]

pub mod cell;
pub mod fonts;
pub mod idl;
pub mod ipc;
pub mod outbox;
pub mod placement;
pub mod sandbox;
pub mod sys;
pub mod trace;

pub use substrate_core::abi;
