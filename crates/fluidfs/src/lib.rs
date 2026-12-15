// SPDX-License-Identifier: MPL-2.0
//! FLUIDFS0: a deliberately small flat file system.
//!
//! Layout, in 4 KiB blocks:
//!
//! | block | contents |
//! |---|---|
//! | 0 | superblock: magic `FLUIDFS0`, block count |
//! | 1 | allocation bitmap (one bit per block, so at most 32768 blocks = 128 MiB) |
//! | 2 | directory: 64 entries of 64 bytes |
//! | 3.. | file data, one contiguous extent of at most 256 blocks (1 MiB) per file |
//!
//! Directory entry: name (48 bytes, length-prefixed: byte 0 is the
//! length, so names are at most 47 bytes), size (u32), first block (u32),
//! block count (u32), flags (u32, bit 0 = in use). All integers are
//! little-endian.
//!
//! Updates never overwrite live data: a write goes to newly allocated
//! blocks, then the bitmap marks them used, then the directory entry
//! points at them, then the old blocks are freed. A crash between steps
//! can leak blocks but cannot leave a directory entry pointing at
//! half-written data. (Kernel undo in Phase 3 restarts the cell; this
//! ordering is what makes the `Replayable` marking on writes honest.)
//!
//! Files larger than one request can carry are written in stages, with
//! the same ordering: [`Fs::stage`] takes a free extent (in memory only),
//! [`Fs::put`] fills it, and [`Fs::commit`] marks it used and points the
//! directory entry at it. Nothing reaches the disk's metadata before the
//! commit, so an unfinished staged write leaves no trace.

#![no_std]
#![forbid(unsafe_code)]

pub const BLOCK: usize = 4096;
pub const MAGIC: &[u8; 8] = b"FLUIDFS0";
pub const MAX_BLOCKS: u64 = (BLOCK * 8) as u64;
pub const ENTRIES: usize = 64;
pub const ENTRY: usize = 64;
pub const NAME_MAX: usize = 47;
pub const EXTENT_MAX: u32 = 256;
pub const MAX_FILE: usize = EXTENT_MAX as usize * BLOCK;
const BITMAP: u64 = 1;
const DIR: u64 = 2;
const DATA: u64 = 3;

pub type Block = [u8; BLOCK];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The disk failed or refused the request.
    Io,
    /// No FLUIDFS0 superblock, or an inconsistent one.
    NotFormatted,
    /// Disk too small or too large for the format.
    BadSize,
    NotFound,
    /// Name empty or longer than [`NAME_MAX`].
    BadName,
    /// File larger than [`MAX_FILE`] or the caller's buffer.
    TooBig,
    /// No free directory entry or no free extent.
    NoSpace,
}

/// The block device underneath.
pub trait Disk {
    fn blocks(&mut self) -> u64;
    fn read(&mut self, block: u64, buf: &mut Block) -> Result<(), Error>;
    fn write(&mut self, block: u64, buf: &Block) -> Result<(), Error>;
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Writes an empty file system covering the whole disk.
pub fn format<D: Disk>(disk: &mut D) -> Result<(), Error> {
    let n = disk.blocks();
    if !(DATA + 1..=MAX_BLOCKS).contains(&n) {
        return Err(Error::BadSize);
    }
    let mut b = [0u8; BLOCK];
    b[..8].copy_from_slice(MAGIC);
    b[8..16].copy_from_slice(&n.to_le_bytes());
    disk.write(0, &b)?;
    b = [0; BLOCK];
    for i in 0..DATA {
        b[(i / 8) as usize] |= 1 << (i % 8);
    }
    disk.write(BITMAP, &b)?;
    disk.write(DIR, &[0; BLOCK])
}

/// A mounted file system. Holds the bitmap and directory in memory
/// (8 KiB) and writes them through on every change.
pub struct Fs<D: Disk> {
    disk: D,
    blocks: u64,
    bitmap: Block,
    dir: Block,
    /// A staged write: its extent, which only the in-memory bitmap marks.
    staged: Option<Entry>,
}

/// One directory entry, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub size: u32,
    pub first: u32,
    pub count: u32,
}

impl<D: Disk> Fs<D> {
    pub fn mount(mut disk: D) -> Result<Self, Error> {
        let mut sb = [0u8; BLOCK];
        disk.read(0, &mut sb)?;
        if &sb[..8] != MAGIC {
            return Err(Error::NotFormatted);
        }
        let blocks = u64::from_le_bytes(sb[8..16].try_into().unwrap());
        if !(DATA + 1..=MAX_BLOCKS).contains(&blocks) || blocks > disk.blocks() {
            return Err(Error::NotFormatted);
        }
        let mut fs = Fs { disk, blocks, bitmap: [0; BLOCK], dir: [0; BLOCK], staged: None };
        fs.disk.read(BITMAP, &mut fs.bitmap)?;
        fs.disk.read(DIR, &mut fs.dir)?;
        Ok(fs)
    }

    pub fn into_disk(self) -> D {
        self.disk
    }

    fn slot(&self, i: usize) -> &[u8] {
        &self.dir[i * ENTRY..(i + 1) * ENTRY]
    }

    fn in_use(&self, i: usize) -> bool {
        u32_at(self.slot(i), 60) & 1 != 0
    }

    fn name(&self, i: usize) -> &[u8] {
        let e = self.slot(i);
        &e[1..1 + (e[0] as usize).min(NAME_MAX)]
    }

    fn entry(&self, i: usize) -> Entry {
        let e = self.slot(i);
        Entry { size: u32_at(e, 48), first: u32_at(e, 52), count: u32_at(e, 56) }
    }

    fn find(&self, name: &[u8]) -> Option<usize> {
        (0..ENTRIES).find(|&i| self.in_use(i) && self.name(i) == name)
    }

    /// The `n`th file (in directory order): its name and size.
    pub fn list(&self, n: usize) -> Option<(&[u8], u32)> {
        (0..ENTRIES).filter(|&i| self.in_use(i)).nth(n).map(|i| (self.name(i), self.entry(i).size))
    }

    /// Reads a whole file into `out`; returns its size.
    pub fn read(&mut self, name: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        let e = self.entry(self.find(name).ok_or(Error::NotFound)?);
        let size = e.size as usize;
        if size > out.len() || e.count > EXTENT_MAX || u64::from(e.first) + u64::from(e.count) > self.blocks {
            return Err(Error::TooBig);
        }
        let mut b = [0u8; BLOCK];
        for k in 0..e.count as usize {
            let start = k * BLOCK;
            if start >= size {
                break;
            }
            self.disk.read(u64::from(e.first) + k as u64, &mut b)?;
            let n = (size - start).min(BLOCK);
            out[start..start + n].copy_from_slice(&b[..n]);
        }
        Ok(size)
    }

    /// Reads up to `out.len()` bytes of a file from `offset`; returns how
    /// many (0 at or past the end).
    pub fn read_at(&mut self, name: &[u8], offset: usize, out: &mut [u8]) -> Result<usize, Error> {
        let e = self.entry(self.find(name).ok_or(Error::NotFound)?);
        let size = e.size as usize;
        if e.count > EXTENT_MAX
            || size > e.count as usize * BLOCK
            || u64::from(e.first) + u64::from(e.count) > self.blocks
        {
            return Err(Error::TooBig);
        }
        let n = size.saturating_sub(offset).min(out.len());
        let mut b = [0u8; BLOCK];
        let mut done = 0;
        while done < n {
            let at = offset + done;
            self.disk.read(u64::from(e.first) + (at / BLOCK) as u64, &mut b)?;
            let k = (BLOCK - at % BLOCK).min(n - done);
            out[done..done + k].copy_from_slice(&b[at % BLOCK..at % BLOCK + k]);
            done += k;
        }
        Ok(n)
    }

    /// Starts a staged write of a `size`-byte file, dropping any earlier
    /// unfinished one.
    pub fn stage(&mut self, size: usize) -> Result<(), Error> {
        self.unstage();
        if size > MAX_FILE {
            return Err(Error::TooBig);
        }
        let count = size.div_ceil(BLOCK).max(1) as u64;
        let first = self.find_extent(count).ok_or(Error::NoSpace)?;
        self.mark(first, count, true);
        self.staged = Some(Entry { size: size as u32, first: first as u32, count: count as u32 });
        Ok(())
    }

    /// Drops an unfinished staged write.
    pub fn unstage(&mut self) {
        if let Some(e) = self.staged.take() {
            self.mark(u64::from(e.first), u64::from(e.count), false);
        }
    }

    /// Writes `data` at `offset` into the staged file.
    pub fn put(&mut self, offset: usize, data: &[u8]) -> Result<(), Error> {
        let e = self.staged.ok_or(Error::NotFound)?;
        if offset.checked_add(data.len()).is_none_or(|end| end > e.size as usize) {
            return Err(Error::TooBig);
        }
        let mut b = [0u8; BLOCK];
        let mut done = 0;
        while done < data.len() {
            let at = offset + done;
            let block = u64::from(e.first) + (at / BLOCK) as u64;
            let k = (BLOCK - at % BLOCK).min(data.len() - done);
            if k < BLOCK {
                self.disk.read(block, &mut b)?;
            }
            b[at % BLOCK..at % BLOCK + k].copy_from_slice(&data[done..done + k]);
            self.disk.write(block, &b)?;
            done += k;
        }
        Ok(())
    }

    /// Makes the staged file `name`, replacing any file of that name.
    pub fn commit(&mut self, name: &[u8]) -> Result<(), Error> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(Error::BadName);
        }
        let e = self.staged.ok_or(Error::NotFound)?;
        let old = self.find(name);
        let index = match old {
            Some(i) => i,
            None => (0..ENTRIES).find(|&i| !self.in_use(i)).ok_or(Error::NoSpace)?,
        };
        self.staged = None;
        self.disk.write(BITMAP, &self.bitmap)?;
        self.link(index, name, e, old)
    }

    /// Points directory entry `index` at `e`, then frees the old extent.
    fn link(&mut self, index: usize, name: &[u8], e: Entry, old: Option<usize>) -> Result<(), Error> {
        let previous = old.map(|i| self.entry(i));
        let d = &mut self.dir[index * ENTRY..(index + 1) * ENTRY];
        d.fill(0);
        d[0] = name.len() as u8;
        d[1..1 + name.len()].copy_from_slice(name);
        put_u32(d, 48, e.size);
        put_u32(d, 52, e.first);
        put_u32(d, 56, e.count);
        put_u32(d, 60, 1);
        self.disk.write(DIR, &self.dir)?;
        if let Some(p) = previous {
            self.release(p)?;
        }
        Ok(())
    }

    fn used(&self, b: u64) -> bool {
        self.bitmap[(b / 8) as usize] & (1 << (b % 8)) != 0
    }

    fn mark(&mut self, first: u64, count: u64, used: bool) {
        for b in first..first + count {
            let (i, bit) = ((b / 8) as usize, 1u8 << (b % 8));
            if used {
                self.bitmap[i] |= bit;
            } else {
                self.bitmap[i] &= !bit;
            }
        }
    }

    /// First fit for `count` contiguous free blocks.
    fn find_extent(&self, count: u64) -> Option<u64> {
        let mut run = 0;
        for b in DATA..self.blocks {
            if self.used(b) {
                run = 0;
            } else {
                run += 1;
                if run == count {
                    return Some(b + 1 - count);
                }
            }
        }
        None
    }

    /// Creates or replaces a file (see the module notes on ordering).
    pub fn write(&mut self, name: &[u8], data: &[u8]) -> Result<(), Error> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(Error::BadName);
        }
        if data.len() > MAX_FILE {
            return Err(Error::TooBig);
        }
        let old = self.find(name);
        let index = match old {
            Some(i) => i,
            None => (0..ENTRIES).find(|&i| !self.in_use(i)).ok_or(Error::NoSpace)?,
        };
        let count = data.len().div_ceil(BLOCK).max(1) as u64;
        let first = self.find_extent(count).ok_or(Error::NoSpace)?;
        for k in 0..count as usize {
            let mut b = [0u8; BLOCK];
            let chunk = &data[(k * BLOCK).min(data.len())..((k + 1) * BLOCK).min(data.len())];
            b[..chunk.len()].copy_from_slice(chunk);
            self.disk.write(first + k as u64, &b)?;
        }
        self.mark(first, count, true);
        self.write_bitmap()?;
        self.link(index, name, Entry { size: data.len() as u32, first: first as u32, count: count as u32 }, old)
    }

    fn release(&mut self, e: Entry) -> Result<(), Error> {
        let (first, count) = (u64::from(e.first), u64::from(e.count));
        if first >= DATA && first + count <= self.blocks {
            self.mark(first, count, false);
            self.write_bitmap()?;
        }
        Ok(())
    }

    /// Writes the bitmap, without a staged write's blocks: those are used
    /// on disk only once the write is committed.
    fn write_bitmap(&mut self) -> Result<(), Error> {
        let mut b = self.bitmap;
        if let Some(e) = self.staged {
            for k in u64::from(e.first)..u64::from(e.first) + u64::from(e.count) {
                b[(k / 8) as usize] &= !(1u8 << (k % 8));
            }
        }
        self.disk.write(BITMAP, &b)
    }

    pub fn remove(&mut self, name: &[u8]) -> Result<(), Error> {
        let i = self.find(name).ok_or(Error::NotFound)?;
        let e = self.entry(i);
        self.dir[i * ENTRY..(i + 1) * ENTRY].fill(0);
        self.disk.write(DIR, &self.dir)?;
        self.release(e)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{boxed::Box, vec, vec::Vec};

    struct Ram(Vec<Box<Block>>);

    impl Disk for &mut Ram {
        fn blocks(&mut self) -> u64 {
            self.0.len() as u64
        }
        fn read(&mut self, b: u64, buf: &mut Block) -> Result<(), Error> {
            *buf = **self.0.get(b as usize).ok_or(Error::Io)?;
            Ok(())
        }
        fn write(&mut self, b: u64, buf: &Block) -> Result<(), Error> {
            **self.0.get_mut(b as usize).ok_or(Error::Io)? = *buf;
            Ok(())
        }
    }

    fn ram(n: usize) -> Ram {
        Ram((0..n).map(|_| Box::new([0u8; BLOCK])).collect())
    }

    #[test]
    fn unformatted_disk_is_refused() {
        let mut r = ram(16);
        assert!(matches!(Fs::mount(&mut r), Err(Error::NotFormatted)));
        assert_eq!(format(&mut &mut ram(3)), Err(Error::BadSize));
    }

    #[test]
    fn write_read_replace_remove_and_persist() {
        let mut r = ram(64);
        format(&mut &mut r).unwrap();
        {
            let mut fs = Fs::mount(&mut r).unwrap();
            assert_eq!(fs.list(0), None);
            fs.write(b"a.txt", b"hello").unwrap();
            let big: Vec<u8> = (0..3 * BLOCK + 7).map(|i| i as u8).collect();
            fs.write(b"big", &big).unwrap();
            fs.write(b"a.txt", b"hello again").unwrap();
            let mut out = vec![0u8; MAX_FILE];
            assert_eq!(fs.read(b"a.txt", &mut out), Ok(11));
            assert_eq!(&out[..11], b"hello again");
            assert_eq!(fs.read(b"big", &mut out), Ok(big.len()));
            assert_eq!(&out[..big.len()], &big[..]);
            assert_eq!(fs.list(0), Some((&b"a.txt"[..], 11)));
            assert_eq!(fs.list(1), Some((&b"big"[..], big.len() as u32)));
            assert_eq!(fs.remove(b"nope"), Err(Error::NotFound));
            assert_eq!(fs.write(b"", b"x"), Err(Error::BadName));
            assert_eq!(fs.write(&[b'x'; 48], b"x"), Err(Error::BadName));
            assert_eq!(fs.write(b"x", &vec![0; MAX_FILE + 1]), Err(Error::TooBig));
            fs.remove(b"big").unwrap();
        }
        // Remount: contents and free space survive.
        let mut fs = Fs::mount(&mut r).unwrap();
        let mut out = [0u8; 64];
        assert_eq!(fs.read(b"a.txt", &mut out), Ok(11));
        assert_eq!(fs.list(1), None);
        let used = (0..64).filter(|&b| fs.used(b)).count();
        assert_eq!(used, 3 + 1, "metadata plus one block for a.txt; replaced and removed blocks freed");
    }

    #[test]
    fn staged_writes_and_reads_at_offsets() {
        let mut r = ram(400);
        format(&mut &mut r).unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + i / 4096) as u8).collect();
        {
            let mut fs = Fs::mount(&mut r).unwrap();
            fs.write(b"keep", b"kept").unwrap();
            fs.stage(big.len()).unwrap();
            // Odd-sized pieces, as a request carries them.
            for (k, piece) in big.chunks(3840).enumerate() {
                fs.put(k * 3840, piece).unwrap();
            }
            assert_eq!(fs.put(big.len() - 1, b"xy"), Err(Error::TooBig));
            // Another file written meanwhile does not take the staged
            // blocks, and does not mark them used on disk.
            fs.write(b"other", &[9; 5000]).unwrap();
            assert_eq!(fs.read_at(b"big", 0, &mut [0; 8]), Err(Error::NotFound));
            fs.commit(b"big").unwrap();
            assert_eq!(fs.put(0, b"x"), Err(Error::NotFound), "nothing staged after a commit");
        }
        let mut fs = Fs::mount(&mut r).unwrap();
        let mut out = vec![0u8; big.len()];
        let mut at = 0;
        loop {
            let n = fs.read_at(b"big", at, &mut out[at..(at + 3840).min(big.len())]).unwrap();
            if n == 0 {
                break;
            }
            at += n;
        }
        assert_eq!(at, big.len());
        assert!(out == big);
        assert_eq!(fs.read_at(b"big", big.len() + 5, &mut [0; 8]), Ok(0));
        let mut five = [0u8; 5000];
        assert_eq!(fs.read(b"other", &mut five), Ok(5000));
        // An unfinished staged write leaves nothing behind.
        let used = (0..400).filter(|&b| fs.used(b)).count();
        fs.stage(100_000).unwrap();
        fs.put(0, &[1; 100]).unwrap();
        let fs = Fs::mount(&mut r).unwrap();
        assert_eq!((0..400).filter(|&b| fs.used(b)).count(), used);
        assert_eq!(fs.list(3), None);
    }

    #[test]
    fn full_disk_and_full_directory() {
        let mut r = ram(8);
        format(&mut &mut r).unwrap();
        let mut fs = Fs::mount(&mut r).unwrap();
        fs.write(b"a", &[1; 5 * BLOCK]).unwrap();
        assert_eq!(fs.write(b"b", &[1; 1]), Err(Error::NoSpace));
        // Replacing needs room for the new copy before the old one is freed.
        assert_eq!(fs.write(b"a", &[2; 1]), Err(Error::NoSpace));
        let mut out = vec![0u8; 5 * BLOCK];
        assert_eq!(fs.read(b"a", &mut out), Ok(5 * BLOCK));
        assert!(out.iter().all(|&x| x == 1), "failed replace left the old file intact");
        fs.remove(b"a").unwrap();
        let mut r = ram(80);
        format(&mut &mut r).unwrap();
        let mut fs = Fs::mount(&mut r).unwrap();
        for i in 0..ENTRIES {
            fs.write(std::format!("f{i}").as_bytes(), b"").unwrap();
        }
        assert_eq!(fs.write(b"one-more", b""), Err(Error::NoSpace));
    }
}
