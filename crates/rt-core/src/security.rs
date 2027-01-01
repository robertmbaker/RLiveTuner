// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! SSM security access (service 0x27) seed/key — port of PyRRhic
//! `comms/security.py`. The algorithm is the 16-round Feistel-style Denso
//! transform. Historical APP material is at ROM 0x61298; the native
//! A2TB000N CAN handler uses 0x63208 (KEYMAT_A2TB000N_CAN), bench verified.
//! The nibble S-box at ROM 0x612B8 is shared by the transform.

/// 32-entry nibble S-box (verified identical to ROM 0x612B8 in A2TB000N)
pub const INDEX_TRANSFORMATION: [u8; 32] = [
    0x5, 0x6, 0x7, 0x1, 0x9, 0xC, 0xD, 0x8, 0xA, 0xD, 0x2, 0xB, 0xF, 0x4, 0x0, 0x3, 0xB, 0x4, 0x6,
    0x0, 0xF, 0x2, 0xD, 0x9, 0x5, 0xC, 0x1, 0xA, 0x3, 0xD, 0xE, 0x8,
];

pub const KEYMAT_A2TB000N_APP: [u16; 16] = [
    0x24B9, 0x9D91, 0xFF0C, 0xB8D5, 0x15BB, 0xF998, 0x8723, 0x9E05, 0x7092, 0xD683, 0xBA03, 0x59E1,
    0x6136, 0x9B9A, 0x9CFB, 0x9DDB,
];

pub const KEYMAT_SH705X_ALT: [u16; 16] = [
    0x78B1, 0x4625, 0x201C, 0x9EA5, 0xAD6B, 0x35F4, 0xFD21, 0x5E71, 0xB046, 0x7F4A, 0x4B75, 0x93F9,
    0x1895, 0x8961, 0x3ECC, 0x862B,
];

/// Native A2TB000N CAN security table at ROM 0x63208. Bench verified with
/// `10 43`, `27 01`, `27 02` and the ECU unlock flag. Keep the historical
/// APP/ALT names above for compatibility; APP is NOT this CAN service's table.
pub const KEYMAT_A2TB000N_CAN: [u16; 16] = KEYMAT_SH705X_ALT;

const U16: u32 = 0xFFFF;
const U32: u32 = 0xFFFFFFFF;

/// Round function: S-box each 5-bit slice of the (v ^ key) halfword
/// windowed across 32 bits (the table is 32 entries, indexed & 0x1F),
/// then rotate-left-by-13 (as (ek>>3)+(ek<<13), u16).
fn f(index: u32) -> u32 {
    let mut ek: u32 = 0;
    for n in 0..4 {
        let nib = (index >> (n * 4)) & 0x1F;
        let t = INDEX_TRANSFORMATION[nib as usize] as u32;
        ek = (ek + (t << (n * 4))) & U32;
    }
    ((ek >> 3) + (ek << 13)) & U16
}

/// Denso ECUs that load a flash kernel over K-Line (SH7055 and SH7058).
/// Found in every stock ROM of that kind and in none of the CAN ones.
pub const KEYMAT_SH705X_KLINE: [u16; 16] = [
    0x53DA, 0x33BC, 0x72EB, 0x437D, 0x7CA3, 0x3382, 0x834F, 0x3608, 0xAFB8, 0x503D, 0xDBA3, 0x9D34,
    0x3563, 0x6B70, 0x6E74, 0x88F0,
];

/// Compute the 4-byte security key for a 4-byte big-endian seed
/// (FastECU/Denso loop, ki = 15..0, explicit u16/u32 truncation).
pub fn calculate_key_from_seed(seed: [u8; 4], keymat: &[u16; 16]) -> [u8; 4] {
    let mut s = u32::from_be_bytes(seed);
    for ki in (0..16).rev() {
        let wtgi = s & U16; // word to generate index (low halfword)
        let wbe = (s >> 16) & U16; // word to be encrypted (high halfword)
        let mut index = (wtgi ^ keymat[ki] as u32) & U16;
        index = (index + (index << 16)) & U32;
        let ek = f(index);
        s = ((ek ^ wbe) + (wtgi << 16)) & U32;
    }
    s = s.rotate_left(16);
    s.to_be_bytes()
}

/// Inverse transform (ki = 0..15). Round-trip self-validation only.
#[cfg(test)]
pub fn calculate_seed_from_key(key: [u8; 4], keymat: &[u16; 16]) -> [u8; 4] {
    let mut s = u32::from_be_bytes(key);
    s = s.rotate_left(16);
    for &k in keymat {
        let new_hi = s >> 16;
        let new_lo = s & U16;
        let mut index = (new_hi ^ k as u32) & U16;
        index = (index + (index << 16)) & U32;
        let ek = f(index);
        let wbe = (ek ^ new_lo) & U16;
        s = (new_hi | (wbe << 16)) & U32;
    }
    s.to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference vectors computed with the PyRRhic Python implementation
    /// (AGPL original) on 2026-10-26 — the Rust port must match exactly.
    #[test]
    fn reference_vectors_a2tb000n() {
        let km = KEYMAT_A2TB000N_APP;
        let cases: [(&str, &str); 4] = [
            ("1337c0de", "3DB11E9F"),
            ("00000000", "3889353E"),
            ("ffffffff", "ED6D5FA1"),
            ("aabbccdd", "EF0C27B0"),
        ];
        for (seed, want) in cases {
            let seed = hex4(seed);
            let got = calculate_key_from_seed(seed, &km);
            assert_eq!(hex(&got), want, "seed {seed:?}");
            assert_eq!(calculate_seed_from_key(got, &km), seed);
        }
    }

    #[test]
    fn reference_vectors_sh705x_alt() {
        let km = KEYMAT_SH705X_ALT;
        let cases: [(&str, &str); 4] = [
            ("1337c0de", "F06277D3"),
            ("00000000", "96712FA4"),
            ("ffffffff", "26E6DB59"),
            ("aabbccdd", "22DEE747"),
        ];
        for (seed, want) in cases {
            let seed = hex4(seed);
            let got = calculate_key_from_seed(seed, &km);
            assert_eq!(hex(&got), want);
            assert_eq!(calculate_seed_from_key(got, &km), seed);
        }
    }

    fn hex4(s: &str) -> [u8; 4] {
        let b = hex_bytes(s);
        [b[0], b[1], b[2], b[3]]
    }
    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    fn hex(b: &[u8; 4]) -> String {
        b.iter().map(|x| format!("{x:02X}")).collect()
    }
}
