// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Parameter / switch / DTC definitions and runtime values. Mirrors
//! PyRRhic's `common/params.py` model, with the mock-verified wire
//! address map baked in (`defs.rs`).

use crate::dtype::{DType, Formula};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamDef {
    pub name: String,
    /// Wire address: 0x000..0x0FF = P-series base-log byte index;
    /// 0xFF0000+ = full ECU RAM address (4-byte float params).
    pub address: u32,
    pub dtype: DType,
    pub unit: String,
    pub formula: Formula,
    /// Fed by ECU broadcast telemetry (CustomCan mailboxes), not by an
    /// address in the `A8` request plan. Such columns never enter the
    /// request address set and are never wire-decoded — the worker
    /// merges decoded broadcast frames into them directly.
    #[serde(default)]
    pub virtual_src: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchDef {
    pub name: String,
    pub address: u32,
    pub bit: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DtcDef {
    pub identifier: String, // "P0171"
    pub name: String,
    /// status byte for the current driving cycle
    pub temp_addr: u32,
    /// status byte in permanent memory
    pub mem_addr: u32,
    pub bit: u8,
}

/// A defined parameter plus its logging enable flag and last value.
#[derive(Debug, Clone)]
pub struct ParamRuntime {
    pub def: ParamDef,
    pub enabled: bool,
    pub value: f64, // NAN until first decode
}

impl ParamRuntime {
    pub fn new(def: ParamDef, enabled: bool) -> Self {
        Self {
            def,
            enabled,
            value: f64::NAN,
        }
    }

    pub fn byte_len(&self) -> usize {
        self.def.dtype.size()
    }
}

/// Full parameter set: params + switches + DTCs (column order == order
/// in `params`, which defines the SampleFrame layout).
#[derive(Debug, Clone, Default)]
pub struct ParamSet {
    pub params: Vec<ParamRuntime>,
    pub switches: Vec<(SwitchDef, bool)>,
    pub dtcs: Vec<(DtcDef, bool)>,
}

impl ParamSet {
    pub fn names(&self) -> Vec<String> {
        self.params.iter().map(|p| p.def.name.clone()).collect()
    }

    pub fn set_enabled(&mut self, index: usize, on: bool) {
        if let Some(p) = self.params.get_mut(index) {
            p.enabled = on;
        }
    }

    pub fn enable_by_name(&mut self, name: &str, on: bool) -> bool {
        for p in self.params.iter_mut() {
            if p.def.name.eq_ignore_ascii_case(name) {
                p.enabled = on;
                return true;
            }
        }
        false
    }

    /// any enablement change bumps this so the worker re-plans
    pub fn total_enabled(&self) -> usize {
        self.params.iter().filter(|p| p.enabled).count()
    }
}
