//! Which ROM an ECU runs: its internal ID, and the checksum that tells two
//! revisions with the same ID apart.

use crate::snapshot::RamTuneSnapshot;

/// A2TB000N quad checksum rule (verified against the accepted bench
/// backup `a2tb000n-bench-20261203d.ecu-flash.bin` and MerpMod build
/// output): the u32 BE at 0xFFB88 must equal
/// `0x5AA5A55A − sum32BE(bytes 0x2000..=0xFFAF7)`.
pub const A2TB_CHECKSUM_STORE: usize = 0x000F_FB88;
pub const A2TB_CHECKSUM_SUM_START: usize = 0x2000;
pub const A2TB_CHECKSUM_SUM_END: usize = 0x000F_FAF8; // exclusive
pub const A2TB_CHECKSUM_MAGIC: u32 = 0x5AA5_A55A;

fn word(image: &[u8], at: usize) -> Option<u32> {
    let bytes = image.get(at..at + 4)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// Returns (ok, stored, required). A write of an image whose quad
/// checksum does not close is refused (SPEC §14.3): the ECU application
/// itself rejects a bad-checksum cal, so writing one would brick the
/// running map until reflash.
pub fn a2tb_quad_checksum(image: &[u8]) -> Option<(bool, u32, u32)> {
    let stored = word(image, A2TB_CHECKSUM_STORE)?;
    let sum = image[A2TB_CHECKSUM_SUM_START..A2TB_CHECKSUM_SUM_END]
        .as_chunks()
        .0
        .iter()
        .fold(0u32, |sum, b| sum.wrapping_add(u32::from_be_bytes(*b)));
    let required = A2TB_CHECKSUM_MAGIC.wrapping_sub(sum);
    Some((stored == required, stored, required))
}

/// The checksum an ECU holds after this image is written to it. Not the one
/// in the image: files that were edited but never flashed keep an old value,
/// and a write corrects it. `None` unless the image has the known record at
/// 0xFFB80 (sum start and inclusive end, then the checksum).
pub fn flashed_checksum(image: &[u8]) -> Option<u32> {
    let known = word(image, A2TB_CHECKSUM_STORE - 8)? as usize == A2TB_CHECKSUM_SUM_START
        && word(image, A2TB_CHECKSUM_STORE - 4)? as usize == A2TB_CHECKSUM_SUM_END - 1;
    known
        .then(|| a2tb_quad_checksum(image))?
        .map(|(_, _, required)| required)
}

/// What an ECU must hold to count as running a ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomIdentity {
    /// internal ID: 24-bit ECU address and bytes
    pub id: (u32, Vec<u8>),
    /// accepted values of the ECU's checksum; empty if this kind of ROM has
    /// no known one, and then the ID alone decides
    pub checksums: Vec<u32>,
}

impl RomIdentity {
    /// Whether the ECU that `rt` was read from is known to run this ROM.
    pub fn runs_on(&self, rt: &RamTuneSnapshot) -> bool {
        rt.rom_id.as_ref() == Some(&self.id) && self.accepts(rt.rom_checksum)
    }

    /// The checksum of an ECU that has this ROM's ID but another revision.
    pub fn other_revision(&self, rt: &RamTuneSnapshot) -> Option<u32> {
        let same_id = rt.rom_id.as_ref() == Some(&self.id);
        rt.rom_checksum
            .filter(|_| same_id && !self.accepts(rt.rom_checksum))
    }

    pub fn accepts(&self, checksum: Option<u32>) -> bool {
        self.checksums.is_empty() || checksum.is_some_and(|c| self.checksums.contains(&c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flashed_checksum_is_computed_and_needs_the_known_record() {
        let mut image = vec![0u8; 0x10_0000];
        image[0x3000..0x3004].copy_from_slice(&5u32.to_be_bytes());
        assert_eq!(flashed_checksum(&image), None);
        image[0xFFB80..0xFFB84].copy_from_slice(&0x2000u32.to_be_bytes());
        image[0xFFB84..0xFFB88].copy_from_slice(&0xF_FAF7u32.to_be_bytes());
        // an old stored value does not count
        image[0xFFB88..0xFFB8C].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(flashed_checksum(&image), Some(A2TB_CHECKSUM_MAGIC - 5));
        assert_eq!(flashed_checksum(&image[..0xFFB88]), None);
    }

    #[test]
    fn same_id_with_another_checksum_is_another_revision() {
        let mut rom = RomIdentity {
            id: (0x2000, b"A2TBAM16".to_vec()),
            checksums: vec![1, 2],
        };
        let ecu = |checksum| RamTuneSnapshot {
            rom_id: Some((0x2000, b"A2TBAM16".to_vec())),
            rom_checksum: checksum,
            ..Default::default()
        };
        assert!(rom.runs_on(&ecu(Some(2))));
        assert!(!rom.runs_on(&ecu(Some(3))) && !rom.runs_on(&ecu(None)));
        assert_eq!(rom.other_revision(&ecu(Some(3))), Some(3));
        assert_eq!(rom.other_revision(&ecu(Some(2))), None);
        assert_eq!(rom.other_revision(&RamTuneSnapshot::default()), None);
        rom.checksums.clear();
        assert!(rom.runs_on(&ecu(None)));
        rom.id.0 = 0x2004;
        assert!(!rom.runs_on(&ecu(None)));
        assert_eq!(rom.other_revision(&ecu(Some(3))), None);
    }
}
