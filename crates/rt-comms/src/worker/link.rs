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

/// The calibration ID picks the logger definitions. Without it, another
/// ROM's file can win and hide this ROM's MerpMod channels.
pub(super) fn connection_cal(client: &mut SsmCan) -> Option<String> {
    if client.paced() {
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
            Ok(b) => log::warn!("CAL attempt {attempt}: invalid bytes {b:02x?}"),
            Err(e) => log::warn!("CAL attempt {attempt}: {e}"),
        }
    }
    log::warn!("calibration ID not read; logger definitions may be for another ROM");
    None
}

/// Capture immutable ROM evidence once per identification, never on UI repaint.
pub(super) fn probe_merpmod(client: &mut SsmCan, st: &mut WorkerStatus) {
    use rt_core::patch_catalog::{MerpModProbe, catalog};
    st.merpmod = Default::default();
    for problem in rt_core::push_catalogs::load() {
        log::warn!("{problem}");
    }
    if st.simulated_diagnostics || client.transport() == crate::phy::Transport::KLine {
        return; // MerpMod has no K-Line ROMs
    }
    let hooks = rt_core::rom_hooks::load(&st.ecu_id).unwrap_or_else(|e| {
        log::warn!("the hooks from patch files cannot be read: {e}");
        None
    });
    let start = Instant::now();
    // The time for all reads of a ROM with every feature, with a margin.
    let deadline = start + Duration::from_secs(5);
    let mut chunk = rt_core::merpmod_features::BLOCK;
    st.merpmod = MerpModProbe::read(st, hooks.as_ref(), |addresses| {
        read_rom(client, addresses, &mut chunk, deadline)
            .inspect_err(|e| log::warn!("MerpMod {:#08x}: {e}", addresses[0]))
            .ok()
    });
    log::info!(
        "MerpMod epoch {}: {} ms, {chunk} bytes at a time",
        st.connection_epoch,
        start.elapsed().as_millis()
    );
    for row in &catalog(st, &RamTuneSnapshot::default())[2..] {
        log::info!(
            "MerpMod {}: {} ({})",
            row.id,
            row.status.label(),
            row.evidence
        );
    }
}

/// Read all `addresses`, `chunk` at a time. The stock ROM of an ECU can only
/// answer short requests, so `chunk` drops to eight when a longer one fails.
/// A late answer to that one has another length and is refused.
fn read_rom(
    client: &mut SsmCan,
    addresses: &[u32],
    chunk: &mut usize,
    deadline: Instant,
) -> rt_core::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(addresses.len());
    while bytes.len() < addresses.len() {
        let rest = &addresses[bytes.len()..];
        let part = &rest[..rest.len().min(*chunk)];
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(150) as u32;
        if ms == 0 {
            return Err(rt_core::Error::Timeout);
        }
        match client.read_addresses_bounded(part, ms) {
            Ok(data) if data.len() == part.len() => bytes.extend(data),
            _ if *chunk > 8 => *chunk = 8,
            Ok(data) => {
                return Err(rt_core::Error::BadResponse(format!(
                    "expected {} bytes, got {}",
                    part.len(),
                    data.len()
                )));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(bytes)
}

/// Everything the identified ECU and its adapter support.
pub(super) fn record_identity(st: &mut WorkerStatus, client: &mut SsmCan) {
    st.ecu_id = client.ecu_id.clone().unwrap_or_default();
    st.simulated_diagnostics = client.diagnostic_fixture().is_some();
    st.obd_candidate = client.obd_candidate();
    st.mock_flash_backup = client.supports_mock_flash();
    (st.denso_backup, st.flash_method) = match client.detect_flash() {
        Ok(spec) => {
            let family = rt_core::flash_method::detect(&st.ecu_id);
            (Some(spec.name), family.to_string())
        }
        Err(why) => (None, why),
    };
    st.protocol = match client.transport() {
        _ if client.paced() => st.protocol,
        crate::phy::Transport::Can => "SSM_CAN",
        crate::phy::Transport::KLine => "SSM_KLINE",
    };
}

/// Forget everything learned about the previous adapter and its ECU.
pub(super) fn clear_link(st: &mut WorkerStatus) {
    drop_link(st);
    st.ecu_id.clear();
    st.flash_method.clear();
    st.security_unlocked = false;
    st.merpmod = Default::default();
    st.push_hz = 0.0;
    st.write_unfinished = false;
}

/// A flash kernel suspends the SSM application and its RAM. Whatever the
/// outcome, drop app-level session state and re-probe the link: the ECU may
/// stay in kernel mode until power-cycled. The caller resets RAM tuning.
///
/// After a `write_unfinished` the ECU keeps its identity: a retry or a restore
/// goes over the bus, and a power cycle could leave an ECU that no longer
/// starts (SPEC §14.5). An answer from the application ends that state.
pub(super) fn after_kernel(client: Option<&mut SsmCan>, st: &mut WorkerStatus, action: &str) {
    st.merpmod = Default::default();
    st.security_unlocked = false;
    let Some(client) = client else { return };
    match client.ecu_init() {
        Ok(_) => {
            st.write_unfinished = false;
            if client.ecu_id.as_ref() != Some(&st.ecu_id) {
                st.vehicle_info = None;
            }
            record_identity(st, client);
        }
        Err(e) if st.write_unfinished => {
            log::error!(
                "ECU application down after flash {action} ({e}) and a write did not finish. Do NOT power-cycle the ECU: retry the write or restore the backup first"
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phy::{CanFrame, Framing, Phy};
    use crate::ssm_can::Endpoint;
    use crate::ssm_can::denso_backup::BackupProfile;
    use rt_core::error::{Error, Result};

    /// An ECU whose application is down: nothing answers.
    struct Silent;
    impl Phy for Silent {
        fn initialize(&mut self) -> Result<()> {
            Ok(())
        }
        fn terminate(&mut self) {}
        fn framing(&self) -> Framing {
            Framing::Reassembled
        }
        fn read(&mut self, _: usize, _: u32) -> Vec<CanFrame> {
            Vec::new()
        }
        fn write(&mut self, _: u32, _: &[u8], _: u32) -> Result<()> {
            Err(Error::Timeout)
        }
        fn clear_buffers(&mut self) {}
    }

    /// The identity left after a flash operation that ended with no answer
    /// from the application.
    fn left_after(unfinished: bool) -> (Option<String>, WorkerStatus) {
        let mut client = SsmCan::new(Box::new(Silent), Endpoint::Ecu);
        client.ecu_id = Some("52125A5007".into());
        let mut st = WorkerStatus {
            connected: true,
            ecu_id: "52125A5007".into(),
            denso_backup: Some("profile"),
            write_unfinished: unfinished,
            ..Default::default()
        };
        after_kernel(Some(&mut client), &mut st, "write");
        assert_eq!(st.write_unfinished, unfinished);
        (client.ecu_id, st)
    }

    #[test]
    fn an_unfinished_write_can_be_retried_without_a_power_cycle() {
        let (id, st) = left_after(true);
        assert_eq!(id.as_deref(), Some("52125A5007"));
        assert_eq!(
            (&*st.ecu_id, st.denso_backup),
            ("52125A5007", Some("profile"))
        );
        assert!(st.connected);
        let (id, st) = left_after(false);
        assert!(id.is_none() && st.ecu_id.is_empty() && st.denso_backup.is_none());
    }

    #[test]
    fn a_kernel_that_misses_one_probe_is_still_ours() {
        let mut client = SsmCan::new(Box::new(Silent), Endpoint::Ecu);
        let profile = BackupProfile::Sh7058DensoCan1MiB;
        let id = "FastECU Subaru SH7058 iso15765 Kernel v1.00\0";
        client.record_upload(profile, id).unwrap();
        assert!(!client.resident_matches(profile, false).unwrap());
        assert!(client.kernel_resident());
    }
}
