// SPDX-License-Identifier: MPL-2.0
//! Disk images in the file-system cell's format (mkfs), built with the
//! same `fluidfs` crate the cell uses.

use crate::Result;
use fluidfs::{BLOCK, Block, Disk, Error, Fs};
use std::fs;
use std::path::Path;

/// 4 MiB.
pub const BLOCKS: u64 = 1024;

pub struct Image(pub Vec<u8>);

impl Disk for &mut Image {
    fn blocks(&mut self) -> u64 {
        (self.0.len() / BLOCK) as u64
    }
    fn read(&mut self, b: u64, buf: &mut Block) -> std::result::Result<(), Error> {
        let at = b as usize * BLOCK;
        buf.copy_from_slice(self.0.get(at..at + BLOCK).ok_or(Error::Io)?);
        Ok(())
    }
    fn write(&mut self, b: u64, buf: &Block) -> std::result::Result<(), Error> {
        let at = b as usize * BLOCK;
        self.0.get_mut(at..at + BLOCK).ok_or(Error::Io)?.copy_from_slice(buf);
        Ok(())
    }
}

/// Writes a freshly formatted image holding `files`.
pub fn create(path: &Path, files: &[(&str, &[u8])]) -> Result {
    let mut img = Image(vec![0; BLOCKS as usize * BLOCK]);
    fluidfs::format(&mut &mut img).map_err(|e| format!("mkfs: {e:?}"))?;
    let mut fs = Fs::mount(&mut img).map_err(|e| format!("mkfs: {e:?}"))?;
    for (name, data) in files {
        fs.write(name.as_bytes(), data).map_err(|e| format!("mkfs: {name}: {e:?}"))?;
    }
    fs::write(path, &img.0).map_err(|e| format!("write {}: {e}", path.display()))
}

/// The files in an image, with their contents.
pub fn files(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut img = Image(fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?);
    let mut fs = Fs::mount(&mut img).map_err(|e| format!("mount {}: {e:?}", path.display()))?;
    let mut names = Vec::new();
    while let Some((name, _)) = fs.list(names.len()) {
        names.push(name.to_vec());
    }
    let mut out = Vec::new();
    for name in names {
        let mut buf = vec![0; fluidfs::MAX_FILE];
        let n = fs.read(&name, &mut buf).map_err(|e| format!("read file: {e:?}"))?;
        buf.truncate(n);
        out.push((String::from_utf8_lossy(&name).into_owned(), buf));
    }
    Ok(out)
}
