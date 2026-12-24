// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Log query planning + response decoding. Port of PyRRhic's
//! `comms/translator.py` responsibilities for the A8-read path:
//! turn the enabled param/switch/DTC set into an ordered address list,
//! then decode the `E8`-response bytes back into columns.

use std::collections::HashMap;

use crate::dtype::{Formula, decode};
use crate::params::{ParamDef, ParamRuntime, ParamSet};
use crate::snapshot::{ExtraStatus, SampleFrame};

/// Most addresses in one A8 request. The bench A2TB000N answers at most 68
/// bytes, and refuses a request for 102.
pub const MAX_REQUEST_ADDRS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct LogPlan {
    /// deduped, ascending wire addresses for the A8 request
    pub addrs: Vec<u32>,
    /// end index in `addrs` of each request; no value is split between two
    request_ends: Vec<usize>,
    /// per param: response byte positions (index into response data)
    /// for each of the param's bytes, in address order
    pub columns: Vec<Vec<usize>>,
    /// response position of each switch status byte
    pub switch_positions: Vec<usize>,
    /// response position of each DTC temp-status byte
    pub dtc_positions: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct DecodeOutcome {
    pub frame: SampleFrame,
    pub dtc_events: Vec<(String, bool)>, // (identifier, now-active)
}

pub struct Translator {
    pub set: ParamSet,
    plan: LogPlan,
    auxiliary_address: Option<u32>,
    /// columns that reach us without polling right now, ascending
    delivered: Vec<usize>,
    /// live DTC/switch state, kept separate from the enable flags
    dtc_active: Vec<bool>,
    switch_state: Vec<bool>,
}

impl Translator {
    pub fn new(set: ParamSet) -> Self {
        let plan = Self::build_plan(&set, None, &[]);
        let dtc_active = vec![false; set.dtcs.len()];
        let switch_state = vec![false; set.switches.len()];
        Self {
            set,
            plan,
            auxiliary_address: None,
            delivered: Vec::new(),
            dtc_active,
            switch_state,
        }
    }

    /// Rebuild the plan; returns true if the address set changed (the
    /// worker then stages a query re-config between cycles).
    pub fn replan(&mut self) -> bool {
        let new = Self::build_plan(&self.set, self.auxiliary_address, &self.delivered);
        if new.addrs != self.plan.addrs {
            self.plan = new;
            true
        } else {
            self.plan = new; // column maps may still shift
            false
        }
    }

    pub fn request_addrs(&self) -> &[u32] {
        &self.plan.addrs
    }

    /// The addresses as requests the ECU can answer, in order. Decode their
    /// joined responses together.
    pub fn requests(&self) -> impl Iterator<Item = &[u32]> {
        let mut start = 0;
        self.plan.request_ends.iter().map(move |&end| {
            let request = &self.plan.addrs[start..end];
            start = end;
            request
        })
    }

    /// Leave these columns out of the poll while Push supplies them.
    pub fn set_delivered(&mut self, mut columns: Vec<usize>) {
        columns.sort_unstable();
        if self.delivered != columns {
            self.delivered = columns;
            self.replan();
        }
    }

    /// True when the current poll leaves this column out.
    pub fn is_delivered(&self, column: usize) -> bool {
        self.delivered.binary_search(&column).is_ok()
    }

    pub fn set_auxiliary_address(&mut self, address: Option<u32>) {
        if self.auxiliary_address != address {
            self.auxiliary_address = address;
            self.replan();
        }
    }

    /// Toggle one param by name; returns false if unknown. Caller
    /// follows with `replan()` at the next cycle boundary.
    pub fn set_param_enabled(&mut self, name: &str, enabled: bool) -> bool {
        match self.set.params.iter_mut().find(|p| p.def.name == name) {
            Some(p) => {
                p.enabled = enabled;
                true
            }
            None => false,
        }
    }

    /// Append a broadcast-fed virtual column (name/unit owned by the
    /// broadcast layout). Returns its column index. The address and
    /// dtype are placeholders: virtual columns never enter the request
    /// plan and are never wire-decoded — the worker merges decoded
    /// broadcast frames into them directly.
    pub fn add_broadcast_param(&mut self, name: &str, unit: &str) -> usize {
        self.set.params.push(ParamRuntime::new(
            ParamDef {
                name: name.into(),
                address: 0,
                dtype: crate::dtype::DType::F32,
                unit: unit.into(),
                formula: Formula::IDENTITY,
                virtual_src: true,
            },
            true,
        ));
        self.set.params.len() - 1
    }

    /// Column index of a param by name (case-insensitive), if present.
    pub fn column_of(&self, name: &str) -> Option<usize> {
        self.set
            .params
            .iter()
            .position(|p| p.def.name.eq_ignore_ascii_case(name))
    }

    fn build_plan(set: &ParamSet, auxiliary_address: Option<u32>, delivered: &[usize]) -> LogPlan {
        let mut addr_set: Vec<u32> = auxiliary_address.into_iter().collect();
        let mut spans = Vec::new();
        for (i, p) in set.params.iter().enumerate() {
            // broadcast-fed virtual columns have no wire address: they
            // must never appear in the A8 request plan
            // A value past the last address cannot be read either.
            if !p.enabled
                || p.def.virtual_src
                || delivered.binary_search(&i).is_ok()
                || last_byte(&p.def).is_none()
            {
                continue;
            }
            spans.push((p.def.address, p.def.dtype.size()));
            for i in 0..p.def.dtype.size() as u32 {
                addr_set.push(p.def.address + i);
            }
        }
        for (sw, on) in &set.switches {
            if *on {
                addr_set.push(sw.address);
            }
        }
        for (d, on) in &set.dtcs {
            if *on {
                addr_set.push(d.temp_addr);
            }
        }
        addr_set.sort_unstable();
        addr_set.dedup();
        let pos: HashMap<u32, usize> = addr_set
            .iter()
            .copied()
            .enumerate()
            .map(|(i, a)| (a, i))
            .collect();

        // true where a value continues from the address before
        let mut joined = vec![false; addr_set.len()];
        for (address, size) in spans {
            let first = pos[&address];
            joined[first + 1..first + size].fill(true);
        }
        let mut request_ends = Vec::new();
        let mut start = 0;
        while start < addr_set.len() {
            let limit = (start + MAX_REQUEST_ADDRS).min(addr_set.len());
            let end = if limit == addr_set.len() {
                limit
            } else {
                // Overlapping definitions longer than a request still get cut.
                (start + 1..=limit)
                    .rev()
                    .find(|&i| !joined[i])
                    .unwrap_or(limit)
            };
            request_ends.push(end);
            start = end;
        }

        let columns = set
            .params
            .iter()
            .map(|p| {
                if p.def.virtual_src || last_byte(&p.def).is_none() {
                    return Vec::new();
                }
                (0..p.def.dtype.size() as u32)
                    .filter_map(|i| pos.get(&(p.def.address + i)).copied())
                    .collect()
            })
            .collect();
        let switch_positions = set
            .switches
            .iter()
            .map(|(s, _)| *pos.get(&s.address).unwrap_or(&usize::MAX))
            .collect();
        let dtc_positions = set
            .dtcs
            .iter()
            .map(|(d, _)| *pos.get(&d.temp_addr).unwrap_or(&usize::MAX))
            .collect();

        LogPlan {
            addrs: addr_set,
            request_ends,
            columns,
            switch_positions,
            dtc_positions,
        }
    }

    /// Decode one `E8` response payload (bytes only, service stripped).
    /// Returns None on length mismatch (worker re-requests next cycle).
    pub fn decode(&mut self, resp: &[u8], t_micros: i64) -> Option<DecodeOutcome> {
        if resp.len() < self.plan.addrs.len() {
            return None;
        }
        let n = self.set.params.len();
        let mut values = vec![f64::NAN; n];
        for (i, col) in self.plan.columns.iter().enumerate() {
            let p = &self.set.params[i];
            if !p.enabled || col.is_empty() || col.len() != p.def.dtype.size() {
                continue;
            }
            let bytes: Vec<u8> = col.iter().map(|&pos| resp[pos]).collect();
            if let Some(raw) = decode(p.def.dtype, &bytes) {
                let v = p.def.formula.apply(raw);
                values[i] = v;
                p_set(&mut self.set, i, v);
            }
        }

        // DTC transitions
        let mut dtc_events = Vec::new();
        for (i, &pos) in self.plan.dtc_positions.iter().enumerate() {
            if pos == usize::MAX {
                continue;
            }
            let bit = self.set.dtcs[i].0.bit;
            let active = (resp[pos] >> bit) & 1 == 1;
            if self.dtc_active[i] != active {
                self.dtc_active[i] = active;
                dtc_events.push((self.set.dtcs[i].0.identifier.clone(), active));
            }
        }

        // switch states (no events; snapshot carries them)
        for (i, &pos) in self.plan.switch_positions.iter().enumerate() {
            if pos != usize::MAX {
                self.switch_state[i] = (resp[pos] >> self.set.switches[i].0.bit) & 1 == 1;
            }
        }

        Some(DecodeOutcome {
            frame: SampleFrame {
                t_micros,
                values: values.into_boxed_slice(),
            },
            dtc_events,
        })
    }

    pub fn extra_status(&self) -> ExtraStatus {
        ExtraStatus {
            dtc_active: self
                .set
                .dtcs
                .iter()
                .zip(self.dtc_active.iter())
                .filter(|(_, st)| **st)
                .map(|((d, _), _)| d.identifier.clone())
                .collect(),
            switches: self
                .set
                .switches
                .iter()
                .zip(self.switch_state.iter())
                .map(|((s, _), st)| (s.name.clone(), *st))
                .collect(),
        }
    }
}

fn p_set(set: &mut ParamSet, i: usize, v: f64) {
    set.params[i].value = v;
}

/// The address of a value's last byte, if there is one.
fn last_byte(p: &ParamDef) -> Option<u32> {
    p.address.checked_add(p.dtype.size() as u32 - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defs::*;

    #[test]
    fn a_value_past_the_last_address_is_not_requested() {
        let mut set = lit_set();
        let before = Translator::new(set.clone()).request_addrs().len();
        let mut bad = set.params[0].clone();
        bad.def.address = u32::MAX;
        bad.def.dtype = crate::dtype::DType::F32;
        set.params.push(bad);
        let mut t = Translator::new(set);
        assert_eq!(t.request_addrs().len(), before);
        let out = t.decode(&synth_resp(&t, &|_| 1), 0).expect("decode");
        assert!(out.frame.values.last().unwrap().is_nan());
    }

    fn synth_resp(t: &Translator, fill: &dyn Fn(u32) -> u8) -> Vec<u8> {
        t.request_addrs().iter().map(|&a| fill(a)).collect()
    }

    /// builtin set with every param lit: Translator tests opt in
    /// explicitly now that the product default is off
    fn lit_set() -> ParamSet {
        let mut s = builtin_param_set();
        s.params.iter_mut().for_each(|p| p.enabled = true);
        s
    }

    /// broadcast-fed virtual columns get decoded columns but must never
    /// enter the A8 request plan — they have no wire address
    #[test]
    fn virtual_broadcast_params_stay_out_of_the_request_plan() {
        let mut tr = Translator::new(lit_set());
        let before = tr.request_addrs().to_vec();
        let idx = tr.add_broadcast_param("BC Coolant Temp", "");
        tr.replan();
        assert_eq!(
            tr.request_addrs(),
            before.as_slice(),
            "virtual addr must not be requested"
        );
        assert!(tr.set.params[idx].def.virtual_src);
        // decode still yields a value slot (NaN placeholder) for it
        let resp: Vec<u8> = before.iter().map(|&a| (a % 251) as u8).collect();
        let out = tr.decode(&resp, 0).expect("decode");
        assert_eq!(out.frame.values.len(), tr.set.params.len());
        assert!(
            out.frame.values[idx].is_nan(),
            "virtual column decodes as no-data"
        );
    }

    #[test]
    fn requests_stay_small_whole_and_skip_delivered_columns() {
        let mut set = lit_set();
        let proto = set.params[0].clone();
        set.dtcs.clear();
        set.switches.clear();
        // 60 adjacent 4-byte values after one byte, so 64 falls inside a value
        set.params = (0..61u32)
            .map(|i| {
                let mut p = proto.clone();
                p.def.name = format!("V{i}");
                p.def.dtype = if i == 0 {
                    crate::dtype::DType::U8
                } else {
                    crate::dtype::DType::F32
                };
                p.def.address = if i == 0 { 99 } else { 96 + 4 * i };
                p
            })
            .collect();
        let mut tr = Translator::new(set);
        let requests: Vec<_> = tr.requests().map(<[u32]>::to_vec).collect();
        assert_eq!(requests.concat(), tr.request_addrs());
        assert_eq!(requests.len(), 4);
        for r in &requests {
            assert!(r.len() <= MAX_REQUEST_ADDRS);
            assert!(r[0] == 99 || r[0] % 4 == 0, "value split at {}", r[0]);
        }
        tr.set_delivered((1..61).rev().collect());
        assert_eq!(tr.request_addrs(), [99]);
        let out = tr.decode(&[7], 0).unwrap();
        assert!(out.frame.values[0].is_finite() && out.frame.values[1].is_nan());
        tr.set_delivered((0..61).collect());
        assert_eq!(tr.requests().count(), 0);
        tr.set_delivered(Vec::new());
        assert_eq!(tr.request_addrs().len(), 241);
    }

    #[test]
    fn plan_covers_multibyte_and_dedups() {
        let mut tr = Translator::new(lit_set());
        let addrs = tr.request_addrs().to_vec();
        // RPM spans 14,15; IAM float spans 4 consecutive bytes
        assert!(addrs.contains(&P_RPM) && addrs.contains(&(P_RPM + 1)));
        assert!(addrs.contains(&E_IAM) && addrs.contains(&(E_IAM + 3)));
        // demo DTC/switch byte included exactly once
        assert_eq!(addrs.iter().filter(|&&a| a == 0x54).count(), 1);
        // strictly ascending + deduped
        assert!(addrs.windows(2).all(|w| w[0] < w[1]));
        // disabling a param shrinks the plan and replan reports the change
        tr.set.enable_by_name("IAM", false);
        assert!(tr.replan());
        assert!(!tr.request_addrs().contains(&E_IAM));
    }

    #[test]
    fn decode_u16_and_float_columns() {
        let mut tr = Translator::new(lit_set());
        // response generator mirrors the mock ECU encodings
        let resp = synth_resp(&tr, &|a| {
            if a == P_RPM {
                0x10 // rpm*4 = 0x1034 -> 4148/4 = 1037 rpm
            } else if a == P_RPM + 1 {
                0x34
            } else if a == P_CLT {
                133 // 93 C
            } else if (E_IAM..=E_IAM + 3).contains(&a) {
                1.0f32.to_be_bytes()[(a - E_IAM) as usize]
            } else {
                0
            }
        });
        let out = tr.decode(&resp, 1_000).expect("decoded");
        let idx = |name: &str| {
            tr.set
                .params
                .iter()
                .position(|p| p.def.name == name)
                .unwrap()
        };
        assert_eq!(out.frame.values[idx("RPM")], 1037.0);
        assert_eq!(out.frame.values[idx("CLT")], 93.0);
        assert_eq!(out.frame.values[idx("IAM")], 1.0);
    }

    #[test]
    fn dtc_transition_events() {
        let mut tr = Translator::new(lit_set());
        let clean = synth_resp(&tr, &|_| 0);
        let out = tr.decode(&clean, 0).unwrap();
        assert!(out.dtc_events.is_empty());
        // P0171 bit0 of 0x54 goes active
        let faulted = synth_resp(&tr, &|a| if a == 0x54 { 0b0000_0001 } else { 0 });
        let out = tr.decode(&faulted, 1).unwrap();
        assert_eq!(out.dtc_events, vec![("P0171".to_string(), true)]);
        assert_eq!(tr.extra_status().dtc_active, vec!["P0171".to_string()]);
        // and clears
        let out = tr.decode(&clean, 2).unwrap();
        assert_eq!(out.dtc_events, vec![("P0171".to_string(), false)]);
    }

    #[test]
    fn short_response_rejected() {
        let mut tr = Translator::new(lit_set());
        assert!(tr.decode(&[0; 3], 0).is_none());
    }
}
