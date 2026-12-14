// SPDX-License-Identifier: MPL-2.0
//! Just enough ACPI to route interrupts and find the IOMMU: the MADT (I/O
//! APIC address, ISA interrupt overrides) and the DMAR (VT-d remapping
//! units). Every table read is bounds-checked against the direct map; a
//! malformed table yields `None`.

use boot_abi::BootInfo;

#[derive(Clone, Copy, Debug)]
pub struct Override {
    pub gsi: u32,
    /// MPS INTI flags: polarity in bits 0-1, trigger mode in bits 2-3.
    pub flags: u16,
}

#[derive(Debug)]
pub struct Madt {
    pub ioapic_phys: u64,
    pub ioapic_gsi_base: u32,
    pub overrides: [Option<Override>; 16],
}

struct Phys<'a> {
    info: &'a BootInfo,
}

impl Phys<'_> {
    fn read<const N: usize>(&self, addr: u64) -> Option<[u8; N]> {
        let end = addr.checked_add(N as u64)?;
        if end > self.info.direct_map_size {
            return None;
        }
        let mut out = [0u8; N];
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: in range of the direct map (checked above); ACPI tables
            // live in firmware-reserved RAM that nothing writes.
            *b = unsafe { ((self.info.direct_map_base + addr + i as u64) as *const u8).read_volatile() };
        }
        Some(out)
    }
    fn u8(&self, a: u64) -> Option<u8> {
        self.read::<1>(a).map(|b| b[0])
    }
    fn u16(&self, a: u64) -> Option<u16> {
        self.read::<2>(a).map(u16::from_le_bytes)
    }
    fn u32(&self, a: u64) -> Option<u32> {
        self.read::<4>(a).map(u32::from_le_bytes)
    }
    fn u64(&self, a: u64) -> Option<u64> {
        self.read::<8>(a).map(u64::from_le_bytes)
    }
}

/// Finds an ACPI table by signature through the RSDP and the RSDT/XSDT.
fn find<'a>(info: &'a BootInfo, sig: &[u8; 4]) -> Option<(Phys<'a>, u64)> {
    let p = Phys { info };
    let rsdp = info.acpi_rsdp;
    if rsdp == 0 || p.read::<8>(rsdp)? != *b"RSD PTR " {
        return None;
    }
    let revision = p.u8(rsdp + 15)?;
    let (root, entry_size) = if revision >= 2 { (p.u64(rsdp + 24)?, 8) } else { (p.u32(rsdp + 16)? as u64, 4) };
    let root_len = p.u32(root + 4)? as u64;
    let count = root_len.checked_sub(36)? / entry_size;
    for i in 0..count.min(64) {
        let at = root + 36 + i * entry_size;
        let table = if entry_size == 8 { p.u64(at)? } else { p.u32(at)? as u64 };
        if p.read::<4>(table)? == *sig {
            return Some((p, table));
        }
    }
    None
}

/// The signatures of the tables the firmware lists (up to 64), for the
/// boot log's hardware report.
pub fn signatures(info: &BootInfo) -> ([[u8; 4]; 64], usize) {
    let mut out = [[0u8; 4]; 64];
    let mut n = 0;
    let p = Phys { info };
    let rsdp = info.acpi_rsdp;
    let mut walk = || -> Option<()> {
        if rsdp == 0 || p.read::<8>(rsdp)? != *b"RSD PTR " {
            return None;
        }
        let (root, entry_size) =
            if p.u8(rsdp + 15)? >= 2 { (p.u64(rsdp + 24)?, 8) } else { (p.u32(rsdp + 16)? as u64, 4) };
        let count = (p.u32(root + 4)? as u64).checked_sub(36)? / entry_size;
        for i in 0..count.min(64) {
            let at = root + 36 + i * entry_size;
            let table = if entry_size == 8 { p.u64(at)? } else { p.u32(at)? as u64 };
            out[n] = p.read::<4>(table)?;
            n += 1;
        }
        Some(())
    };
    let _ = walk();
    (out, n)
}

/// Finds and parses the MADT ("APIC" table).
pub fn madt(info: &BootInfo) -> Option<Madt> {
    let (p, table) = find(info, b"APIC")?;
    parse_madt(&p, table)
}

/// The VT-d remapping unit this substrate uses: the first DRHD on PCI
/// segment 0, preferring one with INCLUDE_PCI_ALL. A unit without that
/// flag covers only the devices in its scope; endpoints directly on the
/// scope's start bus are recorded (paths through bridges are not followed
/// yet, so such devices cannot be bound).
#[derive(Debug, Clone, Copy)]
pub struct Dmar {
    pub register_base: u64,
    pub units: u32,
    pub include_all: bool,
    /// Covered devices as bus << 8 | dev << 3 | func.
    pub endpoints: [u16; 32],
    pub endpoint_count: usize,
    /// Reserved memory regions (RMRR) the firmware asks to keep mapped
    /// for some devices; not honoured yet.
    pub rmrrs: u32,
}

impl Dmar {
    pub fn covers(&self, bdf: u16) -> bool {
        self.include_all || self.endpoints[..self.endpoint_count].contains(&bdf)
    }
}

pub fn dmar(info: &BootInfo) -> Option<Dmar> {
    let (p, table) = find(info, b"DMAR")?;
    let len = p.u32(table + 4)? as u64;
    let mut chosen: Option<Dmar> = None;
    let (mut units, mut rmrrs) = (0, 0);
    let mut at = table + 48;
    while at + 4 <= table + len {
        let (kind, slen) = (p.u16(at)?, p.u16(at + 2)? as u64);
        if slen < 4 {
            return None;
        }
        if kind == 1 {
            rmrrs += 1;
        }
        if kind == 0 {
            units += 1;
            let (flags, segment) = (p.u8(at + 4)?, p.u16(at + 6)?);
            let better = chosen.is_none_or(|c| !c.include_all && flags & 1 != 0);
            if segment == 0 && better {
                let mut d = Dmar {
                    register_base: p.u64(at + 8)?,
                    units: 0,
                    include_all: flags & 1 != 0,
                    endpoints: [0; 32],
                    endpoint_count: 0,
                    rmrrs: 0,
                };
                let mut sc = at + 16;
                while sc + 6 <= at + slen {
                    let (stype, slen2) = (p.u8(sc)?, p.u8(sc + 1)? as u64);
                    if slen2 < 6 {
                        break;
                    }
                    // Endpoint with a one-element path: start bus, dev, func.
                    if stype == 1 && slen2 == 8 && d.endpoint_count < d.endpoints.len() {
                        let (bus, dev, func) = (p.u8(sc + 5)?, p.u8(sc + 6)?, p.u8(sc + 7)?);
                        d.endpoints[d.endpoint_count] = u16::from(bus) << 8 | u16::from(dev) << 3 | u16::from(func);
                        d.endpoint_count += 1;
                    }
                    sc += slen2;
                }
                chosen = Some(d);
            }
        }
        at += slen;
    }
    chosen.map(|d| Dmar { units, rmrrs, ..d })
}

fn parse_madt(p: &Phys, table: u64) -> Option<Madt> {
    let len = p.u32(table + 4)? as u64;
    let mut m = Madt { ioapic_phys: 0, ioapic_gsi_base: 0, overrides: [None; 16] };
    let mut at = table + 44;
    while at + 2 <= table + len {
        let (kind, elen) = (p.u8(at)?, p.u8(at + 1)? as u64);
        if elen < 2 {
            return None;
        }
        match kind {
            1 if m.ioapic_phys == 0 => {
                m.ioapic_phys = p.u32(at + 4)? as u64;
                m.ioapic_gsi_base = p.u32(at + 8)?;
            }
            2 => {
                let source = p.u8(at + 3)?;
                if let Some(slot) = m.overrides.get_mut(source as usize) {
                    *slot = Some(Override { gsi: p.u32(at + 4)?, flags: p.u16(at + 8)? });
                }
            }
            _ => {}
        }
        at += elen;
    }
    (m.ioapic_phys != 0).then_some(m)
}
