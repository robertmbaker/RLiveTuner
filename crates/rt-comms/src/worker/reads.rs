// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! One-shot bounded ECU reads: RAM blocks, flash spans and trouble codes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use rt_core::defs::builtin_param_set;
use rt_core::error::{Error, Result};
use rt_core::loggerdef::LoggerDef;
use rt_core::snapshot::WorkerStatus;
use rt_core::tunestore::{DtcFrame, StoredScan};

use super::{FLASH_COMPARE_END, FLASH_COMPARE_MAX_BYTES, ram_snapshot_wire_address};
use crate::diagnostics::{Operation, Report};
use crate::ssm_can::SsmCan;

pub(super) fn read_ram_block(
    client: &mut SsmCan,
    address: u32,
    length: usize,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let address = ram_snapshot_wire_address(address, length).ok_or_else(|| {
        Error::Other("RAM snapshot span must be within A2TB000N RAM (1–64 bytes)".into())
    })?;
    let mut bytes = Vec::with_capacity(length);
    for offset in (0..length).step_by(15) {
        if Instant::now() >= deadline {
            return Err(Error::Other("RAM snapshot deadline expired".into()));
        }
        let start = address + offset as u32;
        let count = (length - offset).min(15);
        let addrs: Vec<_> = (start..start + count as u32).collect();
        let chunk = client.read_addresses_raw(&addrs)?;
        if chunk.len() != count {
            return Err(Error::BadResponse(format!(
                "RAM A8 reply at {start:#x}: expected {count} bytes, got {}",
                chunk.len()
            )));
        }
        bytes.extend(chunk);
    }
    if Instant::now() >= deadline {
        return Err(Error::Other("RAM snapshot deadline expired".into()));
    }
    Ok(bytes)
}

pub(super) fn read_flash_spans(
    client: &mut SsmCan,
    (id_address, expected): (u32, Vec<u8>),
    spans: Vec<(u32, usize)>,
    deadline: Instant,
) -> Result<Vec<Vec<u8>>> {
    let in_flash = |addr: u32, len: usize| {
        len != 0
            && len <= FLASH_COMPARE_MAX_BYTES
            && addr
                .checked_add(len as u32)
                .is_some_and(|end| end <= FLASH_COMPARE_END)
    };
    if !(1..=56).contains(&expected.len())
        || !in_flash(id_address, expected.len())
        || spans.is_empty()
        || spans.len() > 3
        || spans.iter().any(|&(addr, len)| !in_flash(addr, len))
        || spans.iter().map(|&(_, len)| len).sum::<usize>() > FLASH_COMPARE_MAX_BYTES
    {
        return Err(Error::Other(
            "flash comparison spans outside bounded low flash range".into(),
        ));
    }
    let mut read = |addr: u32, len: usize| {
        let mut bytes = Vec::with_capacity(len);
        // Conservative app-mode CAN ceiling; never treat a partial reply as a match.
        for offset in (0..len).step_by(56) {
            if Instant::now() >= deadline {
                return Err(Error::Other("flash comparison deadline expired".into()));
            }
            let start = addr + offset as u32;
            let count = (len - offset).min(56);
            let addrs: Vec<_> = (start..start + count as u32).collect();
            let chunk = client.read_addresses_raw(&addrs)?;
            if chunk.len() != count {
                return Err(Error::BadResponse(format!(
                    "flash A8 reply at {start:#x}: expected {count} bytes, got {}",
                    chunk.len()
                )));
            }
            bytes.extend(chunk);
        }
        if Instant::now() >= deadline {
            return Err(Error::Other("flash comparison deadline expired".into()));
        }
        Ok(bytes)
    };
    if read(id_address, expected.len())? != expected {
        return Err(Error::Other(
            "connected ECU calibration ID does not match the open ROM; no span read".into(),
        ));
    }
    spans
        .into_iter()
        .map(|(addr, len)| read(addr, len))
        .collect()
}

pub(super) fn scan_stored(client: &mut SsmCan, running: bool, deadline: Instant) -> StoredScan {
    if let Some(fixture) = client.diagnostic_fixture() {
        let Report::StoredDtcs(codes) = fixture.execute(Operation::ReadStoredDtcs) else {
            unreachable!()
        };
        let Report::FreezeFrames(frames) = fixture.execute(Operation::ReadFreezeFrames) else {
            unreachable!()
        };
        return StoredScan::Read {
            codes: codes.into_iter().map(String::from).collect(),
            frames: frames
                .into_iter()
                .map(|f| DtcFrame {
                    code: f.code.into(),
                    rpm: f.rpm.into(),
                    coolant_c: f.coolant_c.into(),
                    vehicle_speed_kph: f.vehicle_speed_kph,
                })
                .collect(),
            frame_error: None,
        };
    }
    if running {
        return StoredScan::Unavailable {
            reason: "Stop logging and rescan for stored codes.".into(),
        };
    }
    let codes = match client.obd(Operation::ReadStoredDtcs, deadline) {
        Ok(Report::ObdCodes(codes)) => codes,
        Err(e) => {
            return StoredScan::Unavailable {
                reason: e.to_string(),
            };
        }
        _ => unreachable!(),
    };
    let (frames, frame_error) = match client.obd(Operation::ReadFreezeFrames, deadline) {
        Ok(Report::ObdFrames(frames)) => (frames, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
        _ => unreachable!(),
    };
    StoredScan::Read {
        codes,
        frames,
        frame_error,
    }
}

/// Fresh active (temporary) SSM bits, independent of Logger selection,
/// cached samples, and memory/stored DTC addresses.
pub(super) fn read_active_dtcs(
    client: &mut SsmCan,
    logger: Option<&LoggerDef>,
    st: &WorkerStatus,
    deadline: Instant,
    selection_epoch: (Arc<std::sync::atomic::AtomicU64>, u64),
) -> Result<Vec<String>> {
    let mut plan: BTreeMap<u32, Vec<(&str, u8)>> = BTreeMap::new();
    let demo;
    if st.simulated_diagnostics {
        demo = builtin_param_set();
        for (d, _) in &demo.dtcs {
            plan.entry(d.temp_addr)
                .or_default()
                .push((&d.identifier, d.bit));
        }
    } else if let Some(def) = logger.filter(|def| def.matches_ecu(&st.ecu_id)) {
        if def.invalid_active_dtc_defs {
            return Err(Error::Other("incomplete active SSM DTC definitions".into()));
        }
        for d in &def.dtcs {
            // Standard SSM active DTC bytes, not an arbitrary RAM read API.
            if !(1..=0x2ff).contains(&d.temp_addr) || d.bit >= 8 || d.code.is_empty() {
                return Err(Error::Other("unsupported active SSM DTC definition".into()));
            }
            plan.entry(d.temp_addr).or_default().push((&d.code, d.bit));
        }
    }
    if plan.is_empty() {
        return Err(Error::Other(
            "no supported active SSM DTC definitions for this ECU".into(),
        ));
    }
    let addrs: Vec<_> = plan.keys().copied().collect();
    let mut codes = std::collections::BTreeSet::new();
    for batch in addrs.chunks(15) {
        if selection_epoch.0.load(std::sync::atomic::Ordering::Acquire) != selection_epoch.1 {
            return Err(Error::Other(
                "selected vehicle changed during active DTC scan".into(),
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = (remaining.as_millis() / 2).min(1000) as u32;
        if timeout_ms == 0 {
            return Err(Error::Timeout);
        }
        let data = client.read_addresses_bounded(batch, timeout_ms)?;
        if data.len() != batch.len() {
            return Err(Error::BadResponse(format!(
                "incomplete active DTC read: expected {} bytes, got {}",
                batch.len(),
                data.len()
            )));
        }
        for (addr, byte) in batch.iter().zip(data) {
            for &(code, bit) in &plan[addr] {
                if byte & (1 << bit) != 0 {
                    codes.insert(code.to_owned());
                }
            }
        }
    }
    if Instant::now() >= deadline {
        return Err(Error::Timeout);
    }
    Ok(codes.into_iter().collect())
}
