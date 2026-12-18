// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! What the worker learns about an ECU when a link comes up, and forgets when
//! it goes down.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rt_core::defs::builtin_param_set;
use rt_core::dynamic_push_v2::DATA_ID as PUSH_DATA_ID;
use rt_core::loggerdef::LoggerDef;
use rt_core::snapshot::{RamTuneSnapshot, WorkerStatus};
use rt_core::translator::Translator;

use crate::ssm_can::SsmCan;

/// After identify: swap the startup logger defs for a more specific
/// per-CAL file (e.g. the MerpMod folder for the connected cal, which
/// adds the mod's live RAM-window params) when one exists in the same
/// defs checkout. Standard-unit files are preferred; no-op when the
/// current file is already the best match.
pub(super) fn upgrade_logger_defs_for_ecu(
    logger: &mut Option<LoggerDef>,
    ecu_id: &str,
    cal: Option<&str>,
) {
    let Some(cur) = logger.as_ref() else { return };
    if ecu_id.is_empty() {
        return;
    }
    let Some(path) = cur.source_path.clone() else {
        return;
    };
    let Some(def) = rt_core::loggerdef::find_logger_defs_for_ecu(&path, ecu_id, cal, false) else {
        return;
    };
    if def.source_path.as_deref() == Some(path.as_path()) {
        return;
    }
    if let Some(p) = def.source_path.as_deref() {
        log::info!("logger defs upgraded for {ecu_id}: {}", p.display());
    }
    *logger = Some(def);
}

pub(super) fn connection_cal(client: &mut SsmCan, ecu: &str) -> Option<String> {
    if ecu != "52125A5007" || client.paced() {
        return client
            .read_consecutive(0x2000, 8)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned());
    }
    // CAL, not the first logger poll, is the first A8 after identification.
    let addresses = std::array::from_fn::<_, 8, _>(|i| 0x2000 + i as u32);
    for attempt in 1..=2 {
        thread::sleep(Duration::from_millis(100));
        match client.read_addresses_bounded(&addresses, 300) {
            Ok(b) if b.len() == 8 && b.iter().all(u8::is_ascii_graphic) => {
                return String::from_utf8(b).ok();
            }
            Ok(b) => log::warn!("MerpMod CAL attempt {attempt}: invalid bytes {b:02x?}"),
            Err(e) => log::warn!("MerpMod CAL attempt {attempt}: {e}"),
        }
    }
    None
}

/// Capture immutable ROM evidence once per identification, never on UI repaint.
pub(super) fn probe_merpmod(client: &mut SsmCan, st: &mut WorkerStatus, cal: Option<&str>) {
    use rt_core::patch_catalog::{MerpModProbe, catalog};
    st.merpmod = Default::default();
    if st.simulated_diagnostics || st.ecu_id != "52125A5007" {
        return;
    }
    log::info!("MerpMod epoch {} CAL {cal:?}", st.connection_epoch);
    let deadline = Instant::now() + Duration::from_millis(1200);
    st.merpmod = MerpModProbe::read(st, cal, |addresses| {
        let mut bytes = Vec::with_capacity(addresses.len());
        for part in addresses.chunks(8) {
            let ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(150) as u32;
            if ms == 0 {
                log::warn!("MerpMod probe deadline at {:#08x}", part[0]);
                return None;
            }
            match client.read_addresses_bounded(part, ms) {
                Ok(data) if data.len() == part.len() => bytes.extend(data),
                Ok(data) => {
                    log::warn!(
                        "MerpMod {:#08x}: expected 8 bytes, got {}",
                        part[0],
                        data.len()
                    );
                    return None;
                }
                Err(e) => {
                    log::warn!("MerpMod {:#08x}: {e}", part[0]);
                    return None;
                }
            }
        }
        Some(bytes)
    });
    for row in &catalog(st, &RamTuneSnapshot::default())[2..] {
        log::info!(
            "MerpMod {}: {} ({})",
            row.id,
            row.status.label(),
            row.evidence
        );
    }
}

/// Everything the identified ECU and its adapter support.
pub(super) fn record_identity(st: &mut WorkerStatus, client: &mut SsmCan) {
    st.ecu_id = client.ecu_id.clone().unwrap_or_default();
    st.simulated_diagnostics = client.diagnostic_fixture().is_some();
    st.obd_candidate = client.obd_candidate();
    st.mock_flash_backup = client.supports_mock_flash();
    st.denso_backup = client.denso_backup_profile().map(|s| s.name);
}

/// Forget everything learned about the previous adapter and its ECU.
pub(super) fn clear_link(st: &mut WorkerStatus) {
    drop_link(st);
    st.ecu_id.clear();
    st.security_unlocked = false;
    st.merpmod = Default::default();
    st.push_hz = 0.0;
}

/// A flash kernel suspends the SSM application and its RAM. Whatever the
/// outcome, drop app-level session state and re-probe the link: the ECU may
/// stay in kernel mode until power-cycled. The caller resets RAM tuning.
pub(super) fn after_kernel(client: Option<&mut SsmCan>, st: &mut WorkerStatus, action: &str) {
    st.merpmod = Default::default();
    st.security_unlocked = false;
    let Some(client) = client else { return };
    match client.ecu_init() {
        Ok(_) => {
            if client.ecu_id.as_ref() != Some(&st.ecu_id) {
                st.vehicle_info = None;
            }
            record_identity(st, client);
        }
        Err(e) => {
            client.ecu_id = None;
            st.ecu_id.clear();
            st.vehicle_info = None;
            st.denso_backup = None;
            log::warn!(
                "ECU unresponsive after flash {action} ({e}); if it is still in kernel mode, power-cycle the ECU (ignition off, then on) to start the application"
            );
        }
    }
}

/// Rebuild the live parameter set from the logger definitions once the
/// ECU id is known (the same id-matching RomRaider and FastECU use).
/// Nothing streams by default: the defs say what the ECU CAN log, the
/// user's selection or a named profile decides what DOES.
pub(super) fn apply_logger_defs(
    logger: &Option<LoggerDef>,
    ecu_id: &str,
    translator: &mut Translator,
    columns: &Arc<Mutex<Vec<(String, String)>>>,
    st: &mut WorkerStatus,
) {
    let Some(lg) = logger else {
        st.params_source = "built-in parameter defaults".into();
        return;
    };
    if ecu_id.is_empty() {
        return;
    }
    if !lg.matches_ecu(ecu_id) {
        st.params_source = format!(
            "logger defs v{}: no bindings for ECU {ecu_id}; built-in set kept",
            lg.version
        );
        log::warn!("{}", st.params_source);
        return;
    }
    let mut set = lg.param_set_for_ecu(ecu_id, &builtin_param_set());
    // fresh defs: every param listed but dark until selected
    for p in set.params.iter_mut() {
        p.enabled = false;
    }
    let count = set.params.len();
    let logging = set.total_enabled();
    *translator = Translator::new(set);
    if let Ok(mut c) = columns.lock() {
        *c = translator
            .set
            .params
            .iter()
            .map(|p| (p.def.name.clone(), p.def.unit.clone()))
            .collect();
    }
    st.params_source = format!(
        "RomRaider logger defs v{} - {} params for ECU {} ({} logging)",
        lg.version, count, ecu_id, logging
    );
    log::info!("{}", st.params_source);
}

/// Subscribe to the shared data mailbox after identify, even while stopped.
/// A compatible ECU must prove support with its v2 beacon; the calibration
/// ID is neither a capability check nor a reason to enable fixed 0x640/641.
pub(super) fn subscribe_push_v2(client: &mut SsmCan) -> bool {
    match client.enable_broadcast(&[PUSH_DATA_ID]) {
        Ok(subscribed) => subscribed,
        Err(e) => {
            log::warn!("Push v2 receive channel unavailable: {e}");
            false
        }
    }
}

/// The link is down: withdraw everything the ECU offered. Its identity stays
/// on display until the next one is read.
pub(super) fn drop_link(st: &mut WorkerStatus) {
    st.connected = false;
    st.vehicle_info = None;
    st.simulated_diagnostics = false;
    st.obd_candidate = false;
    st.mock_flash_backup = false;
    st.denso_backup = None;
}
