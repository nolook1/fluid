// SPDX-License-Identifier: MPL-2.0
//! Just enough ACPI to route interrupts: find the MADT and read the I/O
//! APIC address and the ISA interrupt overrides. Every table read is
//! bounds-checked against the direct map; a malformed table yields `None`.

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

/// Finds and parses the MADT ("APIC" table).
pub fn madt(info: &BootInfo) -> Option<Madt> {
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
        if p.read::<4>(table)? == *b"APIC" {
            return parse_madt(&p, table);
        }
    }
    None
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
