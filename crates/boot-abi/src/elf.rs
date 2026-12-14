// SPDX-License-Identifier: MPL-2.0
//! Just enough ELF64 reading to load the substrate image.
//!
//! Every field is read with explicit bounds checks from a byte slice, so a
//! malformed file produces an error, never undefined behaviour.

/// Why an ELF file was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    TooShort,
    BadMagic,
    Not64Bit,
    NotLittleEndian,
    NotExecutable,
    NotX86_64,
    BadProgramHeaders,
    SegmentOutOfFile,
    SegmentTooLarge,
    Misaligned,
    NoLoadableSegments,
}

pub const PT_LOAD: u32 = 1;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PHDR_SIZE: usize = 56;

/// One program header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub file_size: u64,
    pub mem_size: u64,
    pub align: u64,
}

impl Segment {
    pub fn writable(&self) -> bool {
        self.flags & PF_W != 0
    }
    pub fn executable(&self) -> bool {
        self.flags & PF_X != 0
    }
}

/// A validated ELF64 x86-64 executable.
#[derive(Debug, Clone, Copy)]
pub struct Elf<'a> {
    data: &'a [u8],
    pub entry: u64,
    phoff: usize,
    phnum: usize,
}

fn u16_at(d: &[u8], off: usize) -> Result<u16, ElfError> {
    let b = d.get(off..off + 2).ok_or(ElfError::TooShort)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(d: &[u8], off: usize) -> Result<u32, ElfError> {
    let b = d.get(off..off + 4).ok_or(ElfError::TooShort)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_at(d: &[u8], off: usize) -> Result<u64, ElfError> {
    let b = d.get(off..off + 8).ok_or(ElfError::TooShort)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(b);
    Ok(u64::from_le_bytes(a))
}

impl<'a> Elf<'a> {
    /// Validates the header and every program header.
    pub fn parse(data: &'a [u8]) -> Result<Elf<'a>, ElfError> {
        if data.len() < 64 {
            return Err(ElfError::TooShort);
        }
        if data[0..4] != *b"\x7fELF" {
            return Err(ElfError::BadMagic);
        }
        if data[4] != 2 {
            return Err(ElfError::Not64Bit);
        }
        if data[5] != 1 {
            return Err(ElfError::NotLittleEndian);
        }
        if u16_at(data, 16)? != ET_EXEC {
            return Err(ElfError::NotExecutable);
        }
        if u16_at(data, 18)? != EM_X86_64 {
            return Err(ElfError::NotX86_64);
        }
        let entry = u64_at(data, 24)?;
        let phoff = usize::try_from(u64_at(data, 32)?).map_err(|_| ElfError::BadProgramHeaders)?;
        let phentsize = u16_at(data, 54)? as usize;
        let phnum = u16_at(data, 56)? as usize;
        if phentsize != PHDR_SIZE {
            return Err(ElfError::BadProgramHeaders);
        }
        let table_end =
            phnum.checked_mul(PHDR_SIZE).and_then(|s| s.checked_add(phoff)).ok_or(ElfError::BadProgramHeaders)?;
        if table_end > data.len() {
            return Err(ElfError::BadProgramHeaders);
        }
        let elf = Elf { data, entry, phoff, phnum };
        let mut loadable = 0;
        for seg in elf.segments() {
            if seg.kind != PT_LOAD {
                continue;
            }
            loadable += 1;
            let file_end = seg.offset.checked_add(seg.file_size).ok_or(ElfError::SegmentOutOfFile)?;
            if file_end > data.len() as u64 {
                return Err(ElfError::SegmentOutOfFile);
            }
            if seg.file_size > seg.mem_size || seg.vaddr.checked_add(seg.mem_size).is_none() {
                return Err(ElfError::SegmentTooLarge);
            }
            if seg.vaddr % crate::PAGE_SIZE != seg.offset % crate::PAGE_SIZE {
                return Err(ElfError::Misaligned);
            }
        }
        if loadable == 0 {
            return Err(ElfError::NoLoadableSegments);
        }
        Ok(elf)
    }

    /// All program headers, in file order.
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        (0..self.phnum).map(move |i| {
            let o = self.phoff + i * PHDR_SIZE;
            let d = self.data;
            // Bounds were checked in `parse`.
            Segment {
                kind: u32_at(d, o).unwrap_or(0),
                flags: u32_at(d, o + 4).unwrap_or(0),
                offset: u64_at(d, o + 8).unwrap_or(0),
                vaddr: u64_at(d, o + 16).unwrap_or(0),
                file_size: u64_at(d, o + 32).unwrap_or(0),
                mem_size: u64_at(d, o + 40).unwrap_or(0),
                align: u64_at(d, o + 48).unwrap_or(0),
            }
        })
    }

    /// Loadable segments only.
    pub fn load_segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.segments().filter(|s| s.kind == PT_LOAD && s.mem_size > 0)
    }

    /// Page-aligned virtual range `[start, end)` covered by loadable segments.
    pub fn load_span(&self) -> (u64, u64) {
        let start = self.load_segments().map(|s| s.vaddr).min().unwrap_or(0);
        let end = self.load_segments().map(|s| s.vaddr + s.mem_size).max().unwrap_or(0);
        (crate::align_down(start, crate::PAGE_SIZE), crate::align_up(end, crate::PAGE_SIZE))
    }

    /// The file bytes of a segment (may be shorter than `mem_size`).
    pub fn segment_data(&self, seg: &Segment) -> &'a [u8] {
        &self.data[seg.offset as usize..(seg.offset + seg.file_size) as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal ELF with the given program headers.
    fn build(phdrs: &[[u64; 7]], body_len: usize) -> [u8; 512] {
        let mut d = [0u8; 512];
        d[0..4].copy_from_slice(b"\x7fELF");
        d[4] = 2;
        d[5] = 1;
        d[6] = 1;
        d[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        d[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        d[24..32].copy_from_slice(&0xffff_ffff_8000_0040u64.to_le_bytes());
        d[32..40].copy_from_slice(&64u64.to_le_bytes());
        d[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        d[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());
        for (i, p) in phdrs.iter().enumerate() {
            let o = 64 + i * PHDR_SIZE;
            d[o..o + 4].copy_from_slice(&(p[0] as u32).to_le_bytes());
            d[o + 4..o + 8].copy_from_slice(&(p[1] as u32).to_le_bytes());
            d[o + 8..o + 16].copy_from_slice(&p[2].to_le_bytes());
            d[o + 16..o + 24].copy_from_slice(&p[3].to_le_bytes());
            d[o + 24..o + 32].copy_from_slice(&p[3].to_le_bytes());
            d[o + 32..o + 40].copy_from_slice(&p[4].to_le_bytes());
            d[o + 40..o + 48].copy_from_slice(&p[5].to_le_bytes());
            d[o + 48..o + 56].copy_from_slice(&p[6].to_le_bytes());
        }
        let _ = body_len;
        d
    }

    const BASE: u64 = 0xffff_ffff_8000_0000;

    #[test]
    fn parses_valid_file() {
        let d = build(
            &[
                [PT_LOAD as u64, (PF_R | PF_X) as u64, 0, BASE, 0x100, 0x100, 0x1000],
                [PT_LOAD as u64, (PF_R | PF_W) as u64, 0x100, BASE + 0x1100, 0x40, 0x2000, 0x1000],
                [6, 0, 0, 0, 0, 0, 0],
            ],
            0,
        );
        let elf = Elf::parse(&d).unwrap();
        assert_eq!(elf.entry, BASE + 0x40);
        assert_eq!(elf.load_segments().count(), 2);
        assert_eq!(elf.load_span(), (BASE, BASE + 0x4000));
        let w = elf.load_segments().nth(1).unwrap();
        assert!(w.writable() && !w.executable());
        assert_eq!(elf.segment_data(&w).len(), 0x40);
    }

    #[test]
    fn rejects_bad_files() {
        let ok = [PT_LOAD as u64, 5, 0, BASE, 0x10, 0x10, 0x1000];
        let mut d = build(&[ok], 0);
        d[0] = 0;
        assert_eq!(Elf::parse(&d).unwrap_err(), ElfError::BadMagic);
        assert_eq!(Elf::parse(&build(&[ok], 0)[..40]).unwrap_err(), ElfError::TooShort);
        assert_eq!(
            Elf::parse(&build(&[[PT_LOAD as u64, 5, 500, BASE + 500, 100, 100, 0x1000]], 0)).unwrap_err(),
            ElfError::SegmentOutOfFile
        );
        assert_eq!(
            Elf::parse(&build(&[[PT_LOAD as u64, 5, 0, BASE, 0x20, 0x10, 0x1000]], 0)).unwrap_err(),
            ElfError::SegmentTooLarge
        );
        assert_eq!(
            Elf::parse(&build(&[[PT_LOAD as u64, 5, 0, BASE + 8, 0x10, 0x10, 0x1000]], 0)).unwrap_err(),
            ElfError::Misaligned
        );
        assert_eq!(Elf::parse(&build(&[[6, 0, 0, 0, 0, 0, 0]], 0)).unwrap_err(), ElfError::NoLoadableSegments);
        let mut many = build(&[ok], 0);
        many[56..58].copy_from_slice(&100u16.to_le_bytes());
        assert_eq!(Elf::parse(&many).unwrap_err(), ElfError::BadProgramHeaders);
    }
}
