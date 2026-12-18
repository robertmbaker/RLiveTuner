// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Comms worker: one dedicated OS thread owning the bus.
//!
//! Threading model (SPEC.md §5): the worker polls the ECU at the
//! target rate with no locks on the hot path. It publishes
//!   * the latest decoded snapshot via `ArcSwap` (gauges, AI reads —
//!     never block logging; store is an atomic pointer swap), and
//!   * every sample via a bounded lock-free channel (CSV writer +
//!     graphs; a full queue drops samples, counting them, instead of
//!     slowing the bus loop).
//! Commands (start/stop/params/unlock/write) arrive on a channel and
//! are drained between poll cycles, so nothing contends with the
//! request/response path.

use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, Sender, bounded};

use rt_core::defs::builtin_param_set;
use rt_core::dynamic_push_v2::DATA_ID as PUSH_DATA_ID;
use rt_core::error::{Error, Result};
use rt_core::gauges::Dashboard;
use rt_core::loggerdef::LoggerDef;
use rt_core::security::KEYMAT_A2TB000N_CAN;
use rt_core::snapshot::{
    ParamSnapshot, RamTableStatus, RamTuneSnapshot, SampleFrame, WorkerStatus,
};
use rt_core::ssm::{NAK_INVALID_KEY, NAK_SECURITY_DENIED};
use rt_core::translator::Translator;
use rt_core::tunestore::{DtcFrame, StoredScan};

use std::collections::BTreeMap;

use crate::diagnostics::{Operation, Report};
use crate::dynamic_push_v2::DynamicPushV2;
use crate::livatune::{
    ACTIVE_BIT, DEFAULT_END_ADDR, DEFAULT_START_ADDR, LiveTuneState, MerpModLiveTune, RamTable,
};
use crate::markers::{
    CSV_MARKER, LogMarker, MarkerPort, SwitchTracker, TakeInput, active_switches,
};
use crate::phy::Phy;
use crate::ssm_can::{Endpoint, SsmCan};

pub enum WorkerCommand {
    Start,
    Stop,
    ConfigureDynamicPushV2 {
        channels: Vec<(String, u8)>,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<()>>,
    },
    SetParamEnabled {
        name: String,
        enabled: bool,
    },
    /// Change a filtered subset atomically, preserving all hidden selections.
    SetPollRows {
        names: std::collections::HashSet<String>,
        enabled: bool,
    },
    /// Set the entire logging selection at once: exactly `names`
    /// enabled, every other param off (named profile load — one
    /// replan, not N). Unknown names are kept and simply stay dark.
    ApplyParamSelection {
        names: Vec<String>,
    },
    Unlock,
    ReadActiveDtcs {
        expected_ecu_id: String,
        connection_epoch: u64,
        selection_epoch: (Arc<std::sync::atomic::AtomicU64>, u64),
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<(Vec<String>, StoredScan)>>,
    },
    StoredDiagnostic {
        operation: Operation,
        expected_ecu_id: String,
        connection_epoch: u64,
        confirmed: bool,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<Report>>,
    },
    /// One bounded diagnostic RAM snapshot on the current worker connection.
    ReadRamBlock {
        address: u32,
        length: usize,
        expected_ecu_id: String,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<Vec<u8>>>,
    },
    /// Full synthetic image from the concrete in-process mock CAN PHY only.
    BackupMockFlash {
        profile: crate::mock_flash::FlashProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<Vec<u8>>>,
    },
    /// Full physical flash read over the DensoCAN reflash path (read-only).
    /// Occupies the bus thread for minutes; the ECU application is suspended
    /// while the kernel runs, so link state is re-probed afterwards.
    BackupEcuFlash {
        profile: crate::ssm_can::denso_backup::BackupProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        progress: std::sync::Arc<crate::ssm_can::denso_backup::BackupProgress>,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<Vec<u8>>>,
    },
    /// Physical flash WRITE over the DensoCAN kernel path (SPEC §14).
    /// The caller layer (registry) owns identity/checksum/image gates;
    /// the worker re-gates them independently and additionally requires
    /// a successful full backup on the SAME connection epoch.
    FlashEcuImage {
        profile: crate::ssm_can::denso_backup::BackupProfile,
        expected_ecu_id: String,
        connection_epoch: u64,
        image: Vec<u8>,
        dry_run: bool,
        allow_low_voltage: bool,
        progress: std::sync::Arc<crate::ssm_can::denso_write::WriteProgress>,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<
            Result<crate::ssm_can::denso_write::FlashWriteReport>,
        >,
    },
    /// App-mode flash inspection only; no RAM-tune or security state change.
    ReadFlashSpans {
        expected_rom_id: (u32, Vec<u8>),
        spans: Vec<(u32, usize)>,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<Vec<Vec<u8>>>>,
    },
    /// (re-)read the MerpMod RAM-tune window from the ECU
    RamTuneInit,
    /// Probe whether the connected ECU has MerpMod dynamic RAM tuning
    /// enabled and pull its current directory/window if so.
    /// When `expected_rom_id` is `Some((ecu_addr, bytes))`, first reads
    /// `bytes.len()` bytes from the ECU at `ecu_addr`; if they do not match,
    /// invalidates any stale RAM-tune state, skips all RAM-tuning checks,
    /// and replies `Ok(None)`. Unlike RamTunePullSnapshot, an unsupported
    /// firmware or unconnected bus leaves `last_error` clear.
    RamTuneProbe {
        expected_rom_id: Option<(u32, Vec<u8>)>,
        reply: std::sync::mpsc::Sender<Result<Option<RamTuneSnapshot>>>,
    },
    /// Pull and return the result of this specific request to the caller.
    RamTunePullSnapshot {
        reply: std::sync::mpsc::Sender<Result<RamTuneSnapshot>>,
    },
    /// FIFO barrier: publish and return the current RAM-tune snapshot once
    /// all earlier queued RAM-tune commands have finished (zero bus I/O).
    RamTuneBarrier {
        reply: std::sync::mpsc::Sender<RamTuneSnapshot>,
    },
    /// Adopt defs for an already-pulled directory, without touching the bus.
    RamTuneAdopt {
        connection_epoch: u64,
        pull_seq: u64,
        tables: Vec<(String, u32, Vec<u8>)>,
        reply: std::sync::mpsc::Sender<Result<RamTuneSnapshot>>,
    },
    /// register a ROM table's current bytes with the live-tune engine
    RamTuneRegister {
        name: String,
        rom_addr: u32,
        rom_bytes: Vec<u8>,
    },
    /// toggle RAM-slot allocation for a registered table (alloc / release)
    RamTuneAllocate {
        rom_addr: u32,
    },
    /// toggle "run this table from RAM" (only legal once allocated)
    RamTuneActivate {
        rom_addr: u32,
    },
    /// stage new bytes for an allocated table and push them to the ECU
    RamTuneUpdate {
        rom_addr: u32,
        bytes: Vec<u8>,
    },
    /// read-modify-write of individual cells: (byte offset into the
    /// table's cell block, replacement bytes) — spliced into the staged
    /// copy on the bus thread, then pushed like RamTuneUpdate
    RamTunePatchCells {
        rom_addr: u32,
        patches: Vec<(usize, Vec<u8>)>,
    },
    /// attach / hot-swap a physical adapter (user picked a driver and
    /// pressed Connect; only one adapter is ever attached) (user
    /// picked a different driver); the bus re-initializes on the next
    /// cycle, RAM-tune state from the old link is dropped
    Connect {
        phy: Box<dyn Phy>,
        label: String,
    },
    /// detach the adapter: no PHY is open, nothing may touch a bus
    Disconnect,
    Shutdown,
}

pub struct WorkerHandle {
    cmds: Sender<WorkerCommand>,
    pub latest: Arc<ArcSwap<ParamSnapshot>>,
    pub status: Arc<ArcSwap<WorkerStatus>>,
    pub ramtune: Arc<ArcSwap<RamTuneSnapshot>>,
    pub markers: Arc<MarkerPort>,
    pub gauges: Arc<Mutex<Dashboard>>,
    pub wideband: Arc<crate::wideband::Wideband>,
    pub analysis: Arc<crate::wideband_analysis::Control>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// App-mode comparison is intentionally not a general ECU memory reader.
pub const FLASH_COMPARE_END: u32 = 0x20_0000; // exclusive low-flash range
pub const FLASH_COMPARE_MAX_BYTES: usize = 4096;

pub const RAM_SNAPSHOT_MAX_BYTES: usize = 64;
const RAM_SNAPSHOT_ECU: &str = "52125A5007";

/// Accept only the two canonical address forms for A2TB000N on-chip RAM.
pub fn ram_snapshot_wire_address(address: u32, length: usize) -> Option<u32> {
    let address = match address {
        0xFFFF0000..=0xFFFFBFFF => address & 0x00FF_FFFF,
        0x00FF0000..=0x00FFBFFF => address,
        _ => return None,
    };
    ((1..=RAM_SNAPSHOT_MAX_BYTES).contains(&length) && address + length as u32 <= 0x00FFC000)
        .then_some(address)
}

fn read_ram_block(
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

fn read_flash_spans(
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

impl WorkerHandle {
    pub fn send(&self, cmd: WorkerCommand) -> Result<()> {
        self.cmds
            .send(cmd)
            .map_err(|_| Error::Other("worker gone".into()))
    }

    pub fn take_gauge_alert(&self) -> bool {
        let mut gauges = self.gauges.lock().unwrap();
        // Let queued Stop/Disconnect/selection edits invalidate alerts first.
        let status = self.status.load();
        self.cmds.is_empty()
            && status.connected
            && status.running
            && gauges.take_alert(Instant::now())
    }

    pub fn shutdown(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.cmds.send(WorkerCommand::Shutdown);
            self.shutdown.store(true, Ordering::Relaxed);
            let _ = t.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Spawn the bus thread. `sample_interval_ms` sets the poll period
/// (PyRRhic default 30 Hz -> 33 ms). `log_tx` carries every decoded
/// sample to a CSV/analysis consumer (None -> no sample stream).
pub fn spawn_worker(
    phy: Option<Box<dyn Phy>>,
    translator: Translator,
    interface: &str,
    sample_interval_ms: u64,
    log_tx: Option<Sender<SampleFrame>>,
    // RomRaider logger definitions; when present the parameter list is
    // rebuilt for the ECU id reported at connect time (RomRaider/FastECU
    // behavior: the connected ECU drives what is loggable)
    logger: Option<LoggerDef>,
    // shared (name, unit) column list, republished when the parameter
    // set is swapped so UI / CSV / MCP follow the live set
    columns: Arc<Mutex<Vec<(String, String)>>>,
) -> WorkerHandle {
    spawn_worker_inner(
        phy,
        translator,
        interface,
        sample_interval_ms,
        log_tx.map(SampleSink::Plain),
        logger,
        columns,
    )
}

pub type ColumnLayout = Vec<(String, String)>;

/// Carries the exact column identity of a queued frame across reconnects.
pub struct SchemaSample {
    pub frame: SampleFrame,
    pub columns: Arc<ColumnLayout>,
}

enum SampleSink {
    Plain(Sender<SampleFrame>),
    Schema(Sender<SchemaSample>),
}

impl SampleSink {
    fn send(&self, frame: SampleFrame, columns: &Arc<ColumnLayout>) -> (bool, bool) {
        use crossbeam_channel::TrySendError;
        fn classify<T>(result: std::result::Result<(), TrySendError<T>>) -> (bool, bool) {
            match result {
                Ok(()) => (false, false),
                Err(TrySendError::Full(_)) => (true, false),
                Err(TrySendError::Disconnected(_)) => (false, true),
            }
        }
        match self {
            Self::Plain(tx) => classify(tx.try_send(frame)),
            Self::Schema(tx) => classify(tx.try_send(SchemaSample {
                frame,
                columns: columns.clone(),
            })),
        }
    }
}

pub fn spawn_schema_worker(
    translator: Translator,
    sample_interval_ms: u64,
    log_tx: Sender<SchemaSample>,
    logger: Option<LoggerDef>,
    columns: Arc<Mutex<ColumnLayout>>,
) -> WorkerHandle {
    spawn_worker_inner(
        None,
        translator,
        "",
        sample_interval_ms,
        Some(SampleSink::Schema(log_tx)),
        logger,
        columns,
    )
}

fn spawn_worker_inner(
    phy: Option<Box<dyn Phy>>,
    mut translator: Translator,
    interface: &str,
    sample_interval_ms: u64,
    log_tx: Option<SampleSink>,
    logger: Option<LoggerDef>,
    columns: Arc<Mutex<ColumnLayout>>,
) -> WorkerHandle {
    let (cmd_tx, cmd_rx) = bounded::<WorkerCommand>(64);
    let latest = Arc::new(ArcSwap::from_pointee(ParamSnapshot::default()));
    let status = Arc::new(ArcSwap::from_pointee(WorkerStatus::default()));
    let ramtune = Arc::new(ArcSwap::from_pointee(RamTuneSnapshot {
        window_start: DEFAULT_START_ADDR,
        window_end: DEFAULT_END_ADDR,
        ..Default::default()
    }));
    let shutdown = Arc::new(AtomicBool::new(false));

    let latest_c = latest.clone();
    let status_c = status.clone();
    let ramtune_c = ramtune.clone();
    let shutdown_c = shutdown.clone();
    let interface = interface.to_string();
    let markers = Arc::new(MarkerPort::new());
    let markers_c = markers.clone();
    let gauges = Arc::new(Mutex::new(Dashboard::default()));
    let gauges_c = gauges.clone();
    let wideband = Arc::new(crate::wideband::Wideband::default());
    let wideband_c = wideband.clone();
    let analysis = Arc::new(crate::wideband_analysis::Control::default());
    let analysis_c = analysis.clone();

    let thread = thread::Builder::new()
        .name("rt-comms".into())
        .spawn(move || {
            run_worker(
                phy,
                &mut translator,
                &interface,
                sample_interval_ms,
                log_tx,
                cmd_rx,
                latest_c,
                status_c,
                ramtune_c,
                shutdown_c,
                logger,
                columns,
                markers_c,
                gauges_c,
                wideband_c,
                analysis_c,
            );
        })
        .expect("spawn rt-comms thread");

    WorkerHandle {
        cmds: cmd_tx,
        latest,
        status,
        ramtune,
        markers,
        gauges,
        wideband,
        analysis,
        shutdown,
        thread: Some(thread),
    }
}

/// After identify: swap the startup logger defs for a more specific
/// per-CAL file (e.g. the MerpMod folder for the connected cal, which
/// adds the mod's live RAM-window params) when one exists in the same
/// defs checkout. Standard-unit files are preferred; no-op when the
/// current file is already the best match.
fn upgrade_logger_defs_for_ecu(logger: &mut Option<LoggerDef>, ecu_id: &str, cal: Option<&str>) {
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

fn connection_cal(client: &mut SsmCan, ecu: &str) -> Option<String> {
    if ecu != "52125A5007" || client.paced() {
        return client.read_consecutive(0x2000, 8).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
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
fn probe_merpmod(client: &mut SsmCan, st: &mut WorkerStatus, cal: Option<&str>) {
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
            let ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(150) as u32;
            if ms == 0 {
                log::warn!("MerpMod probe deadline at {:#08x}", part[0]);
                return None;
            }
            match client.read_addresses_bounded(part, ms) {
                Ok(data) if data.len() == part.len() => bytes.extend(data),
                Ok(data) => {
                    log::warn!("MerpMod {:#08x}: expected 8 bytes, got {}", part[0], data.len());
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
        log::info!("MerpMod {}: {} ({})", row.id, row.status.label(), row.evidence);
    }
}

fn scan_stored(client: &mut SsmCan, running: bool, deadline: Instant) -> StoredScan {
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
fn read_active_dtcs(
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

/// Rebuild the live parameter set from the logger definitions once the
/// ECU id is known (the same id-matching RomRaider and FastECU use).
/// Nothing streams by default: the defs say what the ECU CAN log, the
/// user's selection or a named profile decides what DOES.
fn apply_logger_defs(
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
fn subscribe_push_v2(client: &mut SsmCan) -> bool {
    match client.enable_broadcast(&[PUSH_DATA_ID]) {
        Ok(subscribed) => subscribed,
        Err(e) => {
            log::warn!("Push v2 receive channel unavailable: {e}");
            false
        }
    }
}

fn publish_sample(
    frame: SampleFrame,
    translator: &Translator,
    latest: &ArcSwap<ParamSnapshot>,
    log_tx: &mut Option<SampleSink>,
    layout: &Arc<ColumnLayout>,
    st: &mut WorkerStatus,
) {
    let display = frame.clone();
    publish_with_display(frame, &display, translator, latest, log_tx, layout, st);
}

fn publish_with_display(
    frame: SampleFrame,
    display: &SampleFrame,
    translator: &Translator,
    latest: &ArcSwap<ParamSnapshot>,
    log_tx: &mut Option<SampleSink>,
    layout: &Arc<ColumnLayout>,
    st: &mut WorkerStatus,
) {
    latest.store(Arc::new(ParamSnapshot::from_frame(
        display,
        &translator.set,
        &translator.extra_status(),
    )));
    if let Some(tx) = log_tx {
        let (full, closed) = tx.send(frame, layout);
        st.dropped_samples += u64::from(full);
        if closed {
            *log_tx = None;
        }
    }
    st.total_samples += 1;
}

fn schema(translator: &Translator) -> Arc<ColumnLayout> {
    Arc::new(
        translator
            .set
            .params
            .iter()
            .map(|p| (p.def.name.clone(), p.def.unit.clone()))
            .collect(),
    )
}

fn sync_gauge_channels(gauges: &Mutex<Dashboard>, layout: &ColumnLayout, translator: &Translator) {
    let enabled: Vec<_> = translator.set.params.iter().map(|p| p.enabled).collect();
    gauges.lock().unwrap().set_channels(layout, &enabled);
}

fn invalidate_gauge_poll(gauges: &Mutex<Dashboard>, push: &DynamicPushV2, translator: &Translator) {
    let now = Instant::now();
    let fresh = push.fresh(translator, now);
    gauges.lock().unwrap().observe_frame(now, |i| {
        (!fresh.iter().any(|&(col, _)| col == i)).then_some(f64::NAN)
    });
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    phy: Option<Box<dyn Phy>>,
    translator: &mut Translator,
    interface: &str,
    sample_interval_ms: u64,
    mut log_tx: Option<SampleSink>,
    cmd_rx: Receiver<WorkerCommand>,
    latest: Arc<ArcSwap<ParamSnapshot>>,
    status: Arc<ArcSwap<WorkerStatus>>,
    ramtune_store: Arc<ArcSwap<RamTuneSnapshot>>,
    shutdown: Arc<AtomicBool>,
    mut logger: Option<LoggerDef>,
    columns: Arc<Mutex<Vec<(String, String)>>>,
    markers: Arc<MarkerPort>,
    gauges: Arc<Mutex<Dashboard>>,
    wideband: Arc<crate::wideband::Wideband>,
    analysis: Arc<crate::wideband_analysis::Control>,
) {
    // no adapter is attached at startup: the user connects one (mock
    // is just another driver) before anything can touch a bus
    let mut client: Option<SsmCan> = phy.map(|p| SsmCan::new(p, Endpoint::Ecu));
    if let Some(c) = client.as_mut() {
        if let Err(e) = c.initialize() {
            log::warn!("startup phy initialize failed: {e}");
        }
    }
    let mut layout = schema(translator);
    *columns.lock().unwrap() = (*layout).clone();
    sync_gauge_channels(&gauges, &layout, translator);
    let mut st = WorkerStatus {
        target_sample_hz: (1000 / sample_interval_ms.max(1)) as u32,
        interface: interface.to_string(),
        ..WorkerStatus::default()
    };
    let mut running = false;
    #[cfg(windows)]
    let mut poll_timer = None;
    #[cfg(windows)]
    let mut last_identify: Option<Instant> = None;
    let mut replan_pending = false;
    let mut consecutive_timeouts: u32 = 0;
    let start = markers.epoch;
    let mut marker_tracker = SwitchTracker::default();
    let mut next_marker_test = Instant::now();
    let mut last_cycle: Option<Instant> = None;
    let mut hz_ema: f64 = 0.0;
    // MerpMod RAM live-tune engine (created lazily on first command)
    let mut lt: Option<MerpModLiveTune> = None;
    let mut lt_names: BTreeMap<u32, String> = BTreeMap::new();
    let mut rt = RamTuneSnapshot {
        window_start: DEFAULT_START_ADDR,
        window_end: DEFAULT_END_ADDR,
        ..Default::default()
    };
    let mut push_rx = false;
    let mut last_a8: Option<SampleFrame> = None;
    let mut external = crate::wideband::Columns::new(analysis);
    let mut push2 = DynamicPushV2::default();
    let mut next_a8 = Instant::now();
    let mut push_rate_start = None;
    let mut push2_rate_win: Option<(Instant, u64)> = None;

    while !shutdown.load(Ordering::Relaxed) {
        // ---- commands (drained between cycles; never contended) ----
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WorkerCommand::Start => running = true,
                WorkerCommand::Stop => {
                    external.reset();
                    running = false;
                    gauges.lock().unwrap().clear();
                    marker_tracker.reset(&markers);
                    push2.invalidate();
                    last_a8 = None;
                }
                WorkerCommand::ConfigureDynamicPushV2 {
                    channels,
                    deadline,
                    reply,
                } => {
                    let previous = push2.status.selected.clone();
                    let result = if Instant::now() >= deadline {
                        Err(Error::Timeout)
                    } else if !channels.is_empty() && (!st.connected || !push2.status.capable) {
                        Err(Error::Config(
                            "ECU has not advertised the matching push v2 catalog".into(),
                        ))
                    } else {
                        push2.configure(channels, translator)
                    };
                    if result.is_ok() && previous != push2.status.selected {
                        sync_gauge_channels(&gauges, &layout, translator);
                        gauges.lock().unwrap().observe_frame(Instant::now(), |i| {
                            previous
                                .iter()
                                .chain(&push2.status.selected)
                                .any(|(name, _)| name == &layout[i].0)
                                .then_some(f64::NAN)
                        });
                    }
                    st.dynamic_push_v2 = push2.status.clone();
                    if !push2.status.active {
                        st.push_hz = 0.0;
                        push2_rate_win = None;
                    }
                    status.store(Arc::new(st.clone()));
                    let _ = reply.send(result);
                }
                WorkerCommand::SetParamEnabled { name, enabled } => {
                    if crate::wideband_analysis::managed(&name) {
                        continue;
                    }
                    if (enabled
                        || !push2
                            .status
                            .selected
                            .iter()
                            .any(|(n, _)| n.eq_ignore_ascii_case(&name)))
                        && translator.set_param_enabled(&name, enabled)
                    {
                        replan_pending = true;
                    }
                }
                WorkerCommand::SetPollRows { names, enabled } => {
                    for pr in &mut translator.set.params {
                        if !pr.def.virtual_src && names.contains(&pr.def.name) {
                            let on = enabled || push2.status.selected.iter().any(|(n, _)| n == &pr.def.name);
                            replan_pending |= pr.enabled != on;
                            pr.enabled = on;
                        }
                    }
                }
                WorkerCommand::ApplyParamSelection { names } => {
                    let want: std::collections::HashSet<&str> =
                        names.iter().map(|n| n.as_str()).collect();
                    let mut changed = false;
                    for pr in translator.set.params.iter_mut() {
                        if pr.def.virtual_src {
                            continue; // synthetic columns are not pollable
                        }
                        let on = want.contains(pr.def.name.as_str())
                            || push2.status.selected.iter().any(|(n, _)| n == &pr.def.name);
                        if pr.enabled != on {
                            pr.enabled = on;
                            changed = true;
                        }
                    }
                    if changed {
                        replan_pending = true;
                    }
                }
                WorkerCommand::Unlock => {
                    match client.as_mut().map(|c| c.unlock(KEYMAT_A2TB000N_CAN)) {
                        Some(Ok(())) => st.security_unlocked = true,
                        Some(Err(e)) => {
                            st.security_unlocked = false;
                            log::warn!("unlock failed: {e}");
                        }
                        None => log::warn!("unlock: no adapter connected"),
                    }
                }
                WorkerCommand::BackupMockFlash {
                    profile,
                    expected_ecu_id,
                    connection_epoch,
                    deadline,
                    reply,
                } => {
                    let result = match client.as_mut() {
                        Some(c) if st.connected && c.supports_mock_flash() => {
                            if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                                || st.connection_epoch != connection_epoch
                            {
                                Err(Error::Config("mock flash backup target changed".into()))
                            } else if running {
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
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::BackupEcuFlash {
                    profile,
                    expected_ecu_id,
                    connection_epoch,
                    progress,
                    deadline,
                    reply,
                } => {
                    let result = match client.as_mut() {
                        Some(c) if st.connected && c.supports_denso_backup(profile) => {
                            if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                                || st.connection_epoch != connection_epoch
                            {
                                Err(Error::Config("physical flash backup target changed".into()))
                            } else if running {
                                Err(Error::Config(
                                    "stop logging before starting a physical flash backup".into(),
                                ))
                            } else {
                                c.backup_ecu_flash(profile, &progress, deadline)
                            }
                        }
                        _ => Err(Error::Config(
                            "physical flash backup unsupported; no backup traffic sent".into(),
                        )),
                    };
                    // Record the completed backup as write-gate evidence
                    // (SPEC §14.3): only a SUCCESSFUL full read on the
                    // current epoch satisfies the fresh-backup gate.
                    if profile.spec().writable && let Ok(img) = &result {
                        use sha2::{Digest, Sha256};
                        let mut h = Sha256::new();
                        h.update(img);
                        let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
                        log::info!(
                            "denso backup complete: {} bytes sha256 {sha}",
                            img.len()
                        );
                        st.denso_last_backup = Some(rt_core::snapshot::BackupRecord {
                            connection_epoch: st.connection_epoch,
                            sha256: sha,
                            size: img.len() as u64,
                            unix_ms: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0),
                        });
                    }
                    st.merpmod = Default::default();
                    // the kernel suspends the SSM application and its RAM;
                    // whatever the outcome, drop app-level session state and
                    // re-probe the link (the ECU may still be in kernel mode
                    // until power-cycled)
                    ramtune_invalidate(&mut lt, &mut lt_names, &mut rt, None);
                    ramtune_store.store(Arc::new(rt.clone()));
                    st.security_unlocked = false;
                    if let Some(c) = client.as_mut() {
                        match c.ecu_init() {
                            Ok(_) => {
                                if c.ecu_id.as_ref() != Some(&st.ecu_id) {
                                    st.vehicle_info = None;
                                }
                                st.ecu_id = c.ecu_id.clone().unwrap_or_default();
                                st.mock_flash_backup = c.supports_mock_flash();
                                st.denso_backup = c.denso_backup_profile().map(|s| s.name);
                            }
                            Err(e) => {
                                c.ecu_id = None;
                                st.ecu_id.clear();
                                st.vehicle_info = None;
                                st.denso_backup = None;
                                log::warn!(
                                    "ECU unresponsive after flash backup ({e}); if it is still in kernel mode, power-cycle the ECU (ignition off, then on) to restore the application"
                                );
                            }
                        }
                    }
                    let _ = reply.send(result);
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
                    // Independent worker-side gates (the registry layer
                    // applied its own before queueing this command).
                    let spec = profile.spec();
                    let result = match client.as_mut() {
                        Some(c)
                            if st.connected && spec.writable && c.supports_denso_backup(profile) =>
                        {
                            if c.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                                || st.connection_epoch != connection_epoch
                            {
                                Err(Error::Config("physical flash write target changed".into()))
                            } else if running {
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
                                match crate::ssm_can::denso_write::a2tb_quad_checksum(&image) {
                                    None => Err(Error::Config(
                                        "image too small for the profile checksum rule".into(),
                                    )),
                                    Some((false, stored, required)) => Err(Error::Config(format!(
                                        "image quad checksum does not close: stored {stored:08X}, required {required:08X}; refusing to write"
                                    ))),
                                    Some((true, _, _)) => {
                                        // A prior read is NOT required to
                                        // write: with no backup on record the
                                        // write proceeds (the agent layer
                                        // warns about the missing recovery
                                        // source). restore_ecu_flash keeps
                                        // its own backup gate.
                                        c.flash_ecu_image(
                                            profile,
                                            &image,
                                            dry_run,
                                            allow_low_voltage,
                                            &progress,
                                            deadline,
                                        )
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
                    // Same post-kernel teardown as backup: the kernel
                    // (old or rewritten app) decides what ecu_init sees.
                    st.merpmod = Default::default();
                    ramtune_invalidate(&mut lt, &mut lt_names, &mut rt, None);
                    ramtune_store.store(Arc::new(rt.clone()));
                    st.security_unlocked = false;
                    if let Some(c) = client.as_mut() {
                        match c.ecu_init() {
                            Ok(_) => {
                                if c.ecu_id.as_ref() != Some(&st.ecu_id) {
                                    st.vehicle_info = None;
                                }
                                st.ecu_id = c.ecu_id.clone().unwrap_or_default();
                                st.mock_flash_backup = c.supports_mock_flash();
                                st.denso_backup = c.denso_backup_profile().map(|s| s.name);
                            }
                            Err(e) => {
                                c.ecu_id = None;
                                st.ecu_id.clear();
                                st.vehicle_info = None;
                                st.denso_backup = None;
                                log::warn!(
                                    "ECU unresponsive after flash write ({e}); if it is still in kernel mode, power-cycle the ECU (ignition off, then on) to start the written application"
                                );
                            }
                        }
                    }
                    let _ = reply.send(result);
                }
                WorkerCommand::ReadFlashSpans {
                    expected_rom_id,
                    spans,
                    deadline,
                    reply,
                } => {
                    let result = match client.as_mut() {
                        Some(c) if st.connected => {
                            read_flash_spans(c, expected_rom_id, spans, deadline)
                        }
                        _ => Err(Error::Other("no ECU connected".into())),
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::ReadActiveDtcs {
                    expected_ecu_id,
                    connection_epoch,
                    selection_epoch,
                    deadline,
                    reply,
                } => {
                    let result = match client.as_mut() {
                        Some(c)
                            if st.connected
                                && !expected_ecu_id.is_empty()
                                && c.ecu_id.as_deref() == Some(expected_ecu_id.as_str())
                                && st.connection_epoch == connection_epoch =>
                        {
                            if st.obd_candidate && running {
                                Err(Error::Other(
                                    "Stop logging before scanning active and stored DTCs.".into(),
                                ))
                            } else if push2.negotiating() {
                                Err(Error::Other(
                                    "active DTC read unavailable during Push v2 negotiation".into(),
                                ))
                            } else {
                                #[cfg(windows)]
                                if let Some(identified_at) = last_identify.take()
                                    && !c.paced()
                                {
                                    thread::sleep(
                                        Duration::from_millis(100)
                                            .saturating_sub(identified_at.elapsed()),
                                    );
                                }
                                read_active_dtcs(
                                    c,
                                    logger.as_ref(),
                                    &st,
                                    deadline,
                                    selection_epoch.clone(),
                                )
                                .and_then(|codes| {
                                    if selection_epoch.0.load(Ordering::Acquire)
                                        != selection_epoch.1
                                    {
                                        return Err(Error::Other(
                                            "selected vehicle changed during scan".into(),
                                        ));
                                    }
                                    // Same worker command: a clear or reconnect cannot split the scan.
                                    Ok((codes, scan_stored(c, running, deadline)))
                                })
                            }
                        }
                        _ => Err(Error::Other(
                            "active DTC target changed or is not identified".into(),
                        )),
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::StoredDiagnostic {
                    operation,
                    expected_ecu_id,
                    connection_epoch,
                    confirmed,
                    deadline,
                    reply,
                } => {
                    let result = (|| {
                        if !st.connected {
                            return Err(Error::Other(
                                "stored diagnostics require a connected ECU".into(),
                            ));
                        }
                        let client = client
                            .as_mut()
                            .ok_or_else(|| Error::Other("no adapter connected".into()))?;
                        if expected_ecu_id.is_empty()
                            || client.ecu_id.as_deref() != Some(expected_ecu_id.as_str())
                            || st.connection_epoch != connection_epoch
                        {
                            return Err(Error::Other("diagnostic target changed; refresh worker status and confirm again".into()));
                        }
                        if operation.mutates() && !confirmed {
                            return Err(Error::Other(
                                "diagnostic mutation requires explicit confirmation".into(),
                            ));
                        }
                        if !st.simulated_diagnostics {
                            if running {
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
                    })();
                    let _ = reply.send(result);
                }
                WorkerCommand::ReadRamBlock {
                    address,
                    length,
                    expected_ecu_id,
                    deadline,
                    reply,
                } => {
                    let result = match client.as_mut() {
                        Some(_)
                            if st.connected
                                && (expected_ecu_id != RAM_SNAPSHOT_ECU
                                    || st.ecu_id != expected_ecu_id) =>
                        {
                            Err(Error::Other(
                                "RAM snapshot requires the identified A2TB000N ECU (52125A5007)"
                                    .into(),
                            ))
                        }
                        Some(_) if st.connected && push2.negotiating() => Err(Error::Other(
                            "RAM snapshot unavailable during Push v2 negotiation".into(),
                        )),
                        Some(c) if st.connected => read_ram_block(c, address, length, deadline),
                        _ => Err(Error::Other("no ECU connected".into())),
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::RamTuneInit => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Init,
                    );
                }
                WorkerCommand::RamTuneProbe {
                    expected_rom_id,
                    reply,
                } => {
                    let result = if !st.connected || client.is_none() {
                        Ok(None)
                    } else if let Some((id_addr, expected)) = expected_rom_id {
                        match client
                            .as_mut()
                            .unwrap()
                            .read_consecutive(id_addr, expected.len())
                        {
                            Ok(actual) if actual != expected => {
                                // Connected ECU ROM does not match the open ROM:
                                // clear any stale RAM-tune state and skip all RAM-tune checks.
                                ramtune_invalidate(&mut lt, &mut lt_names, &mut rt, None);
                                ramtune_store.store(Arc::new(rt.clone()));
                                Ok(None)
                            }
                            Ok(_) => {
                                ramtune_handle(
                                    &mut client,
                                    &mut st,
                                    &mut lt,
                                    &mut lt_names,
                                    &mut rt,
                                    RtOp::Probe,
                                );
                                ramtune_store.store(Arc::new(rt.clone()));
                                if let Some(err) = rt.last_error.clone() {
                                    Err(Error::Other(err))
                                } else {
                                    Ok(Some(rt.clone()))
                                }
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        ramtune_handle(
                            &mut client,
                            &mut st,
                            &mut lt,
                            &mut lt_names,
                            &mut rt,
                            RtOp::Probe,
                        );
                        ramtune_store.store(Arc::new(rt.clone()));
                        if let Some(err) = rt.last_error.clone() {
                            Err(Error::Other(err))
                        } else {
                            Ok(Some(rt.clone()))
                        }
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::RamTunePullSnapshot { reply } => {
                    let before = rt.pull_seq;
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Init,
                    );
                    ramtune_store.store(Arc::new(rt.clone()));
                    let result = if rt.supported && rt.pull_seq != before {
                        Ok(rt.clone())
                    } else {
                        Err(Error::Other(
                            rt.last_error
                                .clone()
                                .unwrap_or_else(|| "RAM-tune pull did not complete".into()),
                        ))
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::RamTuneBarrier { reply } => {
                    ramtune_store.store(Arc::new(rt.clone()));
                    let _ = reply.send(rt.clone());
                }
                WorkerCommand::RamTuneAdopt {
                    connection_epoch,
                    pull_seq,
                    tables,
                    reply,
                } => {
                    let result = if st.connected
                        && st.connection_epoch == connection_epoch
                        && rt.for_connection(&st)
                        && rt.directory_verified()
                        && rt.pull_seq == pull_seq
                        && let Some(l) = lt.as_mut().filter(|l| {
                            !l.needs_pull() && !l.state().contains(LiveTuneState::WRITE_PENDING)
                        }) {
                        let allocated = l.rom_addresses();
                        for (name, rom_addr, bytes) in tables {
                            if allocated.contains(&rom_addr) {
                                l.register_table(RamTable::new(rom_addr, bytes));
                                lt_names.insert(rom_addr, name);
                            }
                        }
                        ramtune_publish(l, &lt_names, &mut rt);
                        ramtune_store.store(Arc::new(rt.clone()));
                        Ok(rt.clone())
                    } else {
                        Err(Error::Config("RAM-tune connection or directory changed during adoption; refresh again".into()))
                    };
                    let _ = reply.send(result);
                }
                WorkerCommand::RamTuneRegister {
                    name,
                    rom_addr,
                    rom_bytes,
                } => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Register {
                            name,
                            rom_addr,
                            rom_bytes,
                        },
                    );
                }
                WorkerCommand::RamTuneAllocate { rom_addr } => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Allocate { rom_addr },
                    );
                }
                WorkerCommand::RamTuneActivate { rom_addr } => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Activate { rom_addr },
                    );
                }
                WorkerCommand::RamTuneUpdate { rom_addr, bytes } => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::Update { rom_addr, bytes },
                    );
                }
                WorkerCommand::RamTunePatchCells { rom_addr, patches } => {
                    ramtune_handle(
                        &mut client,
                        &mut st,
                        &mut lt,
                        &mut lt_names,
                        &mut rt,
                        RtOp::PatchCells { rom_addr, patches },
                    );
                }
                WorkerCommand::Connect { phy, label } => {
                    gauges.lock().unwrap().clear();
                    marker_tracker.reset(&markers);
                    markers.switches.store(Arc::default());
                    // one adapter at a time: attaching replaces (drops)
                    // whatever was connected; any ECU state from the old
                    // PHY (security, ecu id, RAM-tune window) is stale
                    push2.reset();
                    push_rx = false;
                    push2_rate_win = None;
                    st.push_hz = 0.0;
                    last_a8 = None;
                    client = Some(SsmCan::new(phy, Endpoint::Ecu));
                    st.interface = label.clone();
                    st.connected = false;
                    st.vehicle_info = None;
                    st.simulated_diagnostics = false;
                    st.obd_candidate = false;
                    st.mock_flash_backup = false;
                    st.denso_backup = None;
                    st.security_unlocked = false;
                    st.ecu_id.clear();
                    lt = None;
                    lt_names.clear();
                    rt = RamTuneSnapshot {
                        window_start: DEFAULT_START_ADDR,
                        window_end: DEFAULT_END_ADDR,
                        ..Default::default()
                    };
                    ramtune_store.store(Arc::new(rt.clone()));
                    consecutive_timeouts = 0;
                    // connecting IS the link-up gesture: establish the
                    // session now so the UI shows connected without
                    // also needing Start (logging stays a separate act)
                    if let Some(c) = client.as_mut() {
                        match c.initialize().and_then(|()| c.ecu_init()) {
                            Ok(_) => {
                                st.connected = true;
                                #[cfg(windows)]
                                {
                                    last_identify = Some(Instant::now());
                                }
                                st.ecu_id = c.ecu_id.clone().unwrap_or_default();
                                st.simulated_diagnostics = c.diagnostic_fixture().is_some();
                                st.obd_candidate = c.obd_candidate();
                                st.mock_flash_backup = c.supports_mock_flash();
                                st.denso_backup = c.denso_backup_profile().map(|s| s.name);
                                let ecu = st.ecu_id.clone();
                                let cal = connection_cal(c, &ecu);
                                st.vehicle_info = c.vehicle_info();
                                upgrade_logger_defs_for_ecu(&mut logger, &ecu, cal.as_deref());
                                apply_logger_defs(&logger, &ecu, translator, &columns, &mut st);
                                markers
                                    .switches
                                    .store(Arc::new(active_switches(logger.as_ref(), &ecu)));
                                push_rx = subscribe_push_v2(c);
                                st.connection_epoch += 1;
                                probe_merpmod(c, &mut st, cal.as_deref());
                                external.sync(&wideband, translator, &st);
                                layout = schema(translator);
                                *columns.lock().unwrap() = (*layout).clone();
                                sync_gauge_channels(&gauges, &layout, translator);
                            }
                            Err(e) => log::warn!("connect {label}: bus bring-up failed: {e}"),
                        }
                    }
                    st.state = if st.connected {
                        "ATTACHED"
                    } else {
                        "CONNECT_RETRY"
                    };
                    log::info!("adapter connected: {label}");
                }
                WorkerCommand::Disconnect => {
                    gauges.lock().unwrap().clear();
                    marker_tracker.reset(&markers);
                    markers.switches.store(Arc::default());
                    // detach fully: the PHY is dropped (cable closed),
                    // no path to a bus remains while disconnected
                    push2.reset();
                    push_rx = false;
                    push2_rate_win = None;
                    st.push_hz = 0.0;
                    last_a8 = None;
                    client = None;
                    st.connected = false;
                    st.vehicle_info = None;
                    st.simulated_diagnostics = false;
                    st.obd_candidate = false;
                    st.mock_flash_backup = false;
                    st.denso_backup = None;
                    st.security_unlocked = false;
                    st.ecu_id.clear();
                    st.interface = String::new();
                    lt = None;
                    lt_names.clear();
                    rt = RamTuneSnapshot {
                        window_start: DEFAULT_START_ADDR,
                        window_end: DEFAULT_END_ADDR,
                        ..Default::default()
                    };
                    ramtune_store.store(Arc::new(rt.clone()));
                    consecutive_timeouts = 0;
                    st.state = if running { "NO_ADAPTER" } else { "STOPPED" };
                    log::info!("adapter disconnected");
                }
                WorkerCommand::Shutdown => {
                    gauges.lock().unwrap().clear();
                    return;
                }
            }
        }

        if external.sync(&wideband, translator, &st) {
            layout = schema(translator);
            *columns.lock().unwrap() = (*layout).clone();
            latest.store(Arc::new(ParamSnapshot::default()));
            last_a8 = None;
            replan_pending = true;
        }
        // Publish exact logging selection even when stopped. Replan before
        // decoding again so neither gauges nor logging use the previous plan.
        if replan_pending {
            external.reset();
            translator.replan();
            sync_gauge_channels(&gauges, &layout, translator);
            replan_pending = false;
        }

        #[cfg(windows)]
        {
            // Keep the higher timer resolution only while a real, unpaced
            // link is actively collecting. Dropping the guard releases it.
            if running && client.as_ref().is_some_and(|c| !c.paced()) {
                poll_timer.get_or_insert_with(crate::poll_timer::PollTimer::request);
            } else {
                poll_timer = None;
            }
        }

        if running {
            if let Some(client) = client.as_mut() {
                // ---- connect on demand, self-heal after lost comms ----
                if !st.connected {
                    match client.ecu_init() {
                        Ok(_) => {
                            st.connected = true;
                            #[cfg(windows)]
                            {
                                last_identify = Some(Instant::now());
                            }
                            st.ecu_id = client.ecu_id.clone().unwrap_or_default();
                            st.simulated_diagnostics = client.diagnostic_fixture().is_some();
                            st.obd_candidate = client.obd_candidate();
                            st.mock_flash_backup = client.supports_mock_flash();
                            st.denso_backup = client.denso_backup_profile().map(|s| s.name);
                            st.state = "LOGGING";
                            consecutive_timeouts = 0;
                            let ecu = st.ecu_id.clone();
                            let cal = connection_cal(client, &ecu);
                            st.vehicle_info = client.vehicle_info();
                            upgrade_logger_defs_for_ecu(&mut logger, &ecu, cal.as_deref());
                            apply_logger_defs(&logger, &ecu, translator, &columns, &mut st);
                            markers
                                .switches
                                .store(Arc::new(active_switches(logger.as_ref(), &ecu)));
                            push_rx = subscribe_push_v2(client);
                            st.connection_epoch += 1;
                            probe_merpmod(client, &mut st, cal.as_deref());
                            external.sync(&wideband, translator, &st);
                            layout = schema(translator);
                            *columns.lock().unwrap() = (*layout).clone();
                            sync_gauge_channels(&gauges, &layout, translator);
                            last_a8 = None;
                        }
                        Err(e) => {
                            st.state = "RETRY_CONNECT";
                            log::warn!("ecu_init failed: {e}");
                            thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    }
                }

                // ---- one poll cycle ----
                #[cfg(windows)]
                if let Some(identified_at) = last_identify.take() {
                    if !client.paced() {
                        // The first poll can time out if sent immediately after
                        // identify at the faster host cadence. Settle only once
                        // per identification, not between samples.
                        let remaining =
                            Duration::from_millis(100).saturating_sub(identified_at.elapsed());
                        if !remaining.is_zero() {
                            thread::sleep(remaining);
                        }
                    }
                }
                let was_negotiating = push2.negotiating();
                push2.drive(client, true, Instant::now());
                let negotiating = push2.negotiating();
                let now = Instant::now();
                if was_negotiating && !negotiating {
                    // An aborted attempt must give ordinary polling a turn before retry.
                    next_a8 = now;
                }
                // No ordinary parameters or status bytes requested: stay on
                // the raw receive path instead of issuing an address-less A8.
                // Otherwise defer A8 only during this upload/confirmation attempt;
                // a blocking ISO-TP transaction can hide an already queued sample.
                let marker = marker_tracker.resolve(&markers, &st.ecu_id, st.connected);
                translator.set_auxiliary_address(marker.as_ref().map(|s| s.address()));
                let addrs = translator.request_addrs();
                if !negotiating && !addrs.is_empty() && (!push2.selected() || now >= next_a8) {
                    next_a8 = now + Duration::from_millis(sample_interval_ms.max(10));
                    let count = addrs.len();
                    let mut phase = "transmit";
                    let result = client.read_addresses_with_phase(addrs, &mut phase);
                    match result {
                        Ok(data) => {
                            consecutive_timeouts = 0;
                            let observed_at = Instant::now();
                            let t_micros = observed_at.duration_since(start).as_micros() as i64;
                            if let Some(marker) = marker {
                                let raw = addrs
                                    .binary_search(&marker.address())
                                    .ok()
                                    .and_then(|i| data.get(i).copied());
                                marker_tracker.observe(&markers, &marker, raw, t_micros);
                            }
                            if let Some(outcome) = translator.decode(&data, t_micros) {
                                for (id, active) in &outcome.dtc_events {
                                    log::info!(
                                        "DTC {} {}",
                                        id,
                                        if *active { "ACTIVE" } else { "clear" }
                                    );
                                }
                                let mut frame = outcome.frame;
                                external.merge(&wideband, observed_at, &mut frame, &gauges);
                                last_a8 = Some(frame.clone());
                                if push2.selected() {
                                    // Poll rows carry only observations from this poll. Push
                                    // columns fall back individually if their data expires.
                                    let fresh = push2.fresh(translator, observed_at);
                                    // A held Push value is useful for the numeric dashboard, but
                                    // is not a fresh observation or evidence for debounce.
                                    gauges.lock().unwrap().observe_frame(observed_at, |i| {
                                        (!external.contains(i) && !fresh.iter().any(|&(col, _)| col == i))
                                            .then(|| frame.values[i])
                                    });
                                    let mut display = last_a8.as_ref().unwrap().clone();
                                    for (i, v) in fresh {
                                        frame.values[i] = f64::NAN;
                                        display.values[i] = v;
                                    }
                                    publish_with_display(
                                        frame,
                                        &display,
                                        translator,
                                        &latest,
                                        &mut log_tx,
                                        &layout,
                                        &mut st,
                                    );
                                } else {
                                    gauges.lock().unwrap().observe_frame(observed_at, |i| {
                                        frame.values.get(i).copied().filter(|_| !external.contains(i))
                                    });
                                    publish_sample(
                                        frame,
                                        translator,
                                        &latest,
                                        &mut log_tx,
                                        &layout,
                                        &mut st,
                                    );
                                }
                            } else {
                                invalidate_gauge_poll(&gauges, &push2, translator);
                            }
                        }
                        Err(e @ (Error::Timeout | Error::OpenPortTimeout)) => {
                            invalidate_gauge_poll(&gauges, &push2, translator);
                            marker_tracker.reset(&markers);
                            st.poll_timeouts += 1;
                            let detail = format!("A8 {phase} ({count} addresses): {e}");
                            if consecutive_timeouts == 0 {
                                log::debug!("{detail}");
                            }
                            st.last_poll_error = Some(detail);
                            consecutive_timeouts += 1;
                            // PyRRhic behavior: if the bus goes quiet, re-identify
                            // (the ECU may have reset or the cable been replugged)
                            if consecutive_timeouts >= 5 {
                                log::warn!(
                                    "{}; {consecutive_timeouts} consecutive timeouts, re-identifying",
                                    st.last_poll_error.as_deref().unwrap_or_default()
                                );
                                st.connected = false;
                                st.vehicle_info = None;
                                st.simulated_diagnostics = false;
                                st.obd_candidate = false;
                                st.mock_flash_backup = false;
                                st.denso_backup = None;
                                consecutive_timeouts = 0;
                            }
                        }
                        Err(e) => {
                            marker_tracker.reset(&markers);
                            st.write_errors += 1;
                            let detail = format!("A8 {phase} ({count} addresses): {e}");
                            log::warn!("{detail}");
                            st.last_poll_error = Some(detail);
                            st.connected = false;
                            st.vehicle_info = None;
                            st.simulated_diagnostics = false;
                            st.obd_candidate = false;
                            st.mock_flash_backup = false;
                            st.denso_backup = None;
                        }
                    }
                }

                if st.connected && push_rx {
                    for f in client
                        .take_broadcasts()
                        .into_iter()
                        .filter(|f| f.id == PUSH_DATA_ID)
                    {
                        let now = Instant::now();
                        if let Some(updates) = push2.receive(&f.data, true, now, translator) {
                            gauges.lock().unwrap().observe_frame(now, |i| {
                                updates
                                    .iter()
                                    .find(|&&(col, _)| col == i)
                                    .map(|&(_, value)| value)
                            });
                            let micros = now.duration_since(start).as_micros() as i64;
                            if let Some(mut frame) =
                                crate::dynamic_push_v2::sparse_row(updates, micros, layout.len())
                            {
                                let mut display = SampleFrame {
                                    t_micros: micros,
                                    values: last_a8.as_ref().map_or_else(
                                        || vec![f64::NAN; layout.len()].into_boxed_slice(),
                                        |last| last.values.clone(),
                                    ),
                                };
                                for (i, v) in push2.fresh(translator, now) {
                                    display.values[i] = v;
                                }
                                for (i, v) in updates {
                                    if i != usize::MAX {
                                        display.values[i] = v;
                                    }
                                }
                                external.merge(&wideband, now, &mut frame, &gauges);
                                external.copy_to_display(&frame, &mut display);
                                publish_with_display(
                                    frame,
                                    &display,
                                    translator,
                                    &latest,
                                    &mut log_tx,
                                    &layout,
                                    &mut st,
                                );
                            }
                        }
                    }
                }

                // Invalidate before the logger can re-identify the same cal ID.
                // That ID does not tell us whether RAM survived the disconnect.
                if !st.connected {
                    gauges.lock().unwrap().clear();
                    marker_tracker.reset(&markers);
                    markers.switches.store(Arc::default());
                    st.security_unlocked = false;
                    push2.reset_after_link_loss();
                    push_rx = false;
                    last_a8 = None;
                    ramtune_invalidate(&mut lt, &mut lt_names, &mut rt, None);
                    ramtune_store.store(Arc::new(rt.clone()));
                }
            } else {
                // Start pressed but no adapter attached: stay idle, the
                // Connect button (not Start) is what opens a bus
                st.state = "NO_ADAPTER";
                st.connected = false;
                st.vehicle_info = None;
                st.simulated_diagnostics = false;
                st.obd_candidate = false;
                st.mock_flash_backup = false;
                st.denso_backup = None;
            }
        } else if st.connected
            && push_rx
            && let Some(client) = client.as_mut()
        {
            let now = Instant::now();
            push2.drive(client, false, now);
            for f in client
                .take_broadcasts()
                .into_iter()
                .filter(|f| f.id == PUSH_DATA_ID)
            {
                push2.receive(&f.data, false, now, translator);
            }
        }
        // Stationary test (or marker-only REC) reads just the defined byte without starting logging.
        if !running {
            translator.set_auxiliary_address(None);
            if Instant::now() >= next_marker_test {
                next_marker_test = Instant::now() + Duration::from_millis(50);
                if let Some(marker) = marker_tracker.resolve(&markers, &st.ecu_id, st.connected)
                    && let Some(client) = client.as_mut()
                {
                    let raw = client
                        .read_addresses_raw(&[marker.address()])
                        .ok()
                        .filter(|data| data.len() == 1)
                        .map(|data| data[0]);
                    marker_tracker.observe(&markers, &marker, raw, markers.now_micros());
                }
            }
        }
        push2.update_status(translator, Instant::now());
        st.dynamic_push_v2 = push2.status.clone();
        st.poll_addresses = if st.connected {
            translator.request_addrs().len()
        } else {
            0
        };

        // ---- status + pacing ----
        // the rate EMA tracks poll cycles only while running: idle
        // iterations (and the command-woken first cycle after Start)
        // are not poll cycles and would skew the estimate
        let push_paced = running
            && (push2.selected() || (st.connected && translator.request_addrs().is_empty()));
        if push_paced {
            let now = Instant::now();
            let (start, count) = *push_rate_start.get_or_insert((now, st.total_samples));
            let dt = now.duration_since(start);
            if dt >= Duration::from_millis(250) {
                st.actual_sample_hz = (st.total_samples - count) as f64 / dt.as_secs_f64();
                push_rate_start = Some((now, st.total_samples));
            }
        } else if running {
            push_rate_start = None;
            if let Some(prev) = last_cycle {
                let cycle_us = prev.elapsed().as_micros() as f64;
                if cycle_us > 0.0 {
                    let inst = 1_000_000.0 / cycle_us;
                    hz_ema = if hz_ema == 0.0 {
                        inst
                    } else {
                        hz_ema * 0.9 + inst * 0.1
                    };
                    st.actual_sample_hz = hz_ema;
                }
            }
        }
        // dynamic push v2: the real push stream is 0x643 sample frames;
        // rate = validly decoded frames over the same window pattern.
        if running && st.connected && push2.status.active {
            let now = Instant::now();
            let total = push2.status.frames;
            match push2_rate_win {
                Some((start, count)) if total >= count => {
                    let dt = now.duration_since(start);
                    if dt >= Duration::from_millis(250) {
                        st.push_hz = (total - count) as f64 / dt.as_secs_f64();
                        push2_rate_win = Some((now, total));
                    }
                }
                _ => push2_rate_win = Some((now, total)),
            }
        } else {
            push2_rate_win = None;
            st.push_hz = 0.0;
        }
        last_cycle = Some(Instant::now());
        if running != st.running {
            st.running = running;
            hz_ema = 0.0; // seed the rate estimate fresh on transition
            if !running {
                push_rate_start = None;
                st.state = "STOPPED";
                st.actual_sample_hz = 0.0;
            }
        }
        // an unpaced PHY (the real OpenPort) is adapter-bound: every
        // cycle already costs a full blocking ISO-TP transaction, so
        // any sleep here would cap the link below what the hardware
        // can do. target_sample_hz=0 tells the UI to show the
        // measured rate as the whole story.
        let free_run = running && !push_paced && client.as_ref().is_some_and(|c| !c.paced());
        st.target_sample_hz = if free_run {
            0
        } else {
            (1000 / sample_interval_ms.max(1)) as u32
        };
        status.store(Arc::new(st.clone()));
        ramtune_store.store(Arc::new(rt.clone()));

        // pace to the target rate; wake promptly on new commands.
        // free_run skips the sleep while logging (the transactions
        // themselves pace the loop) but an idle/stopped loop still
        // paces, so we never busy-spin waiting for a command.
        if !free_run {
            let due = last_cycle.unwrap()
                + Duration::from_millis(if push_paced { 2 } else { sample_interval_ms });
            while Instant::now() < due {
                // never consume here — the drain at the top of the main
                // loop owns command handling
                if shutdown.load(Ordering::Relaxed) || !cmd_rx.is_empty() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// B7 MerpMod RAM-tune writer (`write_ramtune`). Bench A2TB000N: the
/// OEM B0 block write is never answered over CAN, so all livatune push
/// traffic goes through the patch's 0xB7 service, which is NOT security
/// gated — it answers or stays silent. The 0x27 seed/key retry loop is
/// kept only as belt-and-braces in case a future ECU NAKs B7 with a
/// security code; B7's own NAKs (0x13 malformed, 0x22 window/verify)
/// fail fast.
fn write_ram(client: &mut SsmCan, addr: u32, data: &[u8]) -> Result<()> {
    for attempt in 0..3 {
        match client.write_ramtune(addr, data) {
            Ok(()) => return Ok(()),
            Err(Error::Nak { code, .. })
                if code == NAK_SECURITY_DENIED || code == NAK_INVALID_KEY =>
            {
                if attempt == 2 {
                    return Err(Error::Security("write still denied after 3 unlocks".into()));
                }
                client.unlock(KEYMAT_A2TB000N_CAN)?;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// MerpMod RAM live-tune hosting
//
// The worker is the single owner of the livatune engine on the bus thread.
// UI / AI layers only mutate state through WorkerCommands and read the
// published RamTuneSnapshot — the allocate → load → run-from-RAM ordering
// is enforced by livatune itself (stage_activation rejects unallocated
// tables), so no caller can skip a step.
// ---------------------------------------------------------------------------

enum RtOp {
    Init,
    Probe,
    Register {
        name: String,
        rom_addr: u32,
        rom_bytes: Vec<u8>,
    },
    Allocate {
        rom_addr: u32,
    },
    Activate {
        rom_addr: u32,
    },
    Update {
        rom_addr: u32,
        bytes: Vec<u8>,
    },
    PatchCells {
        rom_addr: u32,
        patches: Vec<(usize, Vec<u8>)>,
    },
}

/// Resolve bounds from the running firmware, not the open ROM or SSM ECU ID.
/// Inspect the B7 dispatch entry too: default-off images can share the cal ID.
fn ramtune_window(client: &mut SsmCan) -> Result<(u32, u32)> {
    let cal = client.read_consecutive(0x2000, 8)?;
    let (dispatch, handler, expected) = match cal.as_slice() {
        b"A2TBAM16" => (0x93F4C, 0xEFB00u32, (DEFAULT_START_ADDR, DEFAULT_END_ADDR)),
        b"A2UIAM16" => (0x8F6BC, 0xFF9E0u32, (0xFFB974, 0xFFBD00)),
        _ => {
            return Err(Error::Other(
                "unsupported MerpMod RAM-tune calibration ID".into(),
            ));
        }
    };
    if client.read_consecutive(dispatch, 4)? != handler.to_be_bytes() {
        return Err(Error::Other(
            "MerpMod RAM-tune B7 handler is not installed for this profile".into(),
        ));
    }
    // Reviewed B7 layouts store two adjacent big-endian window literals
    // at +0xF8. Refuse a different layout instead of guessing a window.
    let pool = client.read_consecutive(handler + 0xF8, 8)?;
    let bounds = (
        u32::from_be_bytes(pool[..4].try_into().unwrap()),
        u32::from_be_bytes(pool[4..].try_into().unwrap()),
    );
    if bounds != expected {
        return Err(Error::Other(
            "running B7 RAM window does not match the reviewed profile".into(),
        ));
    }
    Ok(bounds)
}

fn ramtune_invalidate(
    lt: &mut Option<MerpModLiveTune>,
    names: &mut BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
    last_error: Option<String>,
) {
    *lt = None;
    names.clear();
    *rt = RamTuneSnapshot {
        probed: last_error.is_some(),
        pull_seq: rt.pull_seq,
        connection_epoch: rt.connection_epoch,
        last_error,
        ..Default::default()
    };
}

fn ramtune_handle(
    client: &mut Option<SsmCan>,
    st: &mut WorkerStatus,
    lt: &mut Option<MerpModLiveTune>,
    names: &mut BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
    op: RtOp,
) {
    let Some(client) = client.as_mut() else {
        if !matches!(op, RtOp::Probe) {
            rt.last_error = Some("no adapter connected".into());
        }
        return;
    };
    // the bus must be connected before touching the window
    if !st.connected {
        if matches!(op, RtOp::Probe) {
            return;
        }
        ramtune_invalidate(lt, names, rt, None);
        match client.ecu_init() {
            Ok(_) => {
                st.connected = true;
                st.connection_epoch += 1;
                st.ecu_id = client.ecu_id.clone().unwrap_or_default();
                st.vehicle_info = client.vehicle_info();
                st.simulated_diagnostics = client.diagnostic_fixture().is_some();
                st.obd_candidate = client.obd_candidate();
                st.mock_flash_backup = client.supports_mock_flash();
                st.denso_backup = client.denso_backup_profile().map(|s| s.name);
                if st.ecu_id == "52125A5007" && !st.simulated_diagnostics {
                    let cal = client.read_consecutive(0x2000, 8).ok();
                    probe_merpmod(client, st, cal.as_deref().and_then(|b| std::str::from_utf8(b).ok()));
                }
            }
            Err(e) => {
                rt.last_error = Some(format!("connect: {e}"));
                st.denso_backup = None;
                return;
            }
        }
    }
    rt.probed = true;
    rt.connection_epoch = st.connection_epoch;

    if !matches!(op, RtOp::Init | RtOp::Probe)
        && lt.as_ref().is_some_and(MerpModLiveTune::needs_pull)
    {
        rt.last_error = Some("previous push could not be verified; refresh the RAM-tune window before editing or activating".into());
        return;
    }

    // probe (first use) or refresh (RamTuneInit / RamTuneProbe) the ECU window
    let need_pull = !rt.supported
        || lt
            .as_ref()
            .is_none_or(|l| !l.state().contains(LiveTuneState::INITIALIZED))
        || matches!(op, RtOp::Init | RtOp::Probe);
    if need_pull {
        let (start, end) = match ramtune_window(client) {
            Ok(window) => window,
            Err(e) => {
                if matches!(op, RtOp::Probe) {
                    ramtune_invalidate(lt, names, rt, None);
                    rt.probed = true;
                    rt.connection_epoch = st.connection_epoch;
                } else {
                    ramtune_invalidate(
                        lt,
                        names,
                        rt,
                        Some(format!("RAM-tune firmware profile: {e}")),
                    );
                }
                return;
            }
        };
        if lt
            .as_ref()
            .is_none_or(|l| (l.start_address(), l.end_address()) != (start, end))
        {
            *lt = Some(MerpModLiveTune::new(start, end));
            names.clear();
        }
        let l = lt.as_mut().unwrap();
        let cell = std::cell::RefCell::new(&mut *client);
        let mut read = |addr: u32, len: usize| -> Result<Vec<u8>> {
            // A8 (read_addresses) — bench ECU 52125A5007 never answers A0
            cell.borrow_mut().read_consecutive(addr, len)
        };
        match l.pull_directory_first(&mut read) {
            Ok(()) => {
                rt.supported = true;
                rt.last_error = None;
                rt.pull_seq += 1;
            }
            Err(e) => {
                rt.supported = false;
                rt.last_error = Some(format!("window pull: {e}"));
                log::warn!("RAM-tune window unavailable: {e}");
                ramtune_publish(l, names, rt);
                return;
            }
        }
    } else if !matches!(op, RtOp::Register { .. }) {
        // No command runs concurrently on this worker. Verify the running
        // profile before touching the staged model, not after staging.
        let l = lt.as_ref().unwrap();
        let error = match ramtune_window(client) {
            Ok(window) if window == (l.start_address(), l.end_address()) => None,
            Ok(_) => Some("RAM-tune profile changed; refresh the window before writing".into()),
            Err(e) => Some(format!("RAM-tune firmware profile: {e}")),
        };
        if error.is_some() {
            ramtune_invalidate(lt, names, rt, error);
            return;
        }
    }

    let l = lt.as_mut().unwrap();
    if !matches!(op, RtOp::Init | RtOp::Probe | RtOp::Register { .. })
        && !l.can_write_current_layout()
    {
        rt.last_error = Some("RAM-tune layout is not verified; register definitions for all allocated tables and refresh before writing".into());
        ramtune_publish(l, names, rt);
        return;
    }
    match op {
        RtOp::Init | RtOp::Probe => {}
        RtOp::Register {
            name,
            rom_addr,
            rom_bytes,
        } => {
            l.register_table(RamTable::new(rom_addr, rom_bytes));
            names.insert(rom_addr, name);
        }
        RtOp::Allocate { rom_addr } => {
            // livatune silently vetoes (un)allocation of active tables
            // (merpmod.py veto); surface the reason instead of a no-op
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if l.table(rom_addr).map(|t| t.is_active()).unwrap_or(false) {
                rt.last_error = Some(format!(
                    "table 0x{rom_addr:X} is running from RAM — stop it before releasing its slot"
                ));
            } else if let Err(e) = l.stage_allocation(rom_addr) {
                rt.last_error = Some(format!("stage allocation: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::Activate { rom_addr } => {
            // stage_activation silently refuses unallocated tables: the
            // allocate step can never be skipped, and we say why
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if !l.rom_addresses().contains(&rom_addr) {
                rt.last_error = Some(format!(
                    "table 0x{rom_addr:X} has no RAM slot yet — allocate it first"
                ));
            } else if let Err(e) = l.stage_activation(rom_addr) {
                rt.last_error = Some(format!("stage activation: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::Update { rom_addr, bytes } => {
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if let Err(e) = l.set_table_bytes(rom_addr, &bytes) {
                rt.last_error = Some(format!("stage bytes: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::PatchCells { rom_addr, patches } => {
            // splice into the CURRENT staged copy (not a stale caller
            // snapshot): read-modify-write on the bus thread
            let Some(mut base) = l.table_bytes(rom_addr).map(|b| b.to_vec()) else {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
                ramtune_publish(l, names, rt);
                return;
            };
            for (off, bytes) in patches {
                if off + bytes.len() <= base.len() {
                    base[off..off + bytes.len()].copy_from_slice(&bytes);
                }
            }
            if let Err(e) = l.set_table_bytes(rom_addr, &base) {
                rt.last_error = Some(format!("stage bytes: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
    }
    if let Some(msg) = rt.last_error.as_ref() {
        log::warn!("ramtune: {msg}");
    }
    ramtune_publish(l, names, rt);
}

/// Push staged RAM-table changes, with firmware-qualified A8 batching.
fn ramtune_push(client: &mut SsmCan, l: &mut MerpModLiveTune) -> Result<usize> {
    let cell = std::cell::RefCell::new(&mut *client);
    let mut write =
        |addr: u32, data: &[u8]| -> Result<()> { write_ram(&mut cell.borrow_mut(), addr, data) };
    // The preceding profile check uniquely identifies this window as A2TBAM16.
    // 64 saves an A8 on a 64-byte sparse edit without needing the full
    // 68-byte response capacity. Other firmware keeps per-write readback.
    let mut read = |addr: u32, len: usize| -> Result<Vec<u8>> {
        // verify-read also goes through A8: the bench ECU's app handler
        // never answers A0, and A8 covers the same contiguous bytes
        cell.borrow_mut().read_consecutive(addr, len)
    };
    l.hydrate_staged_tail(&mut read)?;
    if !l.pending_allocations().is_empty() {
        l.confirm_allocation_baseline(&mut read)?;
    }
    if (l.start_address(), l.end_address()) == (DEFAULT_START_ADDR, DEFAULT_END_ADDR) {
        return l.push_batched(
            64,
            &mut write,
            &mut |addresses| cell.borrow_mut().read_addresses_raw(addresses),
            &mut read,
        );
    }
    l.push(&mut write, &mut read)
}

/// Rebuild the published view from the engine + name map.
fn ramtune_publish(l: &MerpModLiveTune, names: &BTreeMap<u32, String>, rt: &mut RamTuneSnapshot) {
    use std::collections::BTreeSet;
    rt.state_bits = l.state().0;
    rt.window_start = l.start_address();
    rt.window_end = l.end_address();
    rt.requires_refresh = l.needs_pull();
    rt.directory_valid = l.directory_valid();
    rt.remaining_bytes = if rt.directory_verified() {
        l.remaining_bytes()
    } else {
        None
    };
    let rom_addrs = l.rom_addresses();
    let ecu_ram_headers: BTreeMap<u32, u32> =
        rom_addrs.iter().copied().zip(l.ram_addresses()).collect();
    let allocated: BTreeSet<u32> = rom_addrs.into_iter().collect();
    let pend_alloc: BTreeSet<u32> = l
        .pending_allocations()
        .iter()
        .map(|t| t.rom_address())
        .collect();
    let pend_act: BTreeSet<u32> = l
        .pending_activations()
        .iter()
        .map(|t| t.rom_address())
        .collect();
    let mut addrs: Vec<u32> = names.keys().chain(allocated.iter()).copied().collect();
    addrs.sort_unstable();
    addrs.dedup();
    rt.tables = addrs
        .iter()
        .map(|a| {
            let t = l.table(*a);
            RamTableStatus {
                name: names.get(a).cloned().unwrap_or_else(|| format!("{a:#08X}")),
                rom_addr: *a,
                num_bytes: t.map(|t| t.num_bytes()).unwrap_or(0),
                ram_addr: ecu_ram_headers.get(a).copied(),
                allocated: allocated.contains(a),
                active: ecu_ram_headers
                    .get(a)
                    .is_some_and(|w| (w & ACTIVE_BIT) != 0),
                modified: t.map(|t| t.is_modified()).unwrap_or(false),
                pending_alloc: pend_alloc.contains(a),
                pending_activate: pend_act.contains(a),
                live: (rt.supported && !l.needs_pull())
                    .then(|| t.and_then(|t| t.live_bytes().map(|b| b.to_vec())))
                    .flatten(),
                staged: l.table_bytes(*a).map(|b| b.to_vec()),
            }
        })
        .collect();
}

/// Blocking CSV consumer: run on its own thread; exits when the
/// worker drops the sender (worker shutdown). Returns sample count.
///
/// Format matches Tactrix OpenPort 2.0 standalone SD-card logging:
/// `sample,time,<param1>,<param2>,...`
/// where `sample` is a 1-based sequential sample index and `time` is
/// elapsed seconds from the first sample (millisecond precision, `{:.3}`).
pub fn write_csv(rx: Receiver<SampleFrame>, names: &[String], path: &Path) -> std::io::Result<u64> {
    write_csv_stream(rx.iter().map(TakeInput::Sample), names, path, false)
}

pub fn write_take_csv(
    rx: Receiver<TakeInput>,
    names: &[String],
    path: &Path,
) -> std::io::Result<u64> {
    write_csv_stream(rx, names, path, true)
}

fn write_csv_stream(
    items: impl IntoIterator<Item = TakeInput>,
    names: &[String],
    path: &Path,
    events: bool,
) -> std::io::Result<u64> {
    let file = std::fs::File::create(path)?;
    let mut w = BufWriter::new(file);
    w.write_all(b"sample,time")?;
    for n in names {
        w.write_all(b",")?;
        let col = n.replace([',', '\r', '\n'], "_");
        if events && col.trim() == CSV_MARKER {
            w.write_all(b"_")?;
        }
        w.write_all(col.as_bytes())?;
    }
    if events {
        write!(w, ",{CSV_MARKER}")?;
    }
    w.write_all(b"\n")?;
    let mut sample_count = 0u64;
    let mut row_count = 0u64;
    let mut first_t_micros = None;
    let mut last_t_micros = i64::MIN;
    let mut pending = Vec::<crate::markers::MarkerEvent>::new();
    let mut row = |timestamp: i64, values: &[f64], marker: Option<&str>| -> std::io::Result<()> {
        row_count += 1;
        let timestamp = timestamp.max(last_t_micros);
        last_t_micros = timestamp;
        let base = *first_t_micros.get_or_insert(timestamp);
        let t_sec = (timestamp - base) as f64 / 1_000_000.0;
        write!(w, "{row_count},{t_sec:.3}")?;
        for i in 0..names.len() {
            w.write_all(b",")?;
            if let Some(v) = values.get(i).filter(|v| v.is_finite()) {
                write!(w, "{v}")?;
            }
        }
        if events {
            w.write_all(b",")?;
            if let Some(text) = marker {
                write!(
                    w,
                    "\"{}\"",
                    text.replace(['\r', '\n'], " ").replace('"', "\"\"")
                )?;
            }
        }
        w.write_all(b"\n")?;
        if row_count % 300 == 0 {
            w.flush()?;
        }
        Ok(())
    };
    for item in items {
        match item {
            TakeInput::Marker(marker) => pending.push(marker),
            TakeInput::Sample(frame) => {
                // The event producer and sample fan-out may race. Merge events into
                // the chronologically adjacent gap, not a telemetry value cell.
                if !pending.is_empty() {
                    pending.sort_by_key(|m| m.t_micros);
                    let count = pending.partition_point(|m| m.t_micros <= frame.t_micros);
                    for m in pending.drain(..count) {
                        row(m.t_micros, &[], Some(&m.label))?;
                    }
                }
                row(frame.t_micros, &frame.values, None)?;
                sample_count += 1;
            }
        }
    }
    pending.sort_by_key(|m| m.t_micros);
    for m in pending {
        row(m.t_micros, &[], Some(&m.label))?;
    }
    w.flush()?;
    Ok(sample_count)
}

/// A recorded log read back from an OpenPort 2.0 CSV file (telemetry viewer).
/// `columns[j][i]` pairs with `times_ms[i]`; NaN = cell was empty.
#[derive(Debug, Clone)]
pub struct LogData {
    pub path: std::path::PathBuf,
    pub names: Vec<String>,
    pub times_ms: Vec<f64>,
    pub columns: Vec<Vec<f64>>,
    pub markers: Vec<LogMarker>,
}

/// Parse an OpenPort 2.0 standalone CSV log (`sample,time,<params...>`,
/// with `time` in seconds) back for the telemetry viewer. Tolerates a
/// partial trailing line from an interrupted writer and rebases `time`
/// relative to the first sample (handles SD logs recorded without
/// `zerotimecount = 1`).
pub fn read_log_csv(path: &Path) -> std::io::Result<LogData> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines();
    let header = lines
        .next()
        .filter(|l| !l.trim().is_empty())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "empty log file"))?;
    let hdr_cols: Vec<&str> = header.split(',').map(str::trim).collect();
    if hdr_cols.len() < 3
        || !hdr_cols[0].eq_ignore_ascii_case("sample")
        || !hdr_cols[1].eq_ignore_ascii_case("time")
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected OpenPort 2.0 CSV header starting with 'sample,time,...'",
        ));
    }
    let has_markers = hdr_cols.last() == Some(&CSV_MARKER);
    let names: Vec<String> = hdr_cols[2..hdr_cols.len() - usize::from(has_markers)]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut times_ms = Vec::new();
    let mut columns = vec![Vec::new(); names.len()];
    let mut markers = Vec::new();
    let mut base = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let mut it = line.splitn(
            if has_markers {
                names.len() + 3
            } else {
                usize::MAX
            },
            ',',
        );
        // column 0: sample index (must parse as a number; skips partial/corrupt lines)
        let Some(_sample) = it.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        // column 1: time in seconds -> store as ms for the telemetry viewer
        let t_sec: f64 = match it.next().and_then(|s| s.trim().parse().ok()) {
            Some(t) => t,
            None => continue, // partial line from a crashed writer
        };
        if !t_sec.is_finite() {
            continue;
        }
        // Use the first valid row (sample or event) as the common time origin.
        let raw_ms = t_sec * 1000.0;
        let time_ms = raw_ms - *base.get_or_insert(raw_ms);
        // The reserved final column is the only quoted/text column. Parse it
        // separately so legacy numeric columns retain their original layout.
        let mut has_values = false;
        for col in &mut columns {
            let cell = it.next().unwrap_or("").trim();
            has_values |= !cell.is_empty();
            col.push(cell.parse::<f64>().unwrap_or(f64::NAN));
        }
        let marker = it.next().filter(|s| has_markers && !s.is_empty()).map(|s| {
            s.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map_or_else(|| s.to_owned(), |s| s.replace("\"\"", "\""))
        });
        if let Some(label) = marker {
            markers.push(LogMarker { time_ms, label });
            if !has_values {
                for col in &mut columns {
                    col.pop();
                }
                continue;
            }
        }
        times_ms.push(time_ms);
    }
    if times_ms.is_empty() && markers.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no samples in log",
        ));
    }
    Ok(LogData {
        path: path.to_path_buf(),
        names,
        times_ms,
        columns,
        markers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecusim::EcuSim;
    use crate::mockphy::MockCanPhy;
    use rt_core::defs::builtin_param_set;

    #[test]
    fn marker_rows_do_not_interrupt_the_numeric_series() {
        let path = std::env::temp_dir().join(format!("rt-marker-{}.csv", std::process::id()));
        std::fs::write(&path, "sample,time,RPM,__rlivetuner_marker\n1,0.000,2500,\n2,0.020,,\"pull, \"\"one\"\"\"\n3,0.040,3000,\n").unwrap();
        let log = read_log_csv(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(log.names, ["RPM"]);
        assert_eq!(log.times_ms, [0., 40.]);
        assert_eq!(log.columns[0], [2500., 3000.]);
        assert_eq!(
            log.markers,
            [LogMarker {
                time_ms: 20.,
                label: "pull, \"one\"".into()
            }]
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated A2TB000N bench; registration and refresh only, no ECU writes"]
    fn live_ramtune_register_and_pull() -> Result<()> {
        use crate::openport::OpenPortIso15765;

        assert_eq!(std::env::var("RT_B7_BENCH_ID").as_deref(), Ok("52125A5007"));
        let _timer = crate::poll_timer::PollTimer::request();
        let mut phy = OpenPortIso15765::auto()?;
        phy.initialize()?;
        assert!(phy.uses_event_io());
        let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        thread::sleep(Duration::from_millis(100));
        ecu.ecu_init()?;
        assert_eq!(ecu.ecu_id.as_deref(), Some("52125A5007"));
        thread::sleep(Duration::from_millis(100));
        let (start, end) = ramtune_window(&mut ecu)?;
        assert_eq!((start, end), (DEFAULT_START_ADDR, DEFAULT_END_ADDR));
        let mut client = Some(ecu);
        let mut st = WorkerStatus {
            connected: true,
            ..Default::default()
        };
        let mut lt = None;
        let mut names = BTreeMap::new();
        let mut rt = RamTuneSnapshot::default();
        let at = Instant::now();
        ramtune_handle(
            &mut client,
            &mut st,
            &mut lt,
            &mut names,
            &mut rt,
            RtOp::Register {
                name: "VE fixture".into(),
                rom_addr: 0xE54FC,
                rom_bytes: vec![0; 24 * 24 * 2],
            },
        );
        assert!(rt.supported, "first registration: {:?}", rt.last_error);
        assert_eq!(rt.pull_seq, 1);
        let fixture = rt
            .tables
            .iter()
            .find(|table| table.rom_addr == 0xE54FC)
            .expect("registered VE fixture missing from worker snapshot");
        assert_eq!(fixture.num_bytes, 1152);
        let registration = at.elapsed();
        let prefix = lt.as_ref().unwrap().ram_mirror_bytes().unwrap().to_vec();
        println!(
            "worker registered VE fixture after reading {} of {} RAM bytes in {registration:?}",
            prefix.len(),
            end - start
        );
        let at = Instant::now();
        ramtune_handle(
            &mut client,
            &mut st,
            &mut lt,
            &mut names,
            &mut rt,
            RtOp::Init,
        );
        let refresh = at.elapsed();
        assert!(rt.supported, "explicit refresh: {:?}", rt.last_error);
        assert_eq!(rt.pull_seq, 2);
        assert_eq!(lt.as_ref().unwrap().ram_mirror_bytes().unwrap(), prefix);
        let mut full = MerpModLiveTune::new(start, end);
        let mut full_requests = 0;
        let at = Instant::now();
        full.pull(&mut |addr, n| {
            full_requests += 1;
            client.as_mut().unwrap().read_consecutive(addr, n)
        })?;
        let full_time = at.elapsed();
        let full_bytes = full.ram_mirror_bytes().unwrap();
        assert_eq!(&full_bytes[..prefix.len()], prefix);
        if full.num_tables() == Some(0) {
            assert_eq!(prefix.len(), 8);
        }
        println!(
            "directory-first refresh: {refresh:?}; full baseline: {full_time:?} ({full_requests} reads)"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the isolated A2TB000N bench; read-only"]
    fn live_b7_readback_speed() -> Result<()> {
        use crate::livatune::{MAX_WRITE_PAYLOAD, decode_livetune_header};
        use crate::openport::OpenPortIso15765;

        assert_eq!(std::env::var("RT_B7_BENCH_ID").as_deref(), Ok("52125A5007"));
        let _timer = crate::poll_timer::PollTimer::request();
        let mut phy = OpenPortIso15765::auto()?;
        phy.initialize()?;
        assert!(phy.uses_event_io());
        let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        thread::sleep(Duration::from_millis(100));
        ecu.ecu_init()?;
        assert_eq!(ecu.ecu_id.as_deref(), Some("52125A5007"));
        thread::sleep(Duration::from_millis(100));
        let (start, end) = ramtune_window(&mut ecu)?;
        assert_eq!((start, end), (DEFAULT_START_ADDR, DEFAULT_END_ADDR));
        let registry = ecu.read_consecutive(start, 8)?;
        assert!(
            matches!(decode_livetune_header(&registry), Some((_, 0))),
            "requires an empty calibration registry"
        );

        for len in [56usize, 112, 224, 448, 896] {
            let base = end - len as u32;
            assert!(base >= start + 8);
            let read = |ecu: &mut SsmCan, cap: usize| -> Result<Vec<u8>> {
                let mut data = Vec::with_capacity(len);
                for first in (0..len).step_by(cap) {
                    let last = (first + cap).min(len);
                    let addresses: Vec<_> = (first..last).map(|off| base + off as u32).collect();
                    let reply = ecu.read_addresses_raw(&addresses)?;
                    if reply.len() != addresses.len() {
                        return Err(Error::BadResponse(format!(
                            "A8 expected {} bytes, got {}",
                            addresses.len(),
                            reply.len()
                        )));
                    }
                    data.extend(reply);
                }
                Ok(data)
            };
            let expected = read(&mut ecu, MAX_WRITE_PAYLOAD)?;
            let mut samples: [Vec<f64>; 3] = Default::default();
            let caps = [MAX_WRITE_PAYLOAD, 64, 68];
            for trial in 0..16 {
                for offset in 0..caps.len() {
                    let arm = if trial % 2 == 0 {
                        offset
                    } else {
                        caps.len() - 1 - offset
                    };
                    let now = Instant::now();
                    let data = read(&mut ecu, caps[arm])?;
                    samples[arm].push(now.elapsed().as_secs_f64() * 1e3);
                    assert_eq!(
                        data, expected,
                        "readback mismatch at size {len}, cap {}",
                        caps[arm]
                    );
                }
            }
            for (cap, mut times) in caps.into_iter().zip(samples) {
                times.sort_by(f64::total_cmp);
                let n = times.len();
                println!(
                    "readback bytes={len} cap={cap} trials={n} requests={} mean_ms={:.3} p95_ms={:.3}",
                    len.div_ceil(cap),
                    times.iter().sum::<f64>() / n as f64,
                    times[(95 * n).div_ceil(100) - 1]
                );
            }
        }
        // Model sparse table edits: the existing path reads each dirty run
        // separately, but A8 can request their exact union without reading gaps.
        for (runs, width) in [(8, 8), (16, 4)] {
            let base = end - 256;
            assert!(base >= start + 8);
            let addresses: Vec<_> = (0..runs)
                .flat_map(|run| (0..width).map(move |offset| base + 16 * run + offset))
                .collect();
            assert_eq!(addresses.len(), 64);
            let read = |ecu: &mut SsmCan, cap: usize| -> Result<Vec<u8>> {
                let mut data = Vec::with_capacity(addresses.len());
                for chunk in addresses.chunks(cap) {
                    let reply = ecu.read_addresses_raw(chunk)?;
                    if reply.len() != chunk.len() {
                        return Err(Error::BadResponse("wrong sparse readback length".into()));
                    }
                    data.extend(reply);
                }
                Ok(data)
            };
            let expected = read(&mut ecu, width as usize)?;
            let mut samples = [Vec::new(), Vec::new()];
            let caps = [width as usize, addresses.len()];
            for trial in 0..16 {
                for arm in [trial % 2, 1 - trial % 2] {
                    let now = Instant::now();
                    let result = read(&mut ecu, caps[arm])?;
                    samples[arm].push(now.elapsed().as_secs_f64() * 1e3);
                    assert_eq!(result, expected);
                }
            }
            for (cap, mut times) in caps.into_iter().zip(samples) {
                times.sort_by(f64::total_cmp);
                let n = times.len();
                println!(
                    "sparse runs={runs} width={width} cap={cap} trials={n} requests={} mean_ms={:.3} p95_ms={:.3}",
                    addresses.len().div_ceil(cap),
                    times.iter().sum::<f64>() / n as f64,
                    times[(95 * n).div_ceil(100) - 1]
                );
            }
        }
        assert_eq!(ecu.read_consecutive(start, 8)?, registry);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "writes synthetic bytes to scratch RAM on the isolated engine-off A2TB bench"]
    fn live_b7_ve_batch_speed() -> Result<()> {
        use crate::livatune::{
            MAX_WRITE_PAYLOAD, decode_livetune_header, verification_batches, write_chunks,
            write_verified_batch,
        };
        use crate::openport::OpenPortIso15765;
        use rt_core::defs::{P_RPM, P_SPEED};
        use std::cell::RefCell;

        assert_eq!(std::env::var("RT_B7_BENCH_ID").as_deref(), Ok("52125A5007"));
        let _timer = crate::poll_timer::PollTimer::request();
        let mut phy = OpenPortIso15765::auto()?;
        phy.initialize()
            .map_err(|e| Error::Other(format!("VE bench adapter: {e}")))?;
        assert!(phy.uses_event_io());
        let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        thread::sleep(Duration::from_millis(100));
        ecu.ecu_init()
            .map_err(|e| Error::Other(format!("VE bench identify: {e}")))?;
        assert_eq!(ecu.ecu_id.as_deref(), Some("52125A5007"));
        thread::sleep(Duration::from_millis(100));
        let status = ecu
            .read_addresses(&[P_RPM, P_RPM + 1, P_SPEED])
            .map_err(|e| Error::Other(format!("VE bench engine-off preflight: {e}")))?;
        assert!(matches!(
            u16::from_be_bytes([status[0], status[1]]),
            0 | u16::MAX
        ));
        assert_eq!(status[2], 0);
        let (start, end) = ramtune_window(&mut ecu)?;
        assert_eq!((start, end), (DEFAULT_START_ADDR, DEFAULT_END_ADDR));
        let header = ecu.read_consecutive(start, 8)?;
        assert!(matches!(decode_livetune_header(&header), Some((_, 0))));

        const ROW: usize = 24 * 2;
        const LEN: usize = 24 * ROW;
        let base = end - LEN as u32;
        assert!(base >= start + 8);
        let read_scratch = |ecu: &mut SsmCan| -> Result<Vec<u8>> {
            let mut bytes = Vec::with_capacity(LEN);
            for offset in (0..LEN).step_by(MAX_WRITE_PAYLOAD) {
                bytes.extend(ecu.read_consecutive(
                    base + offset as u32,
                    (LEN - offset).min(MAX_WRITE_PAYLOAD),
                )?);
            }
            Ok(bytes)
        };
        let original = read_scratch(&mut ecu)
            .map_err(|e| Error::Other(format!("VE bench scratch snapshot: {e}")))?;
        println!("VE bench: verified engine-off profile, empty registry, and scratch snapshot");
        let cell = RefCell::new(&mut ecu);
        let mut write = |addr, data: &[u8]| {
            assert!(addr >= base && addr + data.len() as u32 <= end);
            write_ram(&mut cell.borrow_mut(), addr, data)
        };
        let mut read = |addresses: &[u32]| cell.borrow_mut().read_addresses_raw(addresses);
        let results = (|| -> Result<()> {
            // 12 paired repetitions, rotating arm order. Each arm toggles
            // the same bytes between two patterns, so all writes change RAM.
            for (name, rows, width) in [("full", 24, ROW), ("row-band", 24, 8), ("sparse", 16, 4)] {
                let caps = [None, Some(56), Some(64), Some(68)];
                let mut samples: [Vec<f64>; 4] = Default::default();
                let mut counts = [0; 4];
                let mut b7_count = 0;
                let mut expected = original.clone();
                let masks: Vec<_> = (0..rows)
                    .flat_map(|row| {
                        (0..width)
                            .map(move |col| (row * ROW + col, (row * width + col) as u8 % 251 + 1))
                    })
                    .collect();
                for trial in 0..12 {
                    for offset in 0..caps.len() {
                        let i = (offset + trial) % caps.len();
                        let diff = masks
                            .iter()
                            .map(|&(off, mask)| {
                                expected[off] ^= mask;
                                (base + off as u32, expected[off])
                            })
                            .collect();
                        let chunks = write_chunks(&diff);
                        b7_count = chunks.len();
                        counts[i] = verification_batches(&chunks, caps[i]).count();
                        let at = Instant::now();
                        for batch in verification_batches(&chunks, caps[i]) {
                            write_verified_batch(batch, &mut write, &mut read).map_err(|e| {
                                Error::Other(format!(
                                    "VE bench {name} trial {trial} cap={:?}: {e}",
                                    caps[i]
                                ))
                            })?;
                        }
                        samples[i].push(at.elapsed().as_secs_f64() * 1e3);
                        if read_scratch(&mut cell.borrow_mut())? != expected {
                            return Err(Error::BadResponse(format!(
                                "full VE scratch mismatch: {name} {trial} {:?}",
                                caps[i]
                            )));
                        }
                    }
                }
                for (i, times) in samples.iter_mut().enumerate() {
                    times.sort_by(f64::total_cmp);
                    let n = times.len();
                    println!(
                        "VE {name} cap={:?} bytes={} b7={b7_count} a8={} n={n} mean_ms={:.3} p95_ms={:.3}",
                        caps[i],
                        masks.len(),
                        counts[i],
                        times.iter().sum::<f64>() / n as f64,
                        times[(n * 95).div_ceil(100) - 1]
                    );
                }
            }
            Ok(())
        })();
        // Attempt cleanup even if a B7 or A8 transaction failed mid-trial.
        let restore = (|| -> Result<()> {
            let mut ecu = cell.borrow_mut();
            for (i, data) in original.chunks(MAX_WRITE_PAYLOAD).enumerate() {
                write_ram(&mut ecu, base + (i * MAX_WRITE_PAYLOAD) as u32, data)?;
            }
            if read_scratch(&mut ecu)? != original || ecu.read_consecutive(start, 8)? != header {
                return Err(Error::BadResponse(
                    "scratch restore or empty registry verification failed".into(),
                ));
            }
            println!("VE bench: original 1152 scratch bytes and empty registry verified");
            Ok(())
        })();
        restore.map_err(|e| {
            Error::Other(format!(
                "VE bench cleanup failed: {e}; trial result: {results:?}"
            ))
        })?;
        results
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "writes back existing bytes in an empty calibration window on the isolated bench"]
    fn live_b7_write_speed() -> Result<()> {
        use crate::livatune::{MAX_WRITE_PAYLOAD, decode_livetune_header};
        use crate::openport::{OpenPortIso15765, SerialTransport, find_interfaces};
        use rt_core::defs::{P_RPM, P_SPEED};

        assert_eq!(std::env::var("RT_B7_BENCH_ID").as_deref(), Ok("52125A5007"));
        let (_, port) = find_interfaces()
            .into_iter()
            .next()
            .expect("isolated OpenPort bench is required");
        let _timer = crate::poll_timer::PollTimer::request();
        const LEN: usize = 224;
        let mut timings = Vec::new();
        for (legacy, rounds) in [(true, 8), (false, 16), (true, 8)] {
            let transport = if legacy {
                SerialTransport::open_legacy(&port)?
            } else {
                SerialTransport::open(&port)?
            };
            let mut phy = OpenPortIso15765::with_transport(transport);
            phy.initialize()
                .map_err(|e| Error::Other(format!("bench adapter initialization: {e}")))?;
            assert_eq!(phy.uses_event_io(), !legacy);
            let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
            thread::sleep(Duration::from_millis(100));
            ecu.ecu_init()
                .map_err(|e| Error::Other(format!("bench identify: {e}")))?;
            assert_eq!(ecu.ecu_id.as_deref(), Some("52125A5007"));
            thread::sleep(Duration::from_millis(100));
            let running = ecu
                .read_addresses(&[P_RPM, P_RPM + 1, P_SPEED])
                .map_err(|e| Error::Other(format!("bench engine-off preflight: {e}")))?;
            let rpm = u16::from_be_bytes([running[0], running[1]]);
            assert!(
                (rpm == u16::MAX || rpm < 400) && running[2] == 0,
                "ECU must be at rest"
            );
            let (start, end) = ramtune_window(&mut ecu)
                .map_err(|e| Error::Other(format!("bench B7 firmware preflight: {e}")))?;
            assert_eq!((start, end), (DEFAULT_START_ADDR, DEFAULT_END_ADDR));
            let registry = ecu.read_consecutive(start, 8)?;
            assert!(
                matches!(decode_livetune_header(&registry), Some((_, 0))),
                "requires an empty calibration registry"
            );
            let base = end - LEN as u32;
            assert!(base >= start + 8);
            let mut snapshot = Vec::new();
            for offset in (0..LEN).step_by(MAX_WRITE_PAYLOAD) {
                snapshot.extend(
                    ecu.read_consecutive(base + offset as u32, MAX_WRITE_PAYLOAD)
                        .map_err(|e| Error::Other(format!("bench snapshot: {e}")))?,
                );
            }
            println!("bench verified empty registry; legacy={legacy}");
            for round in 0..rounds {
                for cap in if round % 2 == 0 {
                    [16, 32, MAX_WRITE_PAYLOAD]
                } else {
                    [MAX_WRITE_PAYLOAD, 32, 16]
                } {
                    let mut ack = Duration::ZERO;
                    let mut verify = Duration::ZERO;
                    for (i, data) in snapshot.chunks(cap).enumerate() {
                        let addr = base + (i * cap) as u32;
                        let t = Instant::now();
                        // Existing bytes only: no changes to tuning, registry, or flash.
                        ecu.write_ramtune(addr, data).map_err(|e| {
                            Error::Other(format!(
                                "B7 legacy={legacy} cap={cap} round={round} chunk={i}: {e}"
                            ))
                        })?;
                        ack += t.elapsed();
                        let t = Instant::now();
                        let after = ecu.read_consecutive(addr, data.len())?;
                        verify += t.elapsed();
                        assert_eq!(after, data);
                    }
                    timings.push((
                        legacy,
                        cap,
                        ack.as_secs_f64() * 1e3,
                        verify.as_secs_f64() * 1e3,
                    ));
                }
            }
            assert_eq!(ecu.read_consecutive(start, 8)?, registry);
            for (i, data) in snapshot.chunks(MAX_WRITE_PAYLOAD).enumerate() {
                assert_eq!(
                    ecu.read_consecutive(base + (i * MAX_WRITE_PAYLOAD) as u32, data.len())?,
                    data
                );
            }
        }
        for legacy in [true, false] {
            for cap in [16, 32, MAX_WRITE_PAYLOAD] {
                let mut times: Vec<_> = timings
                    .iter()
                    .filter(|r| r.0 == legacy && r.1 == cap)
                    .map(|r| r.2 + r.3)
                    .collect();
                times.sort_by(f64::total_cmp);
                let n = times.len();
                let total = times.iter().sum::<f64>();
                let ack = timings
                    .iter()
                    .filter(|r| r.0 == legacy && r.1 == cap)
                    .map(|r| r.2)
                    .sum::<f64>();
                println!(
                    "legacy={legacy} cap={cap} trials={n} chunks={} mean_ms={:.2} ack_ms={:.2} verify_ms={:.2} p95_ms={:.2} verified_Bps={:.1}",
                    LEN.div_ceil(cap),
                    total / n as f64,
                    ack / n as f64,
                    (total - ack) / n as f64,
                    times[(95 * n).div_ceil(100) - 1],
                    LEN as f64 * n as f64 * 1000.0 / total
                );
            }
        }
        Ok(())
    }

    #[test]
    fn worker_unlock_uses_native_a2tb_can_material() {
        let ecu = EcuSim::with_options(
            "52125A5007",
            false,
            rt_core::security::KEYMAT_SH705X_ALT,
            true,
        );
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(builtin_param_set()),
            "mock",
            5,
            None,
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Unlock).unwrap();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !handle.status.load().security_unlocked && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let unlocked = handle.status.load().security_unlocked;
        handle.shutdown();
        assert!(
            unlocked,
            "worker must use the native CAN key-material table, not the legacy app label"
        );
    }

    fn start_worker(interval: u64) -> (WorkerHandle, crossbeam_channel::Receiver<SampleFrame>) {
        let (log_tx, log_rx) = bounded::<SampleFrame>(1000);
        let handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(EcuSim::new()))),
            Translator::new(builtin_param_set()),
            "mock",
            interval,
            Some(log_tx),
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        (handle, log_rx)
    }

    #[test]
    fn worker_logs_and_survives_replan() {
        let (mut handle, log_rx) = start_worker(5);
        // default-off: opt two params in, like the UI checkbox would
        handle
            .send(WorkerCommand::ApplyParamSelection {
                names: vec!["RPM".into(), "CLT".into()],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        // data is flowing
        let mut n = 0;
        while log_rx.try_recv().is_ok() {
            n += 1;
        }
        assert!(n >= 5, "expected samples, got {n}");
        // latest snapshot is populated with finite values
        let snap = handle.latest.load();
        assert!(snap.values.iter().any(|v| v.is_finite()));
        // status reflects logging
        let st = handle.status.load();
        assert!(st.running && st.connected && st.total_samples >= 5);
        drop(snap);
        drop(st);
        // replan mid-run without dropping the bus
        handle
            .send(WorkerCommand::SetParamEnabled {
                name: "RPM".into(),
                enabled: false,
            })
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let st = handle.status.load();
        assert!(st.running && st.connected);
        handle.shutdown();
    }

    #[test]
    fn apply_param_selection_is_exact() {
        let (mut handle, _log_rx) = start_worker(5);
        // default-off built-ins: turn exactly two on, then swap the set
        handle
            .send(WorkerCommand::ApplyParamSelection {
                names: vec!["RPM".into(), "CLT".into(), "NoSuchParam".into()],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        handle
            .send(WorkerCommand::ApplyParamSelection {
                names: vec!["Speed".into()],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        let snap = handle.latest.load_full();
        assert_eq!(snap.enabled.iter().filter(|e| **e).count(), 1);
        handle.shutdown();
    }

    #[test]
    fn empty_poll_plan_keeps_receiving_capability_without_a8_errors() {
        let translator = Translator::new(rt_core::params::ParamSet::default());
        assert!(translator.request_addrs().is_empty());
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(EcuSim::new()))),
            translator,
            "mock-dark",
            5,
            None,
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let st = handle.status.load();
            assert_eq!(st.write_errors, 0, "an empty plan must not transmit A8");
            if st.connected && st.dynamic_push_v2.capable {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "raw capability not received: {st:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        handle.shutdown();
    }

    #[test]
    fn csv_roundtrip_into_log_data() {
        let (tx, rx) = bounded::<SampleFrame>(8);
        tx.send(SampleFrame {
            t_micros: 1_250_000,
            values: vec![1.0, f64::NAN, 3.0].into_boxed_slice(),
        })
        .unwrap();
        tx.send(SampleFrame {
            t_micros: 1_750_000,
            values: vec![2.0, 4.0, 5.0].into_boxed_slice(),
        })
        .unwrap();
        drop(tx);
        let path = std::env::temp_dir().join(format!("rt_csv_rt_{}.csv", std::process::id()));
        let n = write_csv(
            rx,
            &["A".to_string(), "B".to_string(), "C".to_string()],
            &path,
        )
        .unwrap();
        assert_eq!(n, 2);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "sample,time,A,B,C\n1,0.000,1,,3\n2,0.500,2,4,5\n");
        let log = read_log_csv(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(log.names, ["A", "B", "C"]);
        assert_eq!(log.times_ms, [0.0, 500.0]);
        assert!(log.columns[1][0].is_nan());
        assert_eq!(log.columns[1][1], 4.0);

        // Also verify reading a native OpenPort 2.0 SD log with non-zero start sample/time
        let sd_path = std::env::temp_dir().join(format!("rt_csv_op2_{}.csv", std::process::id()));
        std::fs::write(
            &sd_path,
            "sample,time,KnockSum,RPM\n53,6.625,0,828.125\n54,6.750,0,839.844\n",
        )
        .unwrap();
        let sd_log = read_log_csv(&sd_path).unwrap();
        std::fs::remove_file(&sd_path).ok();
        assert_eq!(sd_log.names, ["KnockSum", "RPM"]);
        assert_eq!(sd_log.times_ms, [0.0, 125.0]);
        assert_eq!(sd_log.columns[1][0], 828.125);
        assert_eq!(sd_log.columns[1][1], 839.844);
    }

    #[test]
    fn worker_stop_and_restart() {
        let (mut handle, _log_rx) = start_worker(5);
        thread::sleep(Duration::from_millis(80));
        handle.send(WorkerCommand::Stop).unwrap();
        thread::sleep(Duration::from_millis(40));
        let st = handle.status.load();
        assert!(!st.running);
        handle.send(WorkerCommand::Start).unwrap();
        thread::sleep(Duration::from_millis(80));
        let st = handle.status.load();
        assert!(st.running && st.connected);
        handle.shutdown();
    }

    /// the connected ECU populates the loggable-parameter list from the
    /// RomRaider logger definitions (id-matching like RomRaider/FastECU)
    #[test]
    fn worker_param_list_resolves_from_logger_defs() {
        let root =
            std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(f) = rt_core::loggerdef::find_logger_defs(root) else {
            eprintln!("defs repo not present; skipping");
            return;
        };
        let lg = rt_core::loggerdef::LoggerDef::load(&f).unwrap();
        // the worker upgrades defs to the MerpMod per-CAL file for this
        // ECU: 333 protocol + 151 ECU bindings (92 MerpMod live-window
        // params over the generic file's 59)
        let expect =
            rt_core::loggerdef::find_logger_defs_for_ecu(&f, "52125A5007", Some("A2TBAM16"), false)
                .map(|d| {
                    d.param_set_for_ecu("52125A5007", &builtin_param_set())
                        .params
                        .len()
                })
                .unwrap_or(392);
        assert!(
            expect >= 484,
            "MerpMod per-CAL defs should add ~92 live params, got {expect}"
        );
        let (log_tx, log_rx) = bounded::<SampleFrame>(1000);
        let cols: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(EcuSim::new()))),
            Translator::new(builtin_param_set()),
            "mock",
            5,
            Some(log_tx),
            Some(lg),
            cols.clone(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        // defs upgrade scans the logger tree, parses the winning file:
        // give the worker real time before asserting the swapped set
        thread::sleep(Duration::from_millis(800));
        let st = handle.status.load();
        assert!(
            st.params_source.contains("52125A5007"),
            "{}",
            st.params_source
        );
        drop(st);
        assert_eq!(
            cols.lock().unwrap().len(),
            expect,
            "def-driven column count"
        );
        let snap0 = handle.latest.load_full();
        assert!(
            snap0.enabled.iter().all(|e| !e),
            "defs swap must start dark"
        );
        drop(snap0);
        let pick: Vec<String> = cols
            .lock()
            .unwrap()
            .iter()
            .take(2)
            .map(|(n, _)| n.clone())
            .collect();
        handle
            .send(WorkerCommand::ApplyParamSelection { names: pick })
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        // data still flows on the swapped-in set
        let mut n = 0;
        while log_rx.try_recv().is_ok() {
            n += 1;
        }
        assert!(n >= 5, "samples after param swap: {n}");
        let snap = handle.latest.load();
        assert_eq!(snap.values.len(), expect, "frame width follows definitions");
        assert_eq!(snap.enabled.iter().filter(|e| **e).count(), 2);
        assert!(snap.values.iter().any(|v| v.is_finite()));
        // seeded params (e.g. built-in IAM @ 0xFF2F54) decode live
        drop(snap);
        handle.shutdown();
    }

    /// defs present but the ECU id is unknown to them: built-in set kept
    #[test]
    fn worker_keeps_builtin_for_unknown_ecu_id() {
        let root =
            std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(f) = rt_core::loggerdef::find_logger_defs(root) else {
            eprintln!("defs repo not present; skipping");
            return;
        };
        let lg = rt_core::loggerdef::LoggerDef::load(&f).unwrap();
        let (log_tx, _log_rx) = bounded::<SampleFrame>(10);
        let ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_CAN, false);
        let cols: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(builtin_param_set()),
            "mock-unknown",
            5,
            Some(log_tx),
            Some(lg),
            cols.clone(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        // the defs upgrade parses the winning defs file synchronously
        // during connect (multi-MB XML): allow for it before asserting
        thread::sleep(Duration::from_millis(1500));
        let st = handle.status.load();
        assert!(
            st.params_source.contains("built-in set kept"),
            "{}",
            st.params_source
        );
        drop(st);
        assert_eq!(cols.lock().unwrap().len(), builtin_param_set().params.len());
        handle.shutdown();
    }

    #[test]
    fn ramtune_selects_window_from_running_firmware() {
        for (cal, hook, supported, bounds) in [
            (b"A2UIAM16", 0xFF9E0, true, (0xFFB974, 0xFFBD00)),
            (b"A2UIAM16", 0xFF9E0, false, (0, 0)), // same hook, mismatched window
            (b"A2UIAM16", 0x8F3BC, false, (0, 0)),
            (b"A2UI001L", 0x8F3BC, false, (0, 0)),
        ] {
            // Intentionally keep the familiar A2TB ECU ID; it is not a cal ID.
            let mut ecu = EcuSim::with_options("52125A5007", false, KEYMAT_A2TB000N_CAN, false);
            let end = if hook == 0xFF9E0 && !supported {
                0xFFBC00
            } else {
                0xFFBD00
            };
            ecu.set_ramtune_fixture(cal, 0x8F6BC, hook, 0xFFB974, end);
            let mut client = Some(SsmCan::new(Box::new(MockCanPhy::new(ecu)), Endpoint::Ecu));
            let mut st = WorkerStatus::default();
            let mut lt = None;
            let mut names = BTreeMap::new();
            let mut snapshot = RamTuneSnapshot::default();
            ramtune_handle(
                &mut client,
                &mut st,
                &mut lt,
                &mut names,
                &mut snapshot,
                RtOp::Init,
            );
            assert_eq!((snapshot.window_start, snapshot.window_end), bounds);
            assert_eq!(snapshot.supported, supported, "{:?}", snapshot.last_error);
            assert_eq!(snapshot.pull_seq, u64::from(supported));
            if supported {
                let addr = 0x91234;
                ramtune_handle(
                    &mut client,
                    &mut st,
                    &mut lt,
                    &mut names,
                    &mut snapshot,
                    RtOp::Register {
                        name: "test".into(),
                        rom_addr: addr,
                        rom_bytes: vec![0x5A; 32],
                    },
                );
                ramtune_handle(
                    &mut client,
                    &mut st,
                    &mut lt,
                    &mut names,
                    &mut snapshot,
                    RtOp::Allocate { rom_addr: addr },
                );
                assert!(snapshot.last_error.is_none(), "{:?}", snapshot.last_error);
                ramtune_handle(
                    &mut client,
                    &mut st,
                    &mut lt,
                    &mut names,
                    &mut snapshot,
                    RtOp::Init,
                );
                assert!(lt.as_ref().unwrap().rom_addresses().contains(&addr));
                let mut replacement =
                    EcuSim::with_options("52125A5007", false, KEYMAT_A2TB000N_CAN, false);
                replacement.set_ramtune_fixture(b"A2UIAM16", 0x8F6BC, 0x8F3BC, 0xFFB974, 0xFFBD00);
                client = Some(SsmCan::new(
                    Box::new(MockCanPhy::new(replacement)),
                    Endpoint::Ecu,
                ));
                ramtune_handle(
                    &mut client,
                    &mut st,
                    &mut lt,
                    &mut names,
                    &mut snapshot,
                    RtOp::Activate { rom_addr: addr },
                );
                assert!(!snapshot.supported);
                assert!(snapshot.tables.is_empty() && lt.is_none());
                assert!(
                    snapshot
                        .last_error
                        .as_deref()
                        .unwrap()
                        .contains("B7 handler is not installed")
                );
            }
        }
    }

    #[test]
    fn ramtune_allocate_then_activate_flow() {
        // full user journey on the mock ECU: register a ROM table ->
        // allocate its RAM slot -> run it from RAM -> live-update bytes.
        let (log_tx, _log_rx) = bounded::<SampleFrame>(10);
        let ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_CAN, true);
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(builtin_param_set()),
            "mock-ram",
            5,
            Some(log_tx),
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        thread::sleep(Duration::from_millis(50));

        let rom_addr = 0x0009_1234u32; // ECU flash address of a fake table
        let rom_bytes: Vec<u8> = (0u8..=255).cycle().take(512).collect();
        handle
            .send(WorkerCommand::RamTuneRegister {
                name: "Test VE".into(),
                rom_addr,
                rom_bytes: rom_bytes.clone(),
            })
            .unwrap();

        // window probe happens on first command
        let t0 = Instant::now();
        let snap = loop {
            let s = handle.ramtune.load_full();
            if s.probed {
                break s;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "never probed"
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            snap.supported,
            "mock ECU exposes the window: {:?}",
            snap.last_error
        );
        assert_eq!(snap.tables.len(), 1);
        assert_eq!(snap.tables[0].name, "Test VE");
        assert!(!snap.tables[0].allocated && !snap.tables[0].active);

        // allocating (which loads the ROM bytes into the RAM copy)
        handle
            .send(WorkerCommand::RamTuneAllocate { rom_addr })
            .unwrap();
        let t0 = Instant::now();
        let snap = loop {
            let s = handle.ramtune.load_full();
            if s.tables.iter().any(|t| t.allocated && !t.pending_alloc) {
                break s;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "never allocated: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        };
        let tab = snap.tables.iter().find(|t| t.rom_addr == rom_addr).unwrap();
        assert!(tab.ram_addr.is_some(), "RAM slot address published");
        assert!(!tab.active, "allocation alone must not run from RAM");
        assert!(!tab.modified, "loaded copy matches ROM bytes");

        // activation is only legal after allocation — run it
        handle
            .send(WorkerCommand::RamTuneActivate { rom_addr })
            .unwrap();
        let t0 = Instant::now();
        let snap = loop {
            let s = handle.ramtune.load_full();
            if s.tables.iter().any(|t| t.active) {
                break s;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "never active: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        };
        let tab = snap.tables.iter().find(|t| t.rom_addr == rom_addr).unwrap();
        let ram_word = tab.ram_addr.unwrap();
        assert_ne!(ram_word & 0xFF00_0000, 0, "active bit set in header word");

        // live edit while running from RAM: new bytes must reach the ECU
        handle
            .send(WorkerCommand::RamTuneUpdate {
                rom_addr,
                bytes: vec![0x5Au8; 512],
            })
            .unwrap();
        let t0 = Instant::now();
        loop {
            let s = handle.ramtune.load_full();
            let tab = s.tables.iter().find(|t| t.rom_addr == rom_addr).unwrap();
            if !tab.modified {
                break;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "update not pushed: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        }
        let s = handle.ramtune.load_full();
        assert_eq!(s.last_error, None);
        // cannot release the slot of a table that is running from RAM
        handle
            .send(WorkerCommand::RamTuneAllocate { rom_addr })
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let s = handle.ramtune.load_full();
        assert!(
            s.last_error
                .as_deref()
                .unwrap_or_default()
                .contains("stop it before releasing")
        );
        // no step-skipping: activating a never-registered table errors,
        // and the engine stays alive
        handle
            .send(WorkerCommand::RamTuneActivate {
                rom_addr: 0x0000_4242,
            })
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let s = handle.ramtune.load_full();
        assert!(
            s.last_error
                .as_deref()
                .unwrap_or_default()
                .contains("not registered")
        );
        let tab = s.tables.iter().find(|t| t.rom_addr == rom_addr).unwrap();
        assert!(
            tab.active && tab.allocated,
            "guards must not disturb live state"
        );
        handle.shutdown();
    }

    #[test]
    fn manager_distinguishes_pending_allocation_from_observed_slots() {
        let mut l = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        let size = l.total_size();
        let rom = 0x3000u32;
        l.initialize(Some(vec![0; size]));
        l.register_table(RamTable::new(rom, vec![1; 4]));
        l.stage_allocation(rom).unwrap();
        let mut rt = RamTuneSnapshot {
            supported: true,
            ..Default::default()
        };
        let names = BTreeMap::from([(rom, "VE".into())]);
        ramtune_publish(&l, &names, &mut rt);
        assert_eq!(rt.remaining_bytes, Some(size - 8));
        assert!(rt.tables[0].pending());
        assert!(
            !rt.tables[0].allocated,
            "staging must not imply ECU acceptance"
        );
        assert!(rt.tables[0].ram_addr.is_none());

        assert!(
            l.push(&mut |_, _| Err(Error::Timeout), &mut |_, len| Ok(vec![
                0;
                len
            ]))
            .is_err()
        );
        ramtune_publish(&l, &names, &mut rt);
        assert!(rt.requires_refresh);
        assert!(rt.tables[0].pending());
        assert_eq!(rt.remaining_bytes, None);
    }

    #[test]
    fn manager_does_not_verify_malformed_directory_addresses() {
        let mut l = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        let mut image = vec![0; l.total_size()];
        image[4..8].copy_from_slice(&1u32.to_be_bytes());
        image[8..12].copy_from_slice(&0x3000u32.to_be_bytes());
        image[12..16].copy_from_slice(&DEFAULT_END_ADDR.to_be_bytes()); // past the last byte
        l.initialize(Some(image));
        let mut rt = RamTuneSnapshot {
            supported: true,
            ..Default::default()
        };
        ramtune_publish(&l, &BTreeMap::new(), &mut rt);
        assert!(!rt.directory_verified());
        assert_eq!(rt.remaining_bytes, None);
    }

    #[test]
    fn manager_does_not_guess_the_size_of_unregistered_ecu_slots() {
        let mut l = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        let size = l.total_size();
        let rom = 0x3000u32;
        let mut image = vec![0; size];
        image[4..8].copy_from_slice(&1u32.to_be_bytes());
        image[8..12].copy_from_slice(&rom.to_be_bytes());
        image[12..16].copy_from_slice(&((DEFAULT_START_ADDR + 16) | ACTIVE_BIT).to_be_bytes());
        l.initialize(Some(image));
        let mut rt = RamTuneSnapshot {
            supported: true,
            ..Default::default()
        };
        let mut names = BTreeMap::new();
        ramtune_publish(&l, &names, &mut rt);
        assert_eq!(rt.remaining_bytes, None);
        assert!(rt.tables[0].allocated && rt.tables[0].active);
        assert_eq!(rt.tables[0].num_bytes, 0);
        assert!(rt.tables[0].live.is_none());

        l.register_table(RamTable::new(rom, vec![0; 4]));
        names.insert(rom, "VE".into());
        ramtune_publish(&l, &names, &mut rt);
        assert_eq!(rt.remaining_bytes, Some(size - 20));
        assert_eq!(rt.tables[0].name, "VE");
        assert_eq!(rt.tables[0].live.as_deref(), Some(&[0; 4][..]));
    }

    #[test]
    fn ramtune_repull_adopts_ecu_truth() {
        // RAM_PERSIST scenario: the ECU keeps running tuned tables across
        // key cycles. A fresh RamTuneInit re-pull must pick the ECU's
        // current bytes back up as live ground truth (pull_seq bumps,
        // snapshot carries the live bytes commit_live_tune_to_rom bakes).
        let (log_tx, _log_rx) = bounded::<SampleFrame>(10);
        let ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_CAN, false);
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(builtin_param_set()),
            "mock-repull",
            5,
            Some(log_tx),
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        thread::sleep(Duration::from_millis(50));

        let rom_addr = 0x0009_1234u32;
        let rom_bytes: Vec<u8> = (0u8..=255).cycle().take(512).collect();
        handle
            .send(WorkerCommand::RamTuneRegister {
                name: "Test VE".into(),
                rom_addr,
                rom_bytes,
            })
            .unwrap();
        let t0 = Instant::now();
        loop {
            let s = handle.ramtune.load_full();
            if s.probed && !s.tables.is_empty() {
                break;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "never probed"
            );
            thread::sleep(Duration::from_millis(20));
        }
        handle
            .send(WorkerCommand::RamTuneAllocate { rom_addr })
            .unwrap();
        handle
            .send(WorkerCommand::RamTuneActivate { rom_addr })
            .unwrap();
        let t0 = Instant::now();
        loop {
            let s = handle.ramtune.load_full();
            if s.tables.iter().any(|t| t.active) {
                break;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "never active: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        }
        handle
            .send(WorkerCommand::RamTuneUpdate {
                rom_addr,
                bytes: vec![0x5Au8; 512],
            })
            .unwrap();
        let t0 = Instant::now();
        loop {
            let s = handle.ramtune.load_full();
            if !s.tables.iter().any(|t| t.modified) {
                break;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "update not pushed: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        }

        let seq0 = handle.ramtune.load_full().pull_seq;
        assert!(seq0 > 0, "initial probe counts as a pull");
        handle.send(WorkerCommand::RamTuneInit).unwrap();
        let t0 = Instant::now();
        let snap = loop {
            let s = handle.ramtune.load_full();
            if s.pull_seq > seq0 {
                break s;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(5),
                "repull never landed: {:?}",
                s.last_error
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(snap.last_error, None);
        let tab = snap.tables.iter().find(|t| t.rom_addr == rom_addr).unwrap();
        assert!(
            tab.active && tab.allocated,
            "ECU still runs the table from RAM"
        );
        assert_eq!(
            tab.live.as_deref(),
            Some(&[0x5Au8; 512][..]),
            "re-pull must adopt the ECU's current RAM bytes"
        );
        handle.shutdown();
    }

    /// the worker starts with no PHY attached: nothing touches a bus
    /// until Connect, and Disconnect closes the link even while the
    /// poll loop is running
    #[test]
    fn no_adapter_until_connect_and_disconnect_closes_link() {
        let (log_tx, _rx) = bounded::<SampleFrame>(100);
        let cols: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            20,
            Some(log_tx),
            None,
            cols,
        );
        let g = handle.status.load_full();
        assert!(
            g.interface.is_empty() && !g.connected,
            "adapter attached at startup"
        );
        drop(g);

        // Start with no adapter: idle NO_ADAPTER, zero samples, and
        // RAM-tune ops report the missing link instead of crashing
        handle.send(WorkerCommand::Start).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        handle.send(WorkerCommand::RamTuneInit).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let g = handle.status.load_full();
        assert_eq!(g.state, "NO_ADAPTER");
        assert_eq!(g.total_samples, 0, "polled a bus that was never connected");
        let snap = handle.ramtune.load_full();
        assert_eq!(snap.last_error.as_deref(), Some("no adapter connected"));
        drop((g, snap));

        // Connect attaches AND links: connected without pressing Start
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(MockCanPhy::new(EcuSim::new())),
                label: "mock".into(),
            })
            .unwrap();
        let mut tries = 0;
        loop {
            let g = handle.status.load_full();
            if g.interface == "mock" && g.connected {
                break;
            }
            tries += 1;
            assert!(tries < 100, "never linked: {:?}", g.state);
            drop(g);
            std::thread::sleep(Duration::from_millis(50));
        }
        // the poll loop was already running: samples must flow now
        let mut tries = 0;
        loop {
            if handle.status.load_full().total_samples > 0 {
                break;
            }
            tries += 1;
            assert!(tries < 100, "no samples on connected link");
            std::thread::sleep(Duration::from_millis(50));
        }

        // Disconnect detaches fully: polling pauses even though Start
        // is still on, and the state says so
        handle.send(WorkerCommand::Disconnect).unwrap();
        let mut tries = 0;
        loop {
            let g = handle.status.load_full();
            if g.interface.is_empty() && !g.connected {
                break;
            }
            tries += 1;
            assert!(tries < 100, "link survived disconnect: {:?}", g.state);
            drop(g);
            std::thread::sleep(Duration::from_millis(50));
        }
        let n = handle.status.load_full().total_samples;
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            handle.status.load_full().total_samples,
            n,
            "kept polling after disconnect"
        );
        handle.shutdown();
    }

    // ---------------- phy bring-up ----------------

    /// MockCanPhy whose initialize() always fails, like an OpenPort
    /// cable that is unplugged, busy, or driver-misbound
    struct BrokenInitPhy(MockCanPhy);
    impl Phy for BrokenInitPhy {
        fn initialize(&mut self) -> rt_core::error::Result<()> {
            Err(rt_core::error::Error::Other("cable not ready".into()))
        }
        fn terminate(&mut self) {
            self.0.terminate()
        }
        fn framing(&self) -> crate::phy::Framing {
            self.0.framing()
        }
        fn read(&mut self, n: usize, t: u32) -> Vec<crate::phy::CanFrame> {
            self.0.read(n, t)
        }
        fn write(&mut self, id: u32, p: &[u8], t: u32) -> rt_core::error::Result<()> {
            self.0.write(id, p, t)
        }
        fn clear_buffers(&mut self) {
            self.0.clear_buffers()
        }
    }

    #[test]
    fn automatic_reconnect_invalidates_ramtune_window() {
        use crate::phy::{CanFrame, Framing};
        struct RebootPhy(MockCanPhy, Arc<AtomicBool>);
        impl Phy for RebootPhy {
            fn initialize(&mut self) -> Result<()> {
                self.0.initialize()
            }
            fn terminate(&mut self) {
                self.0.terminate();
            }
            fn framing(&self) -> Framing {
                self.0.framing()
            }
            fn read(&mut self, count: usize, timeout: u32) -> Vec<CanFrame> {
                self.0.read(count, timeout)
            }
            fn clear_buffers(&mut self) {
                self.0.clear_buffers();
            }
            fn write(&mut self, id: u32, bytes: &[u8], timeout: u32) -> Result<()> {
                if self.1.swap(false, Ordering::SeqCst) {
                    self.0 = MockCanPhy::new(EcuSim::new());
                    return Err(Error::Other("mock link lost during reboot".into()));
                }
                self.0.write(id, bytes, timeout)
            }
        }
        let reboot = Arc::new(AtomicBool::new(false));
        let mut translator = Translator::new(builtin_param_set());
        assert!(translator.set_param_enabled("Speed", true));
        translator.replan();
        let mut handle = spawn_worker(
            Some(Box::new(RebootPhy(
                MockCanPhy::new(EcuSim::new()),
                reboot.clone(),
            ))),
            translator,
            "mock-reboot",
            5,
            None,
            None,
            Default::default(),
        );
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !condition() {
                assert!(
                    Instant::now() < deadline,
                    "worker did not reach expected state"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        handle.send(WorkerCommand::RamTuneInit).unwrap();
        wait(&|| handle.ramtune.load().supported);
        let pull_seq = handle.ramtune.load().pull_seq;
        let samples = handle.status.load().total_samples;
        reboot.store(true, Ordering::SeqCst);
        handle.send(WorkerCommand::Start).unwrap();
        wait(&|| {
            let s = handle.status.load();
            s.write_errors > 0 && s.connected && s.total_samples > samples
        });
        let st = handle.status.load();
        let error = st
            .last_poll_error
            .as_deref()
            .expect("last failure survives re-identification");
        assert!(
            error.starts_with("A8 transmit (") && error.ends_with("mock link lost during reboot"),
            "{error}"
        );
        assert!(st.poll_addresses > 0);
        assert!(!handle.ramtune.load().supported);
        assert_eq!(handle.ramtune.load().pull_seq, pull_seq);
        handle.send(WorkerCommand::RamTuneInit).unwrap();
        wait(&|| handle.ramtune.load().pull_seq > pull_seq);
        assert!(handle.ramtune.load().supported);
        handle.shutdown();
    }

    /// live-bench regression: Connect must initialize the PHY before
    /// any SSM transaction; a phy that fails bring-up reports
    /// CONNECT_RETRY, never a fake link, and never polls a dead bus
    #[test]
    fn connect_bring_up_failure_stays_retry() {
        let (log_tx, _rx) = bounded::<SampleFrame>(100);
        let cols: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            20,
            Some(log_tx),
            None,
            cols,
        );
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(BrokenInitPhy(MockCanPhy::new(EcuSim::new()))),
                label: "broken".into(),
            })
            .unwrap();
        let mut tries = 0;
        loop {
            let g = handle.status.load_full();
            if g.interface == "broken" {
                assert!(!g.connected, "linked a phy that failed initialize");
                assert_eq!(g.state, "CONNECT_RETRY");
                assert_eq!(g.total_samples, 0);
                break;
            }
            tries += 1;
            assert!(tries < 100, "Connect never processed");
            drop(g);
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.shutdown();
    }

    // ---------------- unpaced (adapter-bound) links ----------------

    /// MockCanPhy dressed up as a real adapter: instant transactions
    /// but declaring itself UNpaced, like OpenPortIso15765 does
    struct FastPhy(MockCanPhy);
    impl Phy for FastPhy {
        fn initialize(&mut self) -> rt_core::error::Result<()> {
            self.0.initialize()
        }
        fn terminate(&mut self) {
            self.0.terminate()
        }
        fn framing(&self) -> crate::phy::Framing {
            self.0.framing()
        }
        fn read(&mut self, n: usize, t: u32) -> Vec<crate::phy::CanFrame> {
            self.0.read(n, t)
        }
        fn write(&mut self, id: u32, p: &[u8], t: u32) -> rt_core::error::Result<()> {
            self.0.write(id, p, t)
        }
        fn clear_buffers(&mut self) {
            self.0.clear_buffers()
        }
        fn paced(&self) -> bool {
            false
        }
    }

    #[test]
    fn unpaced_phy_is_not_artificially_capped() {
        let (log_tx, log_rx) = bounded::<SampleFrame>(100_000);
        let mut tr = Translator::new(builtin_param_set());
        for n in ["RPM", "CLT", "Speed"] {
            tr.set_param_enabled(n, true);
        }
        let mut handle = spawn_worker(
            Some(Box::new(FastPhy(MockCanPhy::new(EcuSim::new())))),
            tr,
            "fastmock",
            33, // same 30 Hz interval the paced path would honor
            Some(log_tx),
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let mut count = 0usize;
        while log_rx.try_recv().is_ok() {
            count += 1;
        }
        let st = handle.status.load_full();
        // a paced link would deliver ~30; the unpaced loop is bounded
        // only by transaction speed (in-memory here: thousands)
        assert!(
            count > 600,
            "unpaced loop must far exceed the 30 Hz cap, got {count}/s"
        );
        assert_eq!(
            st.target_sample_hz, 0,
            "unpaced link reports no fixed target"
        );
        assert!(
            st.actual_sample_hz > 100.0,
            "measured rate should reflect the adapter, got {}",
            st.actual_sample_hz
        );
        handle.send(WorkerCommand::Shutdown).unwrap();
        handle.thread.take().unwrap().join().unwrap();
    }

    #[test]
    fn ramtune_probe_handles_unsupported_cleanly_and_enumerates_active_tables() {
        // 1. Unsupported firmware: probe returns probed=true, supported=false, last_error=None
        let mut stock_sim = EcuSim::new();
        stock_sim.set_ramtune_fixture(
            b"STOCKROM",
            0x93F4C,
            0xEFB00,
            DEFAULT_START_ADDR,
            DEFAULT_END_ADDR,
        );
        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            10,
            None,
            None,
            Default::default(),
        );
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(MockCanPhy::new(stock_sim)),
                label: "mock".into(),
            })
            .unwrap();
        // Wait for ecu_init
        let t0 = Instant::now();
        while !handle.status.load().connected {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let (reply, recv) = std::sync::mpsc::channel();
        handle
            .send(WorkerCommand::RamTuneProbe {
                expected_rom_id: Some((0x2000, b"STOCKROM".to_vec())),
                reply,
            })
            .unwrap();
        let snap = recv
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .expect("matching ROM ID should run probe");
        assert!(snap.probed);
        assert!(!snap.supported);
        assert!(
            snap.last_error.is_none(),
            "probe on unsupported ECU must not set last_error: {:?}",
            snap.last_error
        );
        handle.shutdown();

        // 2. Supported firmware with 2 pre-existing tables in ECU RAM:
        //    Table A (0x010000) loaded in RAM (not active)
        //    Table B (0x010100) running from RAM (active)
        let mut sim = EcuSim::new();
        let t_a = 0x010000u32;
        let t_b = 0x010100u32;
        let data_a = vec![10u8, 20, 30, 40];
        let data_b = vec![55u8, 66, 77, 88];
        let mut lt = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        lt.initialize(Some(vec![
            0u8;
            (DEFAULT_END_ADDR - DEFAULT_START_ADDR) as usize
        ]));
        lt.register_table(RamTable::new(t_a, data_a.clone()));
        lt.register_table(RamTable::new(t_b, data_b.clone()));
        lt.stage_allocation(t_a).unwrap();
        lt.stage_allocation(t_b).unwrap();
        let mut lt2 = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        lt2.register_table(RamTable::new(t_a, data_a.clone()));
        lt2.register_table(RamTable::new(t_b, data_b.clone()));
        lt2.initialize(Some(lt.staged_bytes().unwrap().to_vec()));
        lt2.stage_activation(t_b).unwrap();
        // Write the staged window directly into EcuSim's RAM-tune window via B7
        let staged = lt2.staged_bytes().unwrap().to_vec();
        for (i, chunk) in staged.chunks(56).enumerate() {
            let addr = DEFAULT_START_ADDR + (i * 56) as u32;
            let mut req = Vec::with_capacity(5 + chunk.len());
            req.push(0xB7);
            req.push(((addr >> 16) & 0xFF) as u8);
            req.push(((addr >> 8) & 0xFF) as u8);
            req.push((addr & 0xFF) as u8);
            req.push((chunk.len() - 1) as u8);
            req.extend_from_slice(chunk);
            let resp = sim.handle(&req).expect("B7 write");
            assert_eq!(resp[0], 0xF7);
        }

        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            10,
            None,
            None,
            Default::default(),
        );
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(MockCanPhy::new(sim)),
                label: "mock".into(),
            })
            .unwrap();
        let t0 = Instant::now();
        while !handle.status.load().connected {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }

        // Mismatched ROM ID: must skip all RAM-tuning checks and return Ok(None)
        let (reply, recv) = std::sync::mpsc::channel();
        handle
            .send(WorkerCommand::RamTuneProbe {
                expected_rom_id: Some((0x2000, b"OTHERROM".to_vec())),
                reply,
            })
            .unwrap();
        let mismatch = recv.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(
            mismatch.is_none(),
            "mismatched ROM ID must skip RAM-tuning probe"
        );
        assert!(
            !handle.ramtune.load().probed,
            "mismatched ROM ID must not mark ramtune probed"
        );

        // Matching ROM ID BEFORE any tables are registered: both tables must appear with
        // accurate allocated + active flags straight from the ECU directory.
        let (reply, recv) = std::sync::mpsc::channel();
        handle
            .send(WorkerCommand::RamTuneProbe {
                expected_rom_id: Some((0x2000, b"A2TBAM16".to_vec())),
                reply,
            })
            .unwrap();
        let snap = recv
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .expect("matching ROM ID must probe");
        assert!(snap.probed && snap.supported);
        assert!(snap.last_error.is_none());
        let sa = snap
            .tables
            .iter()
            .find(|t| t.rom_addr == t_a)
            .expect("table A enumerated");
        let sb = snap
            .tables
            .iter()
            .find(|t| t.rom_addr == t_b)
            .expect("table B enumerated");
        assert!(
            sa.allocated && !sa.active,
            "table A should be allocated and inactive"
        );
        assert!(
            sb.allocated && sb.active,
            "table B should be allocated and active"
        );

        // Now register both tables + barrier -> live/staged bytes adopted
        handle
            .send(WorkerCommand::RamTuneRegister {
                name: "Table A".into(),
                rom_addr: t_a,
                rom_bytes: vec![0; 4],
            })
            .unwrap();
        handle
            .send(WorkerCommand::RamTuneRegister {
                name: "Table B".into(),
                rom_addr: t_b,
                rom_bytes: vec![0; 4],
            })
            .unwrap();
        let (reply, recv) = std::sync::mpsc::channel();
        handle
            .send(WorkerCommand::RamTuneBarrier { reply })
            .unwrap();
        let adopted = recv.recv_timeout(Duration::from_secs(5)).unwrap();
        let sa = adopted.tables.iter().find(|t| t.rom_addr == t_a).unwrap();
        let sb = adopted.tables.iter().find(|t| t.rom_addr == t_b).unwrap();
        assert_eq!(sa.name, "Table A");
        assert_eq!(sa.live.as_deref(), Some(data_a.as_slice()));
        assert!(!sa.active);
        assert_eq!(sb.name, "Table B");
        assert_eq!(sb.live.as_deref(), Some(data_b.as_slice()));
        assert!(sb.active);
        handle.shutdown();
    }
}
