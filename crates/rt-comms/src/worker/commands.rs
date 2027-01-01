// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Command handling, between poll cycles.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rt_core::error::{Error, Result};
use rt_core::rom_identity::{A2TB_CHECKSUM_STORE, RomIdentity, checksum_errors};
use rt_core::security::KEYMAT_A2TB000N_CAN;
use rt_core::snapshot::RamTuneSnapshot;
use rt_core::tunestore::StoredScan;

use super::link::{after_kernel, clear_link};
use super::ramtune::{RtOp, empty_ramtune, ramtune_publish};
use super::reads::{read_active_dtcs, read_flash_spans, read_ram_block, scan_stored};
use super::run::{Worker, settle};
use super::{RAM_SNAPSHOT_ECU, WorkerCommand};
use crate::diagnostics::{Operation, Report};
use crate::livatune::{LiveTuneState, RamTable};
use crate::mock_flash::FlashProfile;
use crate::phy::Phy;
use crate::ssm_can::denso_backup::{BackupProfile, BackupProgress};
use crate::ssm_can::denso_write::{FlashWriteReport, WriteProgress};
use crate::ssm_can::{Endpoint, SsmCan};

const FINISH_WRITE_FIRST: &str = "A flash write did not finish. Retry it or restore the backup first, and do not power-cycle the ECU";

/// Read the ECU's internal ID, and its checksum if `rom` has one to compare
/// with, in one A8 request. `None` if the ID is not that of `rom`.
fn read_rom_identity(client: &mut SsmCan, rom: &RomIdentity) -> Result<Option<Option<u32>>> {
    let (addr, id) = &rom.id;
    if rom.checksums.is_empty() {
        let found = client.read_consecutive(*addr, id.len())?;
        return Ok((found == *id).then_some(None));
    }
    let store = A2TB_CHECKSUM_STORE as u32;
    let addrs: Vec<u32> = (*addr..).take(id.len()).chain(store..store + 4).collect();
    let bytes = client.read_addresses(&addrs)?;
    let (found, checksum) = bytes.split_at(id.len());
    let checksum = checksum.iter().fold(0, |sum, b| sum << 8 | u32::from(*b));
    Ok((found == &id[..]).then_some(Some(checksum)))
}

/// Remember what the ECU runs. A checksum that was not read stays as known.
fn note_rom(rt: &mut RamTuneSnapshot, rom: &RomIdentity, checksum: Option<u32>) {
    let same = rt.rom_id.as_ref() == Some(&rom.id);
    rt.rom_checksum = checksum.or(rt.rom_checksum.filter(|_| same));
    rt.rom_id = Some(rom.id.clone());
}

impl Worker {
    pub(super) fn command(&mut self, cmd: WorkerCommand) {
        if !self.allow_during_trial(&cmd) {
            return;
        }
        match cmd {
            WorkerCommand::TuneWindow { seconds, reply } => {
                let _ = reply.send(self.tune_window(seconds));
            }
            WorkerCommand::BeginTrial {
                proposal,
                ticket,
                reply,
            } => {
                let _ = reply.send(self.begin_trial(*proposal, ticket));
            }
            WorkerCommand::EndTrial { id, keep, reply } => {
                let _ = reply.send(self.end_trial(&id, keep));
            }
            WorkerCommand::Start => self.start(),
            WorkerCommand::Stop => self.stop(),
            WorkerCommand::ConfigureDynamicPushV2 {
                channels,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.configure_push(channels, deadline));
            }
            WorkerCommand::SetParamEnabled { name, enabled } => {
                self.set_param_enabled(name, enabled);
            }
            WorkerCommand::SetPollRows { names, enabled } => self.set_poll_rows(names, enabled),
            WorkerCommand::ApplyParamSelection { names } => self.select_params(names),
            WorkerCommand::Unlock => self.unlock(),
            WorkerCommand::BackupMockFlash {
                profile,
                expected_ecu_id,
                connection_epoch,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.backup_mock_flash(
                    profile,
                    expected_ecu_id,
                    connection_epoch,
                    deadline,
                ));
            }
            WorkerCommand::BackupEcuFlash {
                profile,
                expected_ecu_id,
                connection_epoch,
                progress,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.backup_ecu_flash(
                    profile,
                    expected_ecu_id,
                    connection_epoch,
                    &progress,
                    deadline,
                ));
            }
            WorkerCommand::RecordBackup { record, reply } => {
                self.st.denso_last_backup = Some(record);
                self.io.status.store(Arc::new(self.st.clone()));
                let _ = reply.send(());
            }
            WorkerCommand::FlashEcuImage {
                profile,
                expected_ecu_id,
                connection_epoch,
                image,
                dry_run,
                allow_low_voltage,
                progress,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.flash_ecu_image(
                    profile,
                    expected_ecu_id,
                    connection_epoch,
                    image,
                    dry_run,
                    allow_low_voltage,
                    &progress,
                    deadline,
                ));
            }
            WorkerCommand::ReadFlashSpans {
                expected_rom_id,
                spans,
                deadline,
                reply,
            } => {
                let _ = reply.send(match self.client.as_mut() {
                    Some(c) if self.st.connected => {
                        read_flash_spans(c, expected_rom_id, spans, deadline)
                    }
                    _ => Err(Error::Other("no ECU connected".into())),
                });
            }
            WorkerCommand::ReadActiveDtcs {
                expected_ecu_id,
                connection_epoch,
                selection_epoch,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.read_active_dtcs(
                    expected_ecu_id,
                    connection_epoch,
                    selection_epoch,
                    deadline,
                ));
            }
            WorkerCommand::StoredDiagnostic {
                operation,
                expected_ecu_id,
                connection_epoch,
                confirmed,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.stored_diagnostic(
                    operation,
                    expected_ecu_id,
                    connection_epoch,
                    confirmed,
                    deadline,
                ));
            }
            WorkerCommand::ReadRamBlock {
                address,
                length,
                expected_ecu_id,
                deadline,
                reply,
            } => {
                let _ = reply.send(self.read_ram_block(address, length, expected_ecu_id, deadline));
            }
            WorkerCommand::RamTuneInit => self.ramtune(RtOp::Init),
            WorkerCommand::RamTuneProbe { rom, reply } => {
                let _ = reply.send(self.probe_ramtune(rom));
            }
            WorkerCommand::RamTunePullSnapshot { rom, reply } => {
                let _ = reply.send(self.pull_ramtune(rom.as_ref()));
            }
            WorkerCommand::RamTuneBarrier { reply } => {
                self.publish_ramtune();
                let _ = reply.send(self.rt.clone());
            }
            WorkerCommand::RamTuneAdopt {
                connection_epoch,
                pull_seq,
                tables,
                reply,
            } => {
                let _ = reply.send(self.adopt_ramtune(connection_epoch, pull_seq, tables));
            }
            WorkerCommand::RamTuneForRom { rom, commands } => {
                if self.ecu_runs(&rom) {
                    commands.into_iter().for_each(|cmd| self.command(cmd));
                }
            }
            WorkerCommand::RamTuneRegister {
                name,
                rom_addr,
                rom_bytes,
            } => self.ramtune(RtOp::Register {
                name,
                rom_addr,
                rom_bytes,
            }),
            WorkerCommand::RamTuneAllocate { rom_addr, on } => {
                self.ramtune(RtOp::Allocate { rom_addr, on });
            }
            WorkerCommand::RamTuneActivate { rom_addr, on } => {
                self.ramtune(RtOp::Activate { rom_addr, on });
            }
            WorkerCommand::RamTuneEditCells { rom_addr, edit } => {
                self.ramtune(RtOp::EditCells { rom_addr, edit });
            }
            WorkerCommand::Connect { phy, label } => self.connect(phy, label),
            WorkerCommand::Disconnect => self.disconnect(),
            WorkerCommand::Shutdown => {} // the loop has already returned
        }
    }

    /// Polling an ECU whose application is down ends in a lost link, and with
    /// it the way to retry or restore an unfinished flash write.
    fn start(&mut self) {
        if self.st.write_unfinished {
            log::warn!("logging not started: {FINISH_WRITE_FIRST}");
        } else {
            self.running = true;
        }
    }

    fn stop(&mut self) {
        self.assist.reset();
        self.external.reset();
        self.running = false;
        self.io.gauges.lock().unwrap().clear();
        self.marker_tracker.reset(&self.io.markers);
        self.push2.invalidate();
        self.last_a8 = None;
    }

    /// Connect and Disconnect both drop the old PHY (cable closed): one
    /// adapter at a time, and everything learned from the last one
    /// (security, ecu id, RAM-tune window) is stale.
    fn reset_link(&mut self) {
        self.assist.reset();
        self.io.gauges.lock().unwrap().clear();
        self.marker_tracker.reset(&self.io.markers);
        self.io.markers.switches.store(Arc::default());
        self.push2.reset();
        self.push_rx = false;
        self.push2_rate_win = None;
        self.last_a8 = None;
        self.consecutive_timeouts = 0;
        clear_link(&mut self.st);
        self.lt = None;
        self.lt_names.clear();
        self.rt = empty_ramtune();
        self.publish_ramtune();
        self.client = None;
    }

    fn disconnect(&mut self) {
        self.reset_link();
        self.st.interface.clear();
        self.st.state = if self.running {
            "NO_ADAPTER"
        } else {
            "STOPPED"
        };
        log::info!("adapter disconnected");
    }

    /// Connecting IS the link-up gesture: establish the session now so the
    /// UI shows connected without also needing Start (logging stays a
    /// separate act).
    fn connect(&mut self, phy: Box<dyn Phy>, label: String) {
        self.reset_link();
        let mut client = SsmCan::new(phy, Endpoint::Ecu);
        self.st.interface = label.clone();
        let linked = client
            .initialize()
            .and_then(|()| self.identify(&mut client));
        if let Err(e) = linked {
            log::warn!("connect {label}: bus bring-up failed: {e}");
            self.st.state = "CONNECT_RETRY";
        }
        self.client = Some(client);
        log::info!("adapter connected: {label}");
    }

    /// Whether the ECU runs this ROM. If not, `rt` says so, and nothing may
    /// be written to its RAM or copied from it.
    fn ecu_runs(&mut self, rom: &RomIdentity) -> bool {
        if !self.link_for_ramtune() {
            self.publish_ramtune();
            return false;
        }
        let error = match self.client.as_mut().filter(|_| self.st.connected) {
            None => "no adapter connected".into(),
            Some(client) => match read_rom_identity(client, rom) {
                Ok(Some(checksum)) => {
                    note_rom(&mut self.rt, rom, checksum);
                    if rom.accepts(checksum) {
                        return true;
                    }
                    "The ECU has another revision of the open ROM: the calibration ID is the same, the checksum is not. Nothing was changed.".into()
                }
                Ok(None) => {
                    // What another ROM proved stays true.
                    self.rt.rom_id.take_if(|known| *known == rom.id);
                    "The ECU does not run the open ROM. Nothing was changed.".into()
                }
                Err(e) => format!("Nothing was changed. Cannot check the ECU's ROM: {e}"),
            },
        };
        log::warn!("ramtune: {error}");
        self.rt.probed = true;
        self.rt.connection_epoch = self.st.connection_epoch;
        self.rt.last_error = Some(error);
        self.publish_ramtune();
        false
    }

    fn probe_ramtune(&mut self, rom: Option<RomIdentity>) -> Result<Option<RamTuneSnapshot>> {
        let Some(client) = self.client.as_mut().filter(|_| self.st.connected) else {
            return Ok(None);
        };
        let mut found = None;
        if let Some(rom) = &rom {
            found = read_rom_identity(client, rom)?;
            if found.is_none() {
                // Connected ECU ROM does not match the open ROM:
                // clear any stale RAM-tune state and skip all RAM-tune checks.
                self.forget_ramtune();
                return Ok(None);
            }
        }
        self.ramtune(RtOp::Probe);
        if let (Some(rom), Some(checksum)) = (&rom, found) {
            note_rom(&mut self.rt, rom, checksum);
        }
        self.publish_ramtune();
        match self.rt.last_error.clone() {
            Some(err) => Err(Error::Other(err)),
            None => Ok(Some(self.rt.clone())),
        }
    }

    fn pull_ramtune(&mut self, rom: Option<&RomIdentity>) -> Result<RamTuneSnapshot> {
        let before = self.rt.pull_seq;
        if rom.is_none_or(|rom| self.ecu_runs(rom)) {
            self.ramtune(RtOp::Init);
            self.publish_ramtune();
        }
        if self.rt.supported && self.rt.pull_seq != before {
            return Ok(self.rt.clone());
        }
        let error = self.rt.last_error.clone();
        Err(Error::Other(
            error.unwrap_or_else(|| "RAM-tune pull did not complete".into()),
        ))
    }

    /// Select the Push v2 channels, or none.
    fn configure_push(&mut self, channels: Vec<(String, u8)>, deadline: Instant) -> Result<()> {
        let previous = self.push2.status.selected.clone();
        let result = if Instant::now() >= deadline {
            Err(Error::Timeout)
        } else if !channels.is_empty() && (!self.st.connected || !self.push2.status.capable) {
            Err(Error::Config(
                "ECU has not advertised the matching push v2 catalog".into(),
            ))
        } else {
            self.push2.configure(channels, &mut self.translator)
        };
        if result.is_ok() && previous != self.push2.status.selected {
            self.sync_gauge_channels();
            self.io
                .gauges
                .lock()
                .unwrap()
                .observe_frame(Instant::now(), |i| {
                    previous
                        .iter()
                        .chain(&self.push2.status.selected)
                        .any(|(name, _)| name == &self.layout[i].0)
                        .then_some(f64::NAN)
                });
        }
        self.st.dynamic_push_v2 = self.push2.status.clone();
        if !self.push2.status.active {
            self.st.push_hz = 0.0;
            self.push2_rate_win = None;
        }
        self.io.status.store(Arc::new(self.st.clone()));
        result
    }

    /// Push channels stay enabled whatever the poll selection says.
    fn on_push(&self, name: &str) -> bool {
        let selected = &self.push2.status.selected;
        selected.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// Enable or disable one polled parameter.
    fn set_param_enabled(&mut self, name: String, enabled: bool) {
        if crate::wideband_analysis::managed(&name) {
            return;
        }
        if (enabled || !self.on_push(&name)) && self.translator.set_param_enabled(&name, enabled) {
            self.replan_pending = true;
        }
    }

    /// Change a filtered subset, leaving hidden selections alone.
    fn set_poll_rows(&mut self, names: HashSet<String>, enabled: bool) {
        self.select_where(|name| names.contains(name).then_some(enabled));
    }

    /// Make `names` the exact logging selection.
    fn select_params(&mut self, names: Vec<String>) {
        let want: HashSet<String> = names.into_iter().collect();
        self.select_where(|name| Some(want.contains(name)));
    }

    /// Apply a poll selection; `want` is `None` for rows to leave alone.
    /// Synthetic columns are not pollable.
    fn select_where(&mut self, want: impl Fn(&str) -> Option<bool>) {
        for i in 0..self.translator.set.params.len() {
            let pr = &self.translator.set.params[i];
            if pr.def.virtual_src {
                continue;
            }
            let Some(want) = want(&pr.def.name) else {
                continue;
            };
            let on = want || self.on_push(&pr.def.name);
            self.replan_pending |= pr.enabled != on;
            self.translator.set.params[i].enabled = on;
        }
    }

    /// Run the security handshake.
    fn unlock(&mut self) {
        match self.client.as_mut().map(|c| c.unlock(KEYMAT_A2TB000N_CAN)) {
            Some(Ok(())) => self.st.security_unlocked = true,
            Some(Err(e)) => {
                self.st.security_unlocked = false;
                log::warn!("unlock failed: {e}");
            }
            None => log::warn!("unlock: no adapter connected"),
        }
    }

    /// Read the in-process simulator's flash image.
    fn backup_mock_flash(
        &mut self,
        profile: FlashProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        match self.client.as_mut() {
            Some(c) if self.st.connected && c.supports_mock_flash() => {
                if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                    || self.st.connection_epoch != connection_epoch
                {
                    Err(Error::Config("mock flash backup target changed".into()))
                } else if self.running {
                    Err(Error::Config(
                        "stop logging before starting a mock flash backup".into(),
                    ))
                } else {
                    c.backup_mock_flash(profile, deadline)
                }
            }
            _ => Err(Error::Config(
                "mock flash backup unsupported; no backup traffic sent".into(),
            )),
        }
    }

    /// Read the whole flash with a kernel in ECU RAM.
    fn backup_ecu_flash(
        &mut self,
        profile: BackupProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        progress: &BackupProgress,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        if self.st.write_unfinished {
            // It would read a half-written flash and replace the backup that
            // can still repair it.
            return Err(Error::Config(FINISH_WRITE_FIRST.into()));
        }
        let result = match self.client.as_mut() {
            Some(c) if self.st.connected && c.supports_denso_backup(profile) => {
                if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                    || self.st.connection_epoch != connection_epoch
                {
                    Err(Error::Config("physical flash backup target changed".into()))
                } else if self.running {
                    Err(Error::Config(
                        "stop logging before starting a physical flash backup".into(),
                    ))
                } else {
                    c.require_standstill()
                        .and_then(|()| c.backup_ecu_flash(profile, progress, deadline))
                }
            }
            _ => Err(Error::Config(
                "physical flash backup unsupported; no backup traffic sent".into(),
            )),
        };
        self.forget_ramtune();
        after_kernel(self.client.as_mut(), &mut self.st, "backup");
        self.io.status.store(Arc::new(self.st.clone()));
        result
    }

    /// Write the flash with a kernel in ECU RAM.
    #[allow(clippy::too_many_arguments)]
    fn flash_ecu_image(
        &mut self,
        profile: BackupProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        image: Vec<u8>,
        dry_run: bool,
        allow_low_voltage: bool,
        progress: &WriteProgress,
        deadline: Instant,
    ) -> Result<FlashWriteReport> {
        // Independent worker-side gates (the registry layer
        // applied its own before queueing this command).
        let spec = profile.spec();
        let mut attempted = false;
        let result = match self.client.as_mut() {
            Some(c) if self.st.connected && spec.writable && c.supports_denso_backup(profile) => {
                if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                    || self.st.connection_epoch != connection_epoch
                {
                    Err(Error::Config("physical flash write target changed".into()))
                } else if self.running {
                    Err(Error::Config(
                        "stop logging before writing the ECU flash".into(),
                    ))
                } else if image.len() != spec.flash_len as usize {
                    Err(Error::Config(format!(
                        "image is {} bytes; profile {} expects {}",
                        image.len(),
                        spec.name,
                        spec.flash_len
                    )))
                } else {
                    match checksum_errors(&image).as_deref() {
                        None => Err(Error::Config(
                            "this image has no Subaru Denso checksum table".into(),
                        )),
                        Some([e, ..]) => Err(Error::Config(format!(
                            "image checksum at 0x{:X} is wrong: stored {:08X}, required {:08X}; refusing to write",
                            e.store, e.stored, e.required
                        ))),
                        Some([]) => {
                            // A prior read is NOT required to
                            // write: with no backup on record the
                            // write proceeds (the agent layer
                            // warns about the missing recovery
                            // source). restore_ecu_flash keeps
                            // its own backup gate.
                            // The application cannot answer while a kernel
                            // runs, and then it was asked before that.
                            let ready = if self.st.write_unfinished || c.kernel_resident() {
                                Ok(())
                            } else {
                                c.require_standstill()
                            };
                            attempted = ready.is_ok();
                            ready.and_then(|()| {
                                c.flash_ecu_image(
                                    profile,
                                    &image,
                                    dry_run,
                                    allow_low_voltage,
                                    progress,
                                    deadline,
                                )
                            })
                        }
                    }
                }
            }
            _ => Err(Error::Config(
                "physical flash write unsupported; no write traffic sent".into(),
            )),
        };
        match &result {
            Ok(rep) => log::info!(
                "denso write {}: {} blocks changed before, {} after; VBATT {:.2} V",
                if rep.dry_run { "dry-run" } else { "write" },
                rep.changed_before,
                rep.changed_after,
                rep.vbat_volts
            ),
            Err(e) => log::error!("denso write attempt failed: {e}"),
        }
        self.forget_ramtune();
        if attempted && !dry_run {
            // Once our kernel ran, some blocks may be erased: the way must
            // stay open for a retry, also after a retry that got no answer.
            // An image refused for its boot code left the flash alone.
            let kernel = self.client.as_ref().is_some_and(SsmCan::kernel_resident)
                && !matches!(result, Err(Error::WrongEcuType(_)));
            self.st.write_unfinished = result.is_err() && (self.st.write_unfinished || kernel);
        }
        // Not even a dry run may leave another flash than it found.
        self.st.write_unfinished |= matches!(result, Err(Error::FlashDiffers(_)));
        after_kernel(self.client.as_mut(), &mut self.st, "write");
        // Whoever gets the reply may look at the status next.
        self.io.status.store(Arc::new(self.st.clone()));
        result
    }

    /// Scan active, stored and freeze-frame codes in one command.
    fn read_active_dtcs(
        &mut self,
        expected_ecu_id: String,
        connection_epoch: u64,
        selection_epoch: (Arc<AtomicU64>, u64),
        deadline: Instant,
    ) -> Result<(Vec<String>, StoredScan)> {
        match self.client.as_mut() {
            Some(c)
                if self.st.connected
                    && !expected_ecu_id.is_empty()
                    && c.ecu_id.as_deref() == Some(expected_ecu_id.as_str())
                    && self.st.connection_epoch == connection_epoch =>
            {
                if self.st.obd_candidate && self.running {
                    Err(Error::Other(
                        "Stop logging before scanning active and stored DTCs.".into(),
                    ))
                } else if self.push2.negotiating() {
                    Err(Error::Other(
                        "active DTC read unavailable during Push v2 negotiation".into(),
                    ))
                } else {
                    settle(&mut self.last_identify, c);
                    read_active_dtcs(c, self.logger.as_ref(), &self.st, deadline, || {
                        if selection_epoch.0.load(Ordering::Acquire) != selection_epoch.1 {
                            return Err(Error::Other(
                                "selected vehicle changed during active DTC scan".into(),
                            ));
                        }
                        Ok(())
                    })
                    .and_then(|codes| {
                        if selection_epoch.0.load(Ordering::Acquire) != selection_epoch.1 {
                            return Err(Error::Other(
                                "selected vehicle changed during scan".into(),
                            ));
                        }
                        // Same worker command: a clear or reconnect cannot split the scan.
                        Ok((codes, scan_stored(c, self.running, deadline)))
                    })
                }
            }
            _ => Err(Error::Other(
                "active DTC target changed or is not identified".into(),
            )),
        }
    }

    /// Run one stored-code operation on the confirmed ECU.
    fn stored_diagnostic(
        &mut self,
        operation: Operation,
        expected_ecu_id: String,
        connection_epoch: u64,
        confirmed: bool,
        deadline: Instant,
    ) -> Result<Report> {
        if !self.st.connected {
            return Err(Error::Other(
                "stored diagnostics require a connected ECU".into(),
            ));
        }
        let client = self
            .client
            .as_mut()
            .ok_or_else(|| Error::Other("no adapter connected".into()))?;
        if expected_ecu_id.is_empty()
            || client.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
            || self.st.connection_epoch != connection_epoch
        {
            return Err(Error::Other(
                "diagnostic target changed; refresh worker status and confirm again".into(),
            ));
        }
        if operation.mutates() && !confirmed {
            return Err(Error::Other(
                "diagnostic mutation requires explicit confirmation".into(),
            ));
        }
        if !self.st.simulated_diagnostics {
            if self.running {
                return Err(Error::Other(
                    "Stop logging before physical diagnostics".into(),
                ));
            }
            return client.obd(operation, deadline);
        }
        let fixture = client
            .diagnostic_fixture()
            .ok_or_else(|| Error::Other("unsupported simulator".into()))?;
        if Instant::now() >= deadline {
            return Err(Error::Other(
                "stored diagnostic request expired; no operation performed".into(),
            ));
        }
        Ok(fixture.execute(operation))
    }

    /// Take one bounded RAM snapshot.
    fn read_ram_block(
        &mut self,
        address: u32,
        length: usize,
        expected_ecu_id: String,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        match self.client.as_mut() {
            Some(_)
                if self.st.connected
                    && (expected_ecu_id.is_empty() || self.st.ecu_id != expected_ecu_id) =>
            {
                Err(Error::Other(format!(
                    "RAM snapshot expected ECU {expected_ecu_id}, but {} is connected",
                    self.st.ecu_id
                )))
            }
            // other ECUs may not answer A8 RAM reads: require the evidence
            // behind "Dynamic RAM tuning — Verified" on this connection
            Some(_)
                if self.st.connected
                    && self.st.ecu_id != RAM_SNAPSHOT_ECU
                    && !(self.rt.for_connection(&self.st) && self.rt.directory_verified()) =>
            {
                Err(Error::Other(
                    "RAM snapshot requires A2TB000N or an ECU whose dynamic RAM tuning is \
                     verified; open its ROM and run ramtune_sync first"
                        .into(),
                ))
            }
            Some(_) if self.st.connected && self.push2.negotiating() => Err(Error::Other(
                "RAM snapshot unavailable during Push v2 negotiation".into(),
            )),
            Some(c) if self.st.connected => read_ram_block(c, address, length, deadline),
            _ => Err(Error::Other("no ECU connected".into())),
        }
    }

    /// Register definitions for tables the ECU already holds in RAM.
    fn adopt_ramtune(
        &mut self,
        connection_epoch: u64,
        pull_seq: u64,
        tables: Vec<(String, u32, Vec<u8>)>,
    ) -> Result<RamTuneSnapshot> {
        if self.st.connected
            && self.st.connection_epoch == connection_epoch
            && self.rt.for_connection(&self.st)
            && self.rt.directory_verified()
            && self.rt.pull_seq == pull_seq
            && let Some(l) = self
                .lt
                .as_mut()
                .filter(|l| !l.needs_pull() && !l.state().contains(LiveTuneState::WRITE_PENDING))
        {
            let allocated = l.rom_addresses();
            for (name, rom_addr, bytes) in tables {
                if allocated.contains(&rom_addr) {
                    l.register_table(RamTable::new(rom_addr, bytes));
                    self.lt_names.insert(rom_addr, name);
                }
            }
            ramtune_publish(l, &self.lt_names, &mut self.rt);
            self.publish_ramtune();
            Ok(self.rt.clone())
        } else {
            Err(Error::Config(
                "RAM-tune connection or directory changed during adoption; refresh again".into(),
            ))
        }
    }
}
