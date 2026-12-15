// SPDX-License-Identifier: MPL-2.0
//! File-system cell: FLUIDFS0 on top of a `Block` service, serving `Fs`.

#![no_std]
#![no_main]

use cells::Shared;
use fluidfs::{BLOCK, Disk, Error};
use interfaces::{Block, BlockClient, FS_DATA, FS_NAME, Fs, serve_fs};
use rt::cell::{self, HEAP_FRAMES, USES, heap};
use rt::idl::err;

rt::manifest!(b"name=fs\nprovides=fs\nuses=block\nheap=1\n");
rt::cell_main!(main);

/// The block service, through heap page 0, which is attached to it.
struct BlockDisk {
    blk: BlockClient,
    buf: Shared,
}

impl Disk for BlockDisk {
    fn blocks(&mut self) -> u64 {
        self.blk.capacity().unwrap_or(0)
    }

    fn read(&mut self, block: u64, out: &mut [u8; BLOCK]) -> Result<(), Error> {
        self.blk.read(block).map_err(|_| Error::Io)?;
        out.copy_from_slice(self.buf.bytes());
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8; BLOCK]) -> Result<(), Error> {
        self.buf.bytes().copy_from_slice(data);
        self.blk.write(block).map_err(|_| Error::Io)?;
        Ok(())
    }
}

/// Clients with an attached frame, by badge (the shell, the supervisor's
/// native-code cache, the documents and settings services).
const CLIENTS: usize = 8;

struct Server {
    fs: fluidfs::Fs<BlockDisk>,
    clients: [Option<(u64, Shared)>; CLIENTS],
    /// Whose staged write is in progress.
    stager: Option<u64>,
}

fn code(e: Error) -> u64 {
    match e {
        Error::NotFound => err::NOT_FOUND,
        Error::NoSpace => err::NO_SPACE,
        Error::BadName | Error::TooBig => err::INVALID,
        Error::Io | Error::NotFormatted | Error::BadSize => err::IO,
    }
}

impl Server {
    /// The calling client's frame.
    fn frame(&self) -> Result<&'static mut [u8; 4096], u64> {
        let b = rt::idl::badge();
        let c = self.clients.iter().flatten().find(|(badge, _)| *badge == b);
        Ok(c.ok_or(err::NOT_ATTACHED)?.1.bytes())
    }

    /// The client's frame and a copy of the file name in it.
    fn request(&self, name_len: u64) -> Result<(&'static mut [u8; 4096], [u8; 64], usize), u64> {
        let buf = self.frame()?;
        let n = name_len as usize;
        if n == 0 || n > fluidfs::NAME_MAX {
            return Err(err::INVALID);
        }
        let mut name = [0u8; 64];
        name[..n].copy_from_slice(&buf[FS_NAME as usize..FS_NAME as usize + n]);
        Ok((buf, name, n))
    }
}

impl Fs for Server {
    fn list(&mut self, index: u64) -> Result<u64, u64> {
        let buf = self.frame()?;
        let (name, size) = self.fs.list(index as usize).ok_or(err::NOT_FOUND)?;
        buf[FS_NAME as usize..FS_NAME as usize + name.len()].copy_from_slice(name);
        Ok(name.len() as u64 | u64::from(size) << 32)
    }

    fn read(&mut self, name_len: u64) -> Result<u64, u64> {
        let (buf, name, n) = self.request(name_len)?;
        self.fs.read(&name[..n], &mut buf[FS_DATA as usize..]).map(|s| s as u64).map_err(code)
    }

    fn write(&mut self, name_len: u64, len: u64) -> Result<u64, u64> {
        let (buf, name, n) = self.request(name_len)?;
        let data = buf.get(FS_DATA as usize..(FS_DATA + len) as usize).ok_or(err::INVALID)?;
        self.fs.write(&name[..n], data).map(|_| len).map_err(code)
    }

    fn remove(&mut self, name_len: u64) -> Result<u64, u64> {
        let (_, name, n) = self.request(name_len)?;
        self.fs.remove(&name[..n]).map(|_| 0).map_err(code)
    }

    fn stage(&mut self, size: u64) -> Result<u64, u64> {
        self.stager = Some(rt::idl::badge());
        self.fs.stage(size as usize).map(|_| 0).map_err(code)
    }

    fn put(&mut self, offset: u64, len: u64) -> Result<u64, u64> {
        if self.stager != Some(rt::idl::badge()) {
            return Err(err::NOT_FOUND);
        }
        let buf = self.frame()?;
        let data = buf.get(FS_DATA as usize..(FS_DATA + len) as usize).ok_or(err::INVALID)?;
        self.fs.put(offset as usize, data).map(|_| len).map_err(code)
    }

    fn commit(&mut self, name_len: u64) -> Result<u64, u64> {
        if self.stager != Some(rt::idl::badge()) {
            return Err(err::NOT_FOUND);
        }
        let (_, name, n) = self.request(name_len)?;
        self.stager = None;
        self.fs.commit(&name[..n]).map(|_| 0).map_err(code)
    }

    fn read_at(&mut self, name_len: u64, offset: u64) -> Result<u64, u64> {
        let (buf, name, n) = self.request(name_len)?;
        self.fs.read_at(&name[..n], offset as usize, &mut buf[FS_DATA as usize..]).map(|s| s as u64).map_err(code)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let b = rt::idl::badge();
        let frame = Shared(cell::map_attached(slot).map_err(|e| e as u64)?);
        // The client's earlier frame, else a free place, else the oldest.
        let i = (self.clients.iter().position(|c| c.as_ref().is_some_and(|(x, _)| *x == b)))
            .or_else(|| self.clients.iter().position(Option::is_none))
            .unwrap_or(0);
        self.clients[i] = Some((b, frame));
        Ok(0)
    }
}

fn main() -> ! {
    let mut blk = BlockClient::new(USES);
    blk.attach(HEAP_FRAMES).expect("attach buffer to the block service");
    let disk = BlockDisk { blk, buf: Shared(heap(0)) };
    let fs = match fluidfs::Fs::mount(disk) {
        Ok(fs) => fs,
        // Never format a disk on our own: that is the user's decision.
        Err(e) => panic!("fs: cannot mount: {e:?}"),
    };
    rt::println!("fs: mounted FLUIDFS0");
    serve_fs(&mut Server { fs, clients: [const { None }; CLIENTS], stager: None }, cell::SERVE, cell::FIRST_FREE)
}
