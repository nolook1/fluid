// SPDX-License-Identifier: MPL-2.0
//! The documents service, for std apps: the same `Files` interface the
//! in-house apps use, with owned strings and buffers instead of fixed
//! arrays. Bulk data goes through heap page 0, the frame the app attaches
//! to the service (`platform` keeps the window's surface after it).

use interfaces::{FS_DATA, FS_MAX_DATA, FS_NAME, Files, FilesClient, files};
use rt::cell::{HEAP_FRAMES, heap};

/// The heap page shared with the documents service.
const FRAME_PAGE: u64 = 0;

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: heap page FRAME_PAGE is this cell's own, mapped read-write
    // for its life; the documents service reads it only during a call.
    unsafe { &mut *(heap(FRAME_PAGE) as *mut [u8; 4096]) }
}

/// An entry of a folder: its path (a folder's ends in `/`) and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
}

impl Entry {
    pub fn is_folder(&self) -> bool {
        self.path.ends_with('/')
    }
    /// The last part of the path, without a folder's `/`.
    pub fn name(&self) -> &str {
        let p = self.path.trim_end_matches('/');
        p.rsplit('/').next().unwrap_or(p)
    }
}

pub struct Docs {
    client: FilesClient,
}

/// Errors are the interface's (`rt::idl::err`).
pub type Result<T> = core::result::Result<T, u64>;

impl Docs {
    /// Attaches the shared frame to the documents service (`files` in
    /// the app's `uses=`).
    pub fn connect() -> Result<Docs> {
        let slot = crate::platform::uses_slot("files").ok_or(rt::idl::err::NOT_FOUND)?;
        let mut client = FilesClient::new(slot);
        client.attach(HEAP_FRAMES + FRAME_PAGE)?;
        Ok(Docs { client })
    }

    fn put_path(p: &str) -> u64 {
        let n = p.len().min(files::PATH_MAX);
        frame()[FS_NAME as usize..FS_NAME as usize + n].copy_from_slice(&p.as_bytes()[..n]);
        n as u64
    }

    fn path(len: u64) -> String {
        let n = (len as usize).min(files::PATH_MAX);
        String::from_utf8_lossy(&frame()[FS_NAME as usize..FS_NAME as usize + n]).into_owned()
    }

    /// Shows the picker ([`files::OPEN`] or [`files::SAVE`], with a
    /// suggested name); the file the user chose, as a handle and its path,
    /// or `None` if they cancelled.
    pub fn pick(&mut self, mode: u64, suggest: &str) -> Result<Option<(u64, String)>> {
        let n = Self::put_path(suggest);
        match self.client.pick(mode, n) {
            Ok(r) => Ok(Some((r & 0xffff_ffff, Self::path(r >> 32)))),
            Err(rt::idl::err::NOT_FOUND) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn size(&mut self, h: u64) -> Result<u64> {
        self.client.size(h)
    }

    /// The whole file, up to `max` bytes (and whether it was longer).
    pub fn read(&mut self, h: u64, max: usize) -> Result<(Vec<u8>, bool)> {
        let size = self.client.size(h)? as usize;
        let mut out = Vec::with_capacity(size.min(max));
        while out.len() < size.min(max) {
            let n = (self.client.read(h, out.len() as u64)? as usize).min(FS_MAX_DATA as usize);
            if n == 0 {
                break;
            }
            let n = n.min(max - out.len());
            out.extend_from_slice(&frame()[FS_DATA as usize..FS_DATA as usize + n]);
        }
        Ok((out, size > max))
    }

    /// Replaces the file with `data`, all at once.
    pub fn write(&mut self, h: u64, data: &[u8]) -> Result<()> {
        self.client.stage(h, data.len() as u64)?;
        for (i, chunk) in data.chunks(FS_MAX_DATA as usize).enumerate() {
            frame()[FS_DATA as usize..FS_DATA as usize + chunk.len()].copy_from_slice(chunk);
            self.client.put(h, (i * FS_MAX_DATA as usize) as u64, chunk.len() as u64)?;
        }
        self.client.commit(h).map(|_| ())
    }

    pub fn close(&mut self, h: u64) {
        let _ = self.client.close(h);
    }

    /// Documents apps only: the entries of the folder `dir` (empty for
    /// the top, else ending in `/`).
    pub fn list(&mut self, dir: &str) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        loop {
            let n = Self::put_path(dir);
            match self.client.list(n, out.len() as u64) {
                Ok(r) => out.push(Entry { path: Self::path(r & 0xffff_ffff), size: r >> 32 }),
                Err(rt::idl::err::NOT_FOUND) => return Ok(out),
                Err(e) => return Err(e),
            }
        }
    }

    /// Documents apps only: a handle to `path` (a path ending in `/`
    /// makes the folder).
    pub fn open(&mut self, path: &str) -> Result<u64> {
        let n = Self::put_path(path);
        self.client.open(n)
    }

    /// Documents apps only.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let n = Self::put_path(path);
        self.client.remove(n).map(|_| ())
    }

    /// Documents apps only: renames `from` to `to`.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let h = self.open(from)?;
        let n = Self::put_path(to);
        let r = self.client.rename(h, n).map(|_| ());
        self.close(h);
        r
    }
}
