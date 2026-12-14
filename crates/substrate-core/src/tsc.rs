// SPDX-License-Identifier: MPL-2.0
//! The time-stamp counter's frequency from what CPUID reports, so the
//! substrate can calibrate its timer without the legacy PIT (which a
//! laptop may not have, or may gate off).

/// What CPUID says, read by the substrate.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpuid {
    /// Highest standard leaf (leaf 0, `eax`).
    pub max_leaf: u32,
    /// Leaf 0x15: denominator, numerator, crystal Hz (`eax`, `ebx`, `ecx`).
    pub leaf15: (u32, u32, u32),
    /// Leaf 1 `eax`: family, model, stepping.
    pub signature: u32,
    /// Leaf 0x16 `eax`: base frequency in MHz.
    pub base_mhz: u32,
}

/// Where a frequency came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Leaf 0x15: crystal × ratio (exact).
    Crystal,
    /// Leaf 0x16: the base frequency (what the TSC runs at on Intel CPUs
    /// with an invariant TSC, to within its rounding to 1 MHz).
    Base,
}

/// The TSC frequency in kHz, if CPUID gives enough to know it.
pub fn khz(c: &Cpuid) -> Option<(u64, Source)> {
    if c.max_leaf >= 0x15 {
        let (den, num, crystal) = (u64::from(c.leaf15.0), u64::from(c.leaf15.1), u64::from(c.leaf15.2));
        let family = c.signature >> 8 & 0xf;
        let model = (c.signature >> 4 & 0xf) | (c.signature >> 12 & 0xf0);
        // Skylake and Kaby Lake clients report the ratio but not the
        // crystal, which is 24 MHz (Intel SDM vol. 3, "Determining the
        // Processor Base Frequency").
        let crystal = match crystal {
            0 if family == 6 && matches!(model, 0x4e | 0x5e | 0x8e | 0x9e | 0xa5 | 0xa6) => 24_000_000,
            x => x,
        };
        if den != 0 && num != 0 && crystal != 0 {
            return Some((crystal * num / den / 1000, Source::Crystal));
        }
    }
    if c.max_leaf >= 0x16 && c.base_mhz & 0xffff != 0 {
        return Some((u64::from(c.base_mhz & 0xffff) * 1000, Source::Base));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Kaby Lake laptop CPU (family 6, model 0x8e), as in a 2017
    /// MacBook Pro: ratio 192/2 of the unreported 24 MHz crystal.
    #[test]
    fn kaby_lake_uses_the_24_mhz_crystal() {
        let c = Cpuid { max_leaf: 0x16, leaf15: (2, 192, 0), signature: 0x806e9, base_mhz: 2300 };
        assert_eq!(khz(&c), Some((2_304_000, Source::Crystal)));
    }

    #[test]
    fn falls_back_to_the_base_frequency_then_to_nothing() {
        let c = Cpuid { max_leaf: 0x16, leaf15: (2, 192, 0), signature: 0x306c3, base_mhz: 3400 };
        assert_eq!(khz(&c), Some((3_400_000, Source::Base)));
        assert_eq!(khz(&Cpuid { max_leaf: 0xd, ..c }), None);
    }

    #[test]
    fn reported_crystal_is_used_as_is() {
        let c = Cpuid { max_leaf: 0x15, leaf15: (2, 176, 19_200_000), signature: 0x506c9, base_mhz: 0 };
        assert_eq!(khz(&c), Some((1_689_600, Source::Crystal)));
    }
}
