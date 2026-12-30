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
//!
//! Commands (start/stop/params/unlock/write) arrive on a channel and
//! are drained between poll cycles, so nothing contends with the
//! request/response path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use arc_swap::ArcSwap;
use crossbeam_channel::{Sender, bounded};

use rt_core::error::{Error, Result};
use rt_core::gauges::Dashboard;
use rt_core::loggerdef::LoggerDef;
use rt_core::rom_identity::RomIdentity;
use rt_core::snapshot::{ParamSnapshot, RamTuneSnapshot, SampleFrame, WorkerStatus};
use rt_core::translator::Translator;
use rt_core::tunestore::StoredScan;

use crate::diagnostics::{Operation, Report};
use crate::markers::MarkerPort;
use crate::phy::Phy;

pub mod assist;
mod commands;
mod link;
mod log_csv;
mod ramtune;
mod reads;
mod run;

pub use log_csv::{LogData, read_log_csv, write_csv, write_take_csv};

/// Given a table's current cell block, return (byte offset, replacement bytes).
pub type CellEdit = Box<dyn FnOnce(&[u8]) -> Result<Vec<(usize, Vec<u8>)>> + Send>;

pub enum WorkerCommand {
    TuneWindow {
        seconds: u32,
        reply: std::sync::mpsc::Sender<assist::Window>,
    },
    BeginTrial {
        proposal: Box<rt_core::assist::Proposal>,
        ticket: u64,
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
    EndTrial {
        id: String,
        keep: bool,
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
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
        reply: std::sync::mpsc::Sender<Result<crate::ssm_can::denso_write::FlashWriteReport>>,
    },
    /// A backup of this ECU is complete on disk and can be restored. Until
    /// then the previous one stays on record.
    RecordBackup {
        record: rt_core::snapshot::BackupRecord,
        reply: std::sync::mpsc::Sender<()>,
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
    /// With a `rom`, first reads its internal ID and checksum from the ECU.
    /// Another ID invalidates any stale RAM-tune state, skips all RAM-tuning
    /// checks and replies `Ok(None)`. Another revision is still read: use
    /// [`RomIdentity::runs_on`] before taking the tables for the ROM's own.
    /// Unlike RamTunePullSnapshot, an unsupported firmware or unconnected bus
    /// leaves `last_error` clear.
    RamTuneProbe {
        rom: Option<RomIdentity>,
        reply: std::sync::mpsc::Sender<Result<Option<RamTuneSnapshot>>>,
    },
    /// Pull and return the result of this specific request to the caller. With
    /// a `rom`, only from an ECU that runs it.
    RamTunePullSnapshot {
        rom: Option<RomIdentity>,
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
    /// Run these RAM-tune commands only if the ECU runs the given ROM. Table
    /// addresses and values come from the open ROM: on an ECU that runs
    /// another one they can mean something else.
    RamTuneForRom {
        rom: RomIdentity,
        commands: Vec<WorkerCommand>,
    },
    /// register a ROM table's current bytes with the live-tune engine
    RamTuneRegister {
        name: String,
        rom_addr: u32,
        rom_bytes: Vec<u8>,
    },
    /// give a registered table a RAM slot, or release it; asking for the
    /// state it is already in does nothing
    RamTuneAllocate {
        rom_addr: u32,
        on: bool,
    },
    /// run a table from RAM (only legal once allocated), or stop; asking
    /// for the state it is already in does nothing
    RamTuneActivate {
        rom_addr: u32,
        on: bool,
    },
    /// read-modify-write of individual cells: `edit` runs on the bus
    /// thread against the current staged copy, so queued edits build on
    /// each other, then the result is staged and pushed to the ECU
    RamTuneEditCells {
        rom_addr: u32,
        edit: CellEdit,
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
    pub trial: Arc<ArcSwap<assist::TrialStatus>>,
    pub trial_events: crossbeam_channel::Receiver<assist::TrialStatus>,
    pub trial_control: Arc<assist::Control>,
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
/// A2TB000N: may be read without a verified RAM-tune directory.
const RAM_SNAPSHOT_ECU: &str = "52125A5007";

/// Accept only the two canonical address forms for SH7058 on-chip RAM.
pub fn ram_snapshot_wire_address(address: u32, length: usize) -> Option<u32> {
    let address = match address {
        0xFFFF0000..=0xFFFFBFFF => address & 0x00FF_FFFF,
        0x00FF0000..=0x00FFBFFF => address,
        _ => return None,
    };
    ((1..=RAM_SNAPSHOT_MAX_BYTES).contains(&length) && address + length as u32 <= 0x00FFC000)
        .then_some(address)
}

impl WorkerHandle {
    pub fn send(&self, cmd: WorkerCommand) -> Result<()> {
        if matches!(
            cmd,
            WorkerCommand::Stop
                | WorkerCommand::Disconnect
                | WorkerCommand::Connect { .. }
                | WorkerCommand::Shutdown
        ) || matches!(&cmd,WorkerCommand::EndTrial{id,keep:false,..} if self.trial.load().id==*id)
        {
            // The bus may be in read-only preflight. Cancel before queueing
            // so a pending human request cannot turn into a later write.
            self.trial_control.cancel();
        }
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
    translator: Translator,
    interface: &str,
    sample_interval_ms: u64,
    log_tx: Option<SampleSink>,
    logger: Option<LoggerDef>,
    columns: Arc<Mutex<ColumnLayout>>,
) -> WorkerHandle {
    let (cmd_tx, cmd_rx) = bounded::<WorkerCommand>(64);
    let latest = Arc::new(ArcSwap::from_pointee(ParamSnapshot::default()));
    let status = Arc::new(ArcSwap::from_pointee(WorkerStatus::default()));
    let ramtune = Arc::new(ArcSwap::from_pointee(ramtune::empty_ramtune()));
    let trial = Arc::new(ArcSwap::from_pointee(assist::TrialStatus::default()));
    let trial_control = Arc::new(assist::Control::default());
    let (trial_tx, trial_events) = bounded(128);
    let shutdown = Arc::new(AtomicBool::new(false));
    let markers = Arc::new(MarkerPort::new());
    let gauges = Arc::new(Mutex::new(Dashboard::default()));
    let wideband = Arc::new(crate::wideband::Wideband::default());
    let analysis = Arc::new(crate::wideband_analysis::Control::default());

    let io = run::WorkerIo {
        trial: trial.clone(),
        trial_tx,
        trial_control: trial_control.clone(),
        cmd_rx,
        log_tx,
        latest: latest.clone(),
        status: status.clone(),
        ramtune: ramtune.clone(),
        shutdown: shutdown.clone(),
        columns,
        markers: markers.clone(),
        gauges: gauges.clone(),
        wideband: wideband.clone(),
    };
    let interface = interface.to_string();
    let control = analysis.clone();
    // Built on the bus thread: opening the PHY can block.
    let thread = thread::Builder::new()
        .name("rt-comms".into())
        .spawn(move || {
            run::Worker::new(
                phy,
                translator,
                interface,
                sample_interval_ms,
                logger,
                control,
                io,
            )
            .run();
        })
        .expect("spawn rt-comms thread");

    WorkerHandle {
        trial,
        trial_events,
        trial_control,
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

#[cfg(test)]
mod tests {
    use super::link::clear_link;
    use super::ramtune::{RtOp, ramtune_handle, ramtune_publish, ramtune_window, write_ram};
    use super::*;
    use crate::ecusim::EcuSim;
    use crate::livatune::{
        ACTIVE_BIT, DEFAULT_END_ADDR, DEFAULT_START_ADDR, MerpModLiveTune, RamTable,
    };
    use crate::markers::LogMarker;
    use crate::mockphy::MockCanPhy;
    use crate::ssm_can::{Endpoint, SsmCan};
    use rt_core::defs::builtin_param_set;
    use rt_core::security::KEYMAT_A2TB000N_CAN;
    use std::collections::BTreeMap;
    use std::time::Duration;

    /// A ROM known by its ID only.
    fn by_id(id: &[u8]) -> RomIdentity {
        RomIdentity {
            id: (0x2000, id.to_vec()),
            checksums: vec![],
        }
    }

    #[test]
    fn clearing_the_link_forgets_every_ecu_specific_field() {
        let mut st = WorkerStatus {
            connected: true,
            ecu_id: "52125A5007".into(),
            connection_epoch: 3,
            simulated_diagnostics: true,
            obd_candidate: true,
            mock_flash_backup: true,
            denso_backup: Some("profile"),
            security_unlocked: true,
            push_hz: 100.0,
            ..Default::default()
        };
        let probe = rt_core::patch_catalog::MerpModProbe::read(&st, None, |_| None);
        assert_ne!(probe, Default::default());
        st.merpmod = probe;
        clear_link(&mut st);
        assert!(!st.connected && st.ecu_id.is_empty() && st.vehicle_info.is_none());
        assert!(!st.simulated_diagnostics && !st.obd_candidate && !st.mock_flash_backup);
        assert!(st.denso_backup.is_none() && !st.security_unlocked && st.push_hz == 0.0);
        assert_eq!(st.merpmod, Default::default());
        // the epoch only moves forward, so old confirmations stay invalid
        assert_eq!(st.connection_epoch, 3);
    }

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
    #[ignore = "needs the private fixtures/ folder"]
    fn worker_param_list_resolves_from_logger_defs_private_files() {
        let root = std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(f) = rt_core::loggerdef::find_logger_defs(root) else {
            panic!("needs the private fixtures/ folder");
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
    #[ignore = "needs the private fixtures/ folder"]
    fn worker_keeps_builtin_for_unknown_ecu_id_private_files() {
        let root = std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(f) = rt_core::loggerdef::find_logger_defs(root) else {
            panic!("needs the private fixtures/ folder");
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
        const OLD: (u32, u32) = (0xFFB974, 0xFFBD00);
        const LARGE: (u32, u32) = (0xFFAEC4, 0xFFBF00);
        for (cal, hook, window, supported) in [
            (b"A2UIAM16", 0xFF9E0, OLD, true),
            (b"A2UIAM16", 0xFF9E0, LARGE, true),
            // same hook, mismatched windows
            (b"A2UIAM16", 0xFF9E0, (OLD.0, 0xFFBC00), false),
            (b"A2UIAM16", 0xFF9E0, (OLD.0, LARGE.1), false),
            (b"A2UIAM16", 0x8F3BC, OLD, false),
            (b"A2UI001L", 0x8F3BC, OLD, false),
            (b"A2TBAM16", 0xEFB00, (0xFFB124, 0xFFBF90), true),
            (b"A2TBAM16", 0xEFB00, (0xFFB124, 0xFFBF00), true),
            (b"A2TBAM16", 0xEFB00, (0xFFB124, 0xFFBE00), false),
            (b"A2TBAM16", 0x93C24, (0xFFB124, 0xFFBF00), false),
        ] {
            let dispatch = if cal == b"A2TBAM16" { 0x93F4C } else { 0x8F6BC };
            let bounds = if supported { window } else { (0, 0) };
            // Intentionally keep the familiar A2TB ECU ID; it is not a cal ID.
            let mut ecu = EcuSim::with_options("52125A5007", false, KEYMAT_A2TB000N_CAN, false);
            ecu.set_ramtune_fixture(cal, dispatch, hook, window.0, window.1);
            let mut ecu = SsmCan::new(Box::new(MockCanPhy::new(ecu)), Endpoint::Ecu);
            ecu.ecu_init().unwrap();
            let mut client = Some(ecu);
            let mut st = WorkerStatus {
                connected: true,
                ..Default::default()
            };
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
                    RtOp::Allocate {
                        rom_addr: addr,
                        on: true,
                    },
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
                    RtOp::Activate {
                        rom_addr: addr,
                        on: true,
                    },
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
    fn ramtune_window_of_a_new_rom_comes_from_its_patch_and_the_ecu() {
        // MerpMod's B7 handler (GPL), as in the A2UG002T build.
        const CODE: &str = "\
            2f862f962fa62fb62fc62fd62fe64f227ff0684de00538028b52e03c3806894fd5316683e4b7\
            644cd035400b0009da2e69a4699c491860a4600c390c491860a4600c390c6da46ddc6cd37c01\
            608370fc30c08b35d02839028b35d02839028932619331cc30128b2ed022290b60a429007901\
            4c108bfad51de0f72500750125d075ffd11be0022101e4b7644ce602d01d400b0009e4b7644c\
            d51be608d019400b0009e0b7600c2f02d1116011600d1f01e0001f021f03d015400b64f3a00a\
            0009e513a0010009e522e4b7644ce602d010400b00097f104f266ef66df66cf66bf66af669f6";
        const HOOK: u32 = 0x7B210;
        let code: Vec<u8> = (0..CODE.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&CODE[i..i + 2], 16).unwrap())
            .collect();
        let window = |id: &str, handler: u32, code: &[u8], start: u32, end: u32| {
            let mut sim = EcuSim::with_options(id, false, KEYMAT_A2TB000N_CAN, false);
            sim.set_ramtune_fixture(b"A2UGAM16", HOOK, handler, start, end);
            sim.set_fixture_bytes(handler, code);
            let mut ecu = SsmCan::new(Box::new(MockCanPhy::new(sim)), Endpoint::Ecu);
            ecu.ecu_init().unwrap();
            ramtune_window(&mut ecu).map_err(|e| e.to_string())
        };
        let (id, handler) = ("4B52584207", 0xF_F9E0);
        let good = (0xFF_A6E4, 0xFF_BF00);

        let none = window("4B52584299", handler, &code, good.0, good.1);
        assert!(none.unwrap_err().contains(".patch file"));

        let hook = rt_core::rom_hooks::Hook {
            address: HOOK,
            stock: 0x7_AF10,
        };
        let hooks = rt_core::rom_hooks::RomHooks {
            ecu_id: 0,
            hooks: [("Dynamic RAM Tuning - B7 direct dispatch".into(), hook)].into(),
        };
        let path = rt_core::fsutil::app_dir().join("rom-hooks.json");
        let store = BTreeMap::from([(id, hooks)]);
        rt_core::fsutil::write_json_atomic(&path, &store).unwrap();

        assert_eq!(window(id, handler, &code, good.0, good.1), Ok(good));
        let stock = window(id, 0x7AF10, &code, good.0, good.1);
        assert!(stock.unwrap_err().contains("not installed"));
        let mut other = code.clone();
        other[100] ^= 1;
        let other = window(id, handler, &other, good.0, good.1);
        assert!(other.unwrap_err().contains("another version"));
        for (start, end) in [
            (0xFF_A6E6, good.1),
            (good.0, 0xFF_C004),
            (0xFE_FF00, good.1),
        ] {
            let bad = window(id, handler, &code, start, end);
            assert!(bad.unwrap_err().contains("not valid"));
        }
    }

    /// An ECU that does not answer until `awake` is set.
    struct SleepingEcu {
        ecu: MockCanPhy,
        awake: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Phy for SleepingEcu {
        fn initialize(&mut self) -> Result<()> {
            self.ecu.initialize()
        }
        fn terminate(&mut self) {
            self.ecu.terminate();
        }
        fn framing(&self) -> crate::phy::Framing {
            self.ecu.framing()
        }
        fn read(&mut self, num_msgs: usize, timeout_ms: u32) -> Vec<crate::phy::CanFrame> {
            self.ecu.read(num_msgs, timeout_ms)
        }
        fn write(&mut self, can_id: u32, payload: &[u8], timeout_ms: u32) -> Result<()> {
            if !self.awake.load(Ordering::Relaxed) {
                return Err(Error::Timeout);
            }
            self.ecu.write(can_id, payload, timeout_ms)
        }
        fn clear_buffers(&mut self) {
            self.ecu.clear_buffers();
        }
        fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
            self.ecu.enable_broadcast(ids)
        }
        fn send_push_v2(&mut self, frame: [u8; 8]) -> Result<()> {
            self.ecu.send_push_v2(frame)
        }
        fn take_raw(&mut self) -> Vec<crate::phy::CanFrame> {
            self.ecu.take_raw()
        }
    }

    #[test]
    fn a_live_tune_command_brings_up_the_whole_link() {
        let awake = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let phy = SleepingEcu {
            ecu: MockCanPhy::new(EcuSim::new()),
            awake: awake.clone(),
        };
        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            5,
            None,
            None,
            Default::default(),
        );
        let pull = || {
            let (reply, recv) = std::sync::mpsc::channel();
            handle
                .send(WorkerCommand::RamTunePullSnapshot { rom: None, reply })
                .unwrap();
            recv.recv_timeout(Duration::from_secs(20)).unwrap()
        };
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(phy),
                label: "mock".into(),
            })
            .unwrap();
        let error = pull().err().unwrap().to_string();
        assert!(error.contains("connect"), "{error}");
        assert!(!handle.status.load().connected);

        awake.store(true, Ordering::Relaxed);
        assert!(pull().is_ok());
        let t0 = Instant::now();
        while !handle.status.load().dynamic_push_v2.capable {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "Push is missing after a live-tune reconnect"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let st = handle.status.load_full();
        assert!(st.connected && st.state == "ATTACHED", "{}", st.state);
        assert_eq!(st.connection_epoch, 1);
        handle.shutdown();
    }

    #[test]
    fn ram_commands_for_another_rom_write_nothing() {
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(EcuSim::new()))),
            Translator::new(builtin_param_set()),
            "mock",
            5,
            None,
            None,
            Default::default(),
        );
        let run = |id: &[u8], checksums: &[u32]| {
            let rom_addr = 0x3000;
            let commands = vec![
                WorkerCommand::RamTuneRegister {
                    name: "T".into(),
                    rom_addr,
                    rom_bytes: vec![1, 2, 3, 4],
                },
                WorkerCommand::RamTuneAllocate { rom_addr, on: true },
                WorkerCommand::RamTuneActivate { rom_addr, on: true },
            ];
            let rom = RomIdentity {
                id: (0x2000, id.to_vec()),
                checksums: checksums.to_vec(),
            };
            handle
                .send(WorkerCommand::RamTuneForRom { rom, commands })
                .unwrap();
            let (reply, recv) = std::sync::mpsc::channel();
            handle
                .send(WorkerCommand::RamTuneBarrier { reply })
                .unwrap();
            recv.recv_timeout(Duration::from_secs(20)).unwrap()
        };
        let other = run(b"A2UIAM16", &[]);
        assert!(other.tables.is_empty());
        assert!(
            other
                .last_error
                .unwrap()
                .contains("does not run the open ROM")
        );
        // the same calibration ID, but the ROM was changed since
        let revised = run(b"A2TBAM16", &[1]);
        assert!(revised.tables.is_empty());
        assert_eq!(revised.rom_checksum, Some(crate::ecusim::SIM_ROM_CHECKSUM));
        assert!(revised.last_error.unwrap().contains("another revision"));
        let same = run(b"A2TBAM16", &[1, crate::ecusim::SIM_ROM_CHECKSUM]);
        assert_eq!(same.last_error, None);
        assert!(same.tables.len() == 1 && same.tables[0].active);
        // the check comes before every command, not only the first
        let other = run(b"A2UIAM16", &[]);
        assert!(
            other
                .last_error
                .unwrap()
                .contains("does not run the open ROM")
        );
        assert_eq!(other.tables, same.tables);
        let revised = run(b"A2TBAM16", &[1]);
        assert!(revised.last_error.unwrap().contains("another revision"));
        assert_eq!(revised.tables, same.tables);
        handle.shutdown();
    }

    /// RAM reads need the connected ECU named, and on an ECU other than
    /// A2TB000N also a verified RAM-tune directory on this connection.
    #[test]
    fn ram_snapshot_accepts_ecus_with_verified_ram_tuning() {
        let (log_tx, _log_rx) = bounded::<SampleFrame>(10);
        let ecu = EcuSim::with_options("DEADBEEF01", false, KEYMAT_A2TB000N_CAN, true);
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(builtin_param_set()),
            "mock-ram-read",
            5,
            Some(log_tx),
            None,
            Default::default(),
        );
        let wait = |done: &dyn Fn() -> bool| {
            let t0 = Instant::now();
            while !done() {
                assert!(t0.elapsed() < Duration::from_secs(5), "timed out");
                thread::sleep(Duration::from_millis(10));
            }
        };
        let read = |ecu: &str| {
            let (reply, recv) = std::sync::mpsc::channel();
            handle
                .send(WorkerCommand::ReadRamBlock {
                    address: 0xFFFF_3B00,
                    length: 32,
                    expected_ecu_id: ecu.into(),
                    deadline: Instant::now() + Duration::from_secs(3),
                    reply,
                })
                .unwrap();
            recv.recv_timeout(Duration::from_secs(5)).unwrap()
        };
        // the attached adapter is initialised by Start
        handle.send(WorkerCommand::Start).unwrap();
        wait(&|| handle.status.load().ecu_id == "DEADBEEF01");
        let refused = read("DEADBEEF01").unwrap_err().to_string();
        assert!(refused.contains("verified"), "{refused}");

        handle.send(WorkerCommand::RamTuneInit).unwrap();
        wait(&|| handle.ramtune.load().directory_verified());
        assert_eq!(read("DEADBEEF01").unwrap().len(), 32);
        for other in ["52125A5007", ""] {
            let refused = read(other).unwrap_err().to_string();
            assert!(refused.contains("is connected"), "{refused}");
        }
        handle.shutdown();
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
            .send(WorkerCommand::RamTuneAllocate { rom_addr, on: true })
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
            .send(WorkerCommand::RamTuneActivate { rom_addr, on: true })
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
            .send(WorkerCommand::RamTuneEditCells {
                rom_addr,
                edit: Box::new(|_| Ok(vec![(0, vec![0x5Au8; 512])])),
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
            .send(WorkerCommand::RamTuneAllocate {
                rom_addr,
                on: false,
            })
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
                on: true,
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
            .send(WorkerCommand::RamTuneAllocate { rom_addr, on: true })
            .unwrap();
        handle
            .send(WorkerCommand::RamTuneActivate { rom_addr, on: true })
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
            .send(WorkerCommand::RamTuneEditCells {
                rom_addr,
                edit: Box::new(|_| Ok(vec![(0, vec![0x5Au8; 512])])),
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

    /// MockCanPhy whose ECU answers only while the flag is set.
    struct SilentPhy(MockCanPhy, Arc<AtomicBool>);
    impl Phy for SilentPhy {
        fn initialize(&mut self) -> Result<()> {
            self.0.initialize()
        }
        fn terminate(&mut self) {
            self.0.terminate();
        }
        fn framing(&self) -> crate::phy::Framing {
            self.0.framing()
        }
        fn read(&mut self, count: usize, timeout: u32) -> Vec<crate::phy::CanFrame> {
            if self.1.load(Ordering::SeqCst) {
                return self.0.read(count, timeout);
            }
            std::thread::sleep(Duration::from_millis(timeout.min(20).into()));
            Vec::new()
        }
        fn write(&mut self, id: u32, payload: &[u8], timeout: u32) -> Result<()> {
            if self.1.load(Ordering::SeqCst) {
                return self.0.write(id, payload, timeout);
            }
            Ok(())
        }
        fn clear_buffers(&mut self) {
            self.0.clear_buffers();
        }
    }

    #[test]
    fn logging_can_be_stopped_while_the_ecu_is_silent() {
        let answers = Arc::new(AtomicBool::new(false));
        let mut handle = spawn_worker(
            Some(Box::new(SilentPhy(
                MockCanPhy::new(EcuSim::new()),
                answers.clone(),
            ))),
            Translator::new(builtin_param_set()),
            "mock",
            20,
            None,
            None,
            Default::default(),
        );
        let wait = |want: &dyn Fn(&WorkerStatus) -> bool| {
            let end = Instant::now() + Duration::from_secs(15);
            while !want(&handle.status.load()) {
                assert!(Instant::now() < end, "{:?}", handle.status.load());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        handle.send(WorkerCommand::Start).unwrap();
        wait(&|s| s.running && !s.connected && s.state == "RETRY_CONNECT");
        handle.send(WorkerCommand::Stop).unwrap();
        wait(&|s| !s.running && s.state == "STOPPED");
        // and the retry still picks up an ECU that wakes
        handle.send(WorkerCommand::Start).unwrap();
        wait(&|s| s.running);
        answers.store(true, Ordering::SeqCst);
        wait(&|s| s.connected && s.state == "LOGGING" && s.total_samples > 0);
        handle.shutdown();
    }

    #[test]
    fn connecting_after_start_reports_logging() {
        let mut handle = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            20,
            None,
            None,
            Default::default(),
        );
        let wait = |what: &str, want: &dyn Fn(&WorkerStatus) -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while !want(&handle.status.load()) {
                assert!(Instant::now() < end, "{what}: {:?}", handle.status.load());
                thread::sleep(Duration::from_millis(5));
            }
        };
        handle.send(WorkerCommand::Start).unwrap();
        wait("no adapter", &|s| s.running && s.state == "NO_ADAPTER");
        handle
            .send(WorkerCommand::Connect {
                phy: Box::new(MockCanPhy::new(EcuSim::new())),
                label: "mock".into(),
            })
            .unwrap();
        wait("samples", &|s| s.total_samples > 0);
        assert_eq!(handle.status.load().state, "LOGGING");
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
    fn a_long_poll_list_is_split_into_reads_the_ecu_accepts() {
        let (log_tx, log_rx) = bounded::<SampleFrame>(10_000);
        let mut set = builtin_param_set();
        let mut proto = set.params[0].clone();
        proto.enabled = true;
        proto.def.virtual_src = false;
        proto.def.dtype = rt_core::dtype::DType::F32;
        set.params = (0..40u32)
            .map(|i| {
                let mut p = proto.clone();
                p.def.name = format!("V{i}");
                p.def.address = 0xFF_4000 + 4 * i;
                p
            })
            .collect();
        let tr = Translator::new(set);
        assert!(tr.request_addrs().len() > 102);
        let mut handle = spawn_worker(
            Some(Box::new(MockCanPhy::new(EcuSim::new()))),
            tr,
            "mock",
            33,
            Some(log_tx),
            None,
            Default::default(),
        );
        handle.send(WorkerCommand::Start).unwrap();
        let row = log_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a polled row");
        assert!(row.values.iter().all(|v| !v.is_nan()));
        // status is published after the row, so wait for the next one
        log_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a second row");
        let st = handle.status.load_full();
        assert!(st.connected && st.last_poll_error.is_none());
        for (command, running, state) in [
            (WorkerCommand::Stop, false, "STOPPED"),
            (WorkerCommand::Start, true, "LOGGING"),
        ] {
            handle.send(command).unwrap();
            let until = Instant::now() + std::time::Duration::from_secs(5);
            while handle.status.load().running != running {
                assert!(Instant::now() < until, "no {state}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(handle.status.load().state, state);
        }
        handle.send(WorkerCommand::Shutdown).unwrap();
        handle.thread.take().unwrap().join().unwrap();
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
                rom: Some(by_id(b"STOCKROM")),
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
                rom: Some(by_id(b"OTHERROM")),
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
                rom: Some(by_id(b"A2TBAM16")),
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
