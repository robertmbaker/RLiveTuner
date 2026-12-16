// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Wire data types and decoding. All multi-byte ECU values are
//! big-endian (SH7058). Port of PyRRhic `enums.DataType` +
//! `_dtype_size_map`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DType {
    /// single-bit extraction (switches/DTCs); bit index 0..7
    Bit(u8),
    U8,
    U16,
    U32,
    I8,
    I16,
    I32,
    F32,
}

impl DType {
    pub fn size(&self) -> usize {
        match self {
            DType::Bit(_) => 1,
            DType::U8 | DType::I8 => 1,
            DType::U16 | DType::I16 => 2,
            DType::U32 | DType::I32 | DType::F32 => 4,
        }
    }

    pub fn is_bit(&self) -> bool {
        matches!(self, DType::Bit(_))
    }
}

/// Linear scaling formula (x*scale + offset). RomRaider formula strings
/// are an M2 import concern; the built-in parameter set maps onto this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Formula {
    pub scale: f64,
    pub offset: f64,
    /// Full RomRaider-style conversion expression ("x/200", "x*100/255",
    /// "x*256/1000"...) when the linear scale/offset pair cannot express
    /// it. Evaluated with the same engine the map converter uses
    /// (maps::eval_formula). Some("x") is the identity.
    #[serde(default)]
    pub expr: Option<String>,
}

impl Formula {
    pub const IDENTITY: Formula = Formula {
        scale: 1.0,
        offset: 0.0,
        expr: None,
    };

    /// linear fast path (no allocation)
    pub fn linear(scale: f64, offset: f64) -> Formula {
        Formula {
            scale,
            offset,
            expr: None,
        }
    }

    pub fn apply(&self, raw: f64) -> f64 {
        match &self.expr {
            Some(e) if e != "x" => crate::maps::eval_formula(e, raw).unwrap_or(raw),
            _ => raw * self.scale + self.offset,
        }
    }
}

/// Decode `bytes` (big-endian, exactly `dtype.size()` long unless Bit)
/// into an f64 carrier; Bit extracts the indexed bit from byte 0.
pub fn decode(dtype: DType, bytes: &[u8]) -> Option<f64> {
    match dtype {
        DType::Bit(bit) => {
            let b = *bytes.first()?;
            Some(((b >> bit) & 1) as f64)
        }
        DType::U8 => Some(*bytes.first()? as u8 as f64),
        DType::U16 => Some(u16::from_be_bytes(bytes.try_into().ok()?) as f64),
        DType::U32 => Some(u32::from_be_bytes(bytes.try_into().ok()?) as f64),
        DType::I8 => Some(*bytes.first()? as i8 as f64),
        DType::I16 => Some(i16::from_be_bytes(bytes.try_into().ok()?) as f64),
        DType::I32 => Some(i32::from_be_bytes(bytes.try_into().ok()?) as f64),
        DType::F32 => Some(f32::from_be_bytes(bytes.try_into().ok()?) as f64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_big_endian() {
        // RPM raw = rpm*4, uint16 BE (matches mock ECU encoding)
        assert_eq!(decode(DType::U16, &[0x0D, 0x2C]), Some(3372.0));
        assert_eq!(decode(DType::I16, &[0xFF, 0x9C]), Some(-100.0));
        // 4-byte big-endian float, as the mock ECU packs RAM floats
        assert_eq!(decode(DType::F32, &[0x42, 0x2C, 0x00, 0x00]), Some(43.0));
        assert_eq!(decode(DType::Bit(3), &[0b0000_1000]), Some(1.0));
        assert_eq!(decode(DType::Bit(3), &[0b0000_0100]), Some(0.0));
        assert_eq!(decode(DType::U8, &[]), None);
    }

    #[test]
    fn formula_scaling() {
        // CLT: raw = degC + 40  =>  x*1 - 40
        let f = Formula {
            scale: 1.0,
            offset: -40.0,
            expr: None,
        };
        assert_eq!(f.apply(133.0), 93.0);
        // VOLTS: raw = V * 12.5
        let f = Formula {
            scale: 1.0 / 12.5,
            offset: 0.0,
            expr: None,
        };
        assert!((f.apply(170.0) - 13.6).abs() < 1e-9);
    }
}
