// SPDX-License-Identifier: MPL-2.0
//! The interfaces between the Phase 2 cells.
//!
//! Bulk data (text, file names, block contents) travels in one shared 4 KiB
//! frame that the client hands to the server with `attach` before its
//! first call. Offsets and lengths below are byte positions in that frame.

#![no_std]

/// Size of the shared frame.
pub const SHARED: u64 = 4096;

rt::interface! {
    /// A text console (serial line).
    pub trait Console, client ConsoleClient, serve serve_console {
        /// Writes `len` bytes from the start of the shared frame.
        1 Irreversible fn write(len);
        /// Reads one line (without its newline) into the shared frame,
        /// echoing as the user types; returns its length.
        2 Irreversible fn read_line(max);
    }
}

rt::interface! {
    /// A block device with 4 KiB blocks.
    pub trait Block, client BlockClient, serve serve_block {
        /// Number of blocks.
        1 Idempotent fn capacity();
        /// Reads block `block` into the shared frame.
        2 Idempotent fn read(block);
        /// Writes the shared frame to block `block`.
        3 Replayable fn write(block);
    }
}

/// File-name area of the shared frame for [`Fs`] calls.
pub const FS_NAME: u64 = 0;
/// File-data area of the shared frame for [`Fs`] calls.
pub const FS_DATA: u64 = 256;
/// The most file data one call moves.
pub const FS_MAX_DATA: u64 = SHARED - FS_DATA;

rt::interface! {
    /// A flat file system. The file name is at [`FS_NAME`], data at
    /// [`FS_DATA`].
    pub trait Fs, client FsClient, serve serve_fs {
        /// Name of the `index`th file into the name area; returns
        /// `name_len | size << 32`, or `NOT_FOUND` past the last file.
        1 Idempotent fn list(index);
        /// Reads the whole file into the data area; returns its size.
        2 Idempotent fn read(name_len);
        /// Creates or replaces the file with `len` bytes from the data area.
        3 Replayable fn write(name_len, len);
        /// Removes the file.
        4 Replayable fn remove(name_len);
    }
}
