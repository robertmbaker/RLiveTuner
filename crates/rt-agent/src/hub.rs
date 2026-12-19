//! Shared session hub (SPEC.md §3): comms worker + sample fan-out +
//! optional CSV recording + policy/confirmation state + the always-on
//! MCP server. Both the UI and external agents act through this one
//! object; the bus thread never knows who consumes its samples.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{Sender, bounded, unbounded};

use rt_comms::ecusim::EcuSim;
use rt_comms::markers::{MarkerTake, TakeInput};
use rt_comms::mockphy::MockCanPhy;
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::worker::{
    ColumnLayout, SchemaSample, WorkerCommand, WorkerHandle, spawn_schema_worker, write_take_csv,
};
use rt_core::defs::builtin_param_set;
use rt_core::maps::{DefStore, RomDoc};
use rt_core::snapshot::SampleFrame;

#[path = "artifact_session.rs"]
mod artifact_session;
#[path = "dtc_session.rs"]
mod dtc_session;
#[path = "gauge_session.rs"]
mod gauge_session;
#[path = "marker_session.rs"]
mod marker_session;
#[path = "wideband.rs"]
mod wideband;
pub use dtc_session::{DtcHistory, DtcTarget};
pub use gauge_session::GaugeDashboardView;
use rt_core::translator::Translator;

use crate::history::History;
use crate::policy::{Confirmation, Policy, audit};

/// An opened ROM image plus the definition set it matched against.
/// One lock so decode (immutable) and edits (&mut) never race.
pub struct RomState {
    pub doc: RomDoc,
    pub store: DefStore,
    pub rom_def_idx: usize,
}

/// A finished recording file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CsvDone {
    pub rows: u64,
    /// Samples left out because the disk could not keep up.
    pub dropped: u64,
}

struct CsvTake {
    id: u64,
    dropped: Arc<AtomicU64>,
    tx: Sender<TakeInput>,
    from_micros: i64,
    layout: ColumnLayout,
    source: Option<Arc<ColumnLayout>>,
    projection: Option<Vec<Option<usize>>>,
}

/// The file of a recording that ended, and how it went.
type FinishedTake = (PathBuf, Result<CsvDone, String>);

impl CsvTake {
    fn write(&mut self, mut frame: SampleFrame, layout: &Arc<ColumnLayout>) {
        if frame.t_micros < self.from_micros {
            return;
        }
        if self.tx.len() >= 8192 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !self
            .source
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, layout))
        {
            // Exact name and unit, with occurrence order for duplicate legacy names.
            self.projection = (self.layout != **layout).then(|| {
                let mut available = std::collections::HashMap::<_, VecDeque<_>>::new();
                for (i, column) in layout.iter().enumerate() {
                    available.entry(column).or_default().push_back(i);
                }
                self.layout
                    .iter()
                    .map(|c| available.get_mut(c).and_then(VecDeque::pop_front))
                    .collect()
            });
            self.source = Some(layout.clone());
        }
        if let Some(projection) = &self.projection {
            frame.values = projection
                .iter()
                .map(|i| {
                    i.and_then(|i| frame.values.get(i).copied())
                        .unwrap_or(f64::NAN)
                })
                .collect();
        }
        let _ = self.tx.send(TakeInput::Sample(frame));
    }
}

#[cfg(test)]
mod csv_schema_tests {
    use super::*;

    #[test]
    fn a_reordered_equal_width_layout_cannot_relabel_a_take() {
        let col = |name: &str, unit: &str| (name.into(), unit.into());
        let layout = vec![col("Push RPM", "rpm"), col("MAP", "kPa"), col("MAP", "kPa")];
        let source = Arc::new(vec![
            col("MAP", "kPa"),
            col("Push RPM", "rpm"),
            col("MAP", "psi"),
        ]);
        let (tx, rx) = bounded(1);
        let mut take = CsvTake {
            id: 1,
            dropped: Arc::default(),
            tx,
            from_micros: 0,
            layout,
            source: None,
            projection: None,
        };
        take.write(
            SampleFrame {
                t_micros: 1234,
                values: Box::new([120.0, 6140.0, 17.4]),
            },
            &source,
        );
        let TakeInput::Sample(sample) = rx.try_recv().unwrap() else {
            panic!("expected sample")
        };
        assert_eq!(sample.t_micros, 1234);
        assert_eq!(&sample.values[..2], &[6140.0, 120.0]);
        assert!(sample.values[2].is_nan());
    }
}

pub struct Session {
    pub worker: WorkerHandle,
    /// (name, unit) per sample column, in worker column order. Shared
    /// with the worker, which republishes it when the parameter list is
    /// rebuilt from the ECU's logger definitions at connect time.
    pub columns: Arc<Mutex<Vec<(String, String)>>>,
    pub history: Arc<Mutex<History>>,

    /// opened ROM + defs (map editor); None until a ROM is opened
    pub rom: Mutex<Option<RomState>>,
    /// The only proposal eligible for a one-shot desktop approval.
    pub(crate) tune_review: Mutex<Option<crate::tune_assist::Pending>>,
    /// Serialize approval with changes to the reviewed calibration. Revert
    /// and the bus watchdog never acquire this lock.
    pub(crate) trial_dispatch: Mutex<()>,
    trial_audit: Option<thread::JoinHandle<()>>,

    /// action-tool policy (Policy::{ReadOnly=0, Confirm=1, Unattended=2})
    pub policy: AtomicU8,
    pub next_confirm_id: AtomicU64,
    pub pending: Mutex<Vec<Confirmation>>,
    pub audit_path: PathBuf,

    /// MCP server (SPEC.md §7.2): always hosted on localhost
    pub mcp_port: AtomicU16,
    mcp_alive: Arc<AtomicBool>,
    mcp_thread: Mutex<Option<thread::JoinHandle<()>>>,

    csv_tx: Arc<Mutex<Option<CsvTake>>>,
    marker_config: Mutex<marker_session::MarkerConfig>,
    dtc_scope: Mutex<dtc_session::VehicleScope>,
    gauge_store: Mutex<gauge_session::GaugeStore>,
    next_take_id: AtomicU64,
    take_schema_gate: Mutex<()>,
    csv_thread: Mutex<Option<thread::JoinHandle<()>>>,
    csv_finished: Arc<Mutex<VecDeque<FinishedTake>>>,
    /// last CSV file produced by set_recording (empty until the
    /// first REC press); a NEW timestamped file is made per press
    csv_path: Mutex<PathBuf>,

    /// Manager store root (tune/vehicle/log/profile storage). The UI
    /// updates this when the user points the manager elsewhere, so
    /// registry tools (AI, MCP) open exactly the same store the user
    /// sees in the Vehicles tab.
    pub store_root: Mutex<PathBuf>,

    /// Loaded RomRaider logger definition (shared read-only with the UI,
    /// e.g. the OpenPort 2.0 SD LogCfg generator tab).
    pub logger_def: Option<Arc<rt_core::loggerdef::LoggerDef>>,

    /// Live progress of the last/running physical DensoCAN flash backup
    /// (the bus thread is occupied for minutes; UI polls this while the
    /// worker command is in flight).
    pub denso_backup_progress: Mutex<Option<Arc<rt_comms::ssm_can::denso_backup::BackupProgress>>>,

    /// Live progress of the last/running physical flash write attempt.
    pub denso_write_progress: Mutex<Option<Arc<rt_comms::ssm_can::denso_write::WriteProgress>>>,

    /// The most recent successfully published full-ECU backup on this
    /// connection session (path + publish-time hash). `restore_ecu_flash`
    /// writes exactly this file back; the restore gate re-hashes it.
    pub last_flash_backup: Mutex<Option<PublishedBackup>>,
}

/// One published `*.ecu-flash.bin` backup, recorded at publish time.
#[derive(Clone, Debug)]
pub struct PublishedBackup {
    pub path: String,
    pub sha256: String,
    pub epoch: u64,
}

impl Session {
    /// Starts with NO adapter attached: not even the mock. The user
    /// picks a driver (mock | openport) and presses Connect before
    /// anything can touch a bus; only one adapter is attached at a
    /// time (connecting a second swaps the first out).
    pub fn start(sample_hz: u32, logger: Option<rt_core::loggerdef::LoggerDef>) -> Arc<Session> {
        let interval = ((1000 / sample_hz.max(1)).max(5)) as u64;

        let mut set = builtin_param_set();
        // nothing is logging by default: the user selects params (or
        // loads a named profile) before anything streams
        for pr in set.params.iter_mut() {
            pr.enabled = false;
        }
        let columns = Arc::new(Mutex::new(
            set.params
                .iter()
                .map(|p| (p.def.name.clone(), p.def.unit.clone()))
                .collect(),
        ));

        let logger_def = logger.as_ref().map(|l| Arc::new(l.clone()));
        let (log_tx, log_rx) = bounded::<SchemaSample>(8192);
        let worker = spawn_schema_worker(
            Translator::new(set),
            interval,
            log_tx,
            logger,
            columns.clone(),
        );
        // no PHY open and logging user-controlled: nothing touches any
        // bus until the user connects an adapter and presses Start

        let history = Arc::new(Mutex::new(History::default()));
        let csv_tx = Arc::new(Mutex::new(None::<CsvTake>));

        // fan-out: the single consumer of the worker's sample stream
        {
            let history = history.clone();
            let c = csv_tx.clone();
            thread::Builder::new()
                .name("rt-fanout".into())
                .spawn(move || {
                    let mut last_layout: Option<Arc<ColumnLayout>> = None;
                    while let Ok(SchemaSample { frame, columns }) = log_rx.recv() {
                        {
                            let mut h = history.lock().unwrap();
                            if last_layout
                                .as_ref()
                                .is_some_and(|old| !Arc::ptr_eq(old, &columns) && **old != *columns)
                            {
                                h.clear();
                            }
                            last_layout = Some(columns.clone());
                            h.push(&frame);
                        }
                        if let Some(take) = c.lock().unwrap().as_mut() {
                            take.write(frame, &columns);
                        }
                    }
                })
                .expect("spawn fan-out");
        }

        let audit_path = app_dir().join("audit.jsonl");
        let path = audit_path.clone();
        let events = worker.trial_events.clone();
        let trial_audit = thread::Builder::new()
            .name("rt-trial-audit".into())
            .spawn(move || {
                while let Ok(event) = events.recv() {
                    audit(
                        &path,
                        "worker",
                        "tune_assist_status",
                        &serde_json::json!(event),
                        &event.message,
                    );
                }
            })
            .expect("spawn trial audit");
        let s = Arc::new(Self {
            worker,
            columns,
            history,
            rom: Mutex::new(None),
            tune_review: Mutex::new(None),
            trial_dispatch: Mutex::new(()),
            trial_audit: Some(trial_audit),
            policy: AtomicU8::new(1), // Confirm (spec default)
            next_confirm_id: AtomicU64::new(1),
            pending: Mutex::new(Vec::new()),
            audit_path,
            mcp_port: AtomicU16::new(0),
            mcp_alive: Arc::new(AtomicBool::new(true)),
            mcp_thread: Mutex::new(None),
            csv_tx,
            marker_config: Mutex::default(),
            dtc_scope: Mutex::default(),
            gauge_store: Mutex::default(),
            next_take_id: AtomicU64::new(1),
            take_schema_gate: Mutex::new(()),
            csv_thread: Mutex::new(None),
            csv_finished: Arc::default(),
            csv_path: Mutex::new(PathBuf::new()),
            store_root: Mutex::new(rt_core::tunestore::Store::default_root()),
            logger_def,
            denso_backup_progress: Mutex::new(None),
            denso_write_progress: Mutex::new(None),
            last_flash_backup: Mutex::new(None),
        });
        let (port, th) = crate::mcp::spawn(s.clone(), s.mcp_alive.clone());
        s.mcp_port.store(port, Ordering::Relaxed);
        *s.mcp_thread.lock().unwrap() = Some(th);
        log::info!("MCP server on 127.0.0.1:{port} (JSON-RPC 2.0, line-delimited)");
        s
    }

    /// current (name, unit) columns (parameter list can be republished
    /// by the worker when defs resolve for the connected ECU)
    pub fn column_list(&self) -> Vec<(String, String)> {
        self.columns.lock().unwrap().clone()
    }

    pub fn policy(&self) -> Policy {
        Policy::from_u8(self.policy.load(Ordering::Relaxed))
    }
    pub fn set_policy(&self, p: Policy) {
        self.worker
            .trial_control
            .set_read_only(p == Policy::ReadOnly);
        self.policy.store(p as u8, Ordering::Relaxed);
    }

    pub fn recording(&self) -> bool {
        self.csv_tx.lock().unwrap().is_some()
    }

    /// The CSV file the LAST (or current) REC press writes to.
    pub fn csv_path(&self) -> PathBuf {
        self.csv_path.lock().unwrap().clone()
    }

    pub fn csv_write_result(&self, path: &std::path::Path) -> Option<Result<CsvDone, String>> {
        self.csv_finished
            .lock()
            .unwrap()
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, r)| r.clone())
    }

    /// Toggle CSV recording; starting spawns the dedicated writer
    /// thread on a FRESH timestamped file (so back-to-back REC
    /// presses never clobber an earlier take), stopping drops its
    /// sender so write_csv flushes + exits. Fails if the file cannot be
    /// created. A write that fails later ends the recording; see
    /// `csv_write_result`.
    pub fn set_recording(&self, on: bool) -> Result<(), String> {
        self.record(on, fresh_csv_path)
    }

    /// `set_recording` with a chosen file, so tests can make it fail.
    #[doc(hidden)]
    pub fn record(
        &self,
        on: bool,
        new_path: impl FnOnce() -> std::io::Result<PathBuf>,
    ) -> Result<(), String> {
        let _schema_guard = self.take_schema_gate.lock().unwrap();
        let mut marker_config = self.marker_config.lock().unwrap();
        let mut cur = self.csv_tx.lock().unwrap();
        if on && cur.is_none() {
            self.cancel_marker_test(&mut marker_config);
            let path = match new_path() {
                Ok(path) => path,
                Err(e) => {
                    self.csv_path.lock().unwrap().clear();
                    log::error!("cannot reserve recording CSV path: {e}");
                    return Err(format!("cannot create the recording file: {e}"));
                }
            };
            let (tx, rx) = unbounded::<TakeInput>();
            let id = self.next_take_id.fetch_add(1, Ordering::Relaxed);
            let take = Arc::new(MarkerTake { id, tx: tx.clone() });
            let dropped = Arc::new(AtomicU64::new(0));
            let from_micros = self.worker.markers.now_micros();
            let layout = self.column_list();
            let names: Vec<String> = layout
                .iter()
                .map(|(name, unit)| rt_comms::log_compare::tagged_header(name, unit))
                .collect();
            *cur = Some(CsvTake {
                id,
                dropped: dropped.clone(),
                tx,
                from_micros,
                layout,
                source: None,
                projection: None,
            });
            *self.csv_path.lock().unwrap() = path.clone();
            drop(cur);
            self.worker.markers.set_take(Some(take));
            let finished = self.csv_finished.clone();
            let current = self.csv_tx.clone();
            let markers = self.worker.markers.clone();
            let th = thread::Builder::new()
                .name("rt-csv".into())
                .spawn(move || {
                    let result = write_take_csv(rx, &names, &path)
                        .map(|rows| CsvDone {
                            rows,
                            dropped: dropped.load(Ordering::Relaxed),
                        })
                        .map_err(|e| e.to_string());
                    match &result {
                        Ok(done) => log::info!(
                            "csv: wrote {} samples to {}, {} dropped",
                            done.rows,
                            path.display(),
                            done.dropped
                        ),
                        Err(e) => {
                            log::error!("csv writer failed: {e}");
                            // nothing is being saved any more: stop recording
                            let mut current = current.lock().unwrap();
                            if current.as_ref().is_some_and(|take| take.id == id) {
                                markers.set_take(None);
                                *current = None;
                            }
                        }
                    }
                    let mut done = finished.lock().unwrap();
                    done.push_back((path, result));
                    while done.len() > 64 {
                        done.pop_front();
                    }
                })
                .expect("spawn csv writer");
            *self.csv_thread.lock().unwrap() = Some(th);
        } else if !on && cur.is_some() {
            self.worker.markers.set_take(None);
            *cur = None; // closes the channel; writer thread finishes
        }
        Ok(())
    }

    /// Stop recording and wait until its file is complete.
    pub fn finish_recording(&self) {
        let _ = self.set_recording(false);
        let writer = self.csv_thread.lock().unwrap().take();
        if let Some(th) = writer {
            let _ = th.join();
        }
    }

    /// Attach a comms adapter to the worker (user picked a driver and
    /// pressed Connect). Only one is ever attached: connecting while
    /// another is live swaps it out (its security + RAM-tune state is
    /// dropped with the old PHY). ecu_init runs on the worker thread,
    /// so "connected" is true without also pressing Start. Errors
    /// surface the driver's own failure (e.g. no Openport cable).
    pub fn connect(&self, driver: &str) -> Result<String, String> {
        let (label, phy): (String, Box<dyn Phy>) = match driver {
            "openport" => (
                "openport".to_string(),
                Box::new(
                    OpenPortIso15765::auto().map_err(|e| format!("openport unavailable: {e}"))?,
                ),
            ),
            "mock" => ("mock".to_string(), Box::new(MockCanPhy::new(EcuSim::new()))),
            other => return Err(format!("unknown driver '{other}'")),
        };
        self.worker
            .send(WorkerCommand::Connect {
                phy,
                label: label.clone(),
            })
            .map_err(|_| "worker gone".to_string())?;
        Ok(label)
    }

    /// Detach whatever adapter is connected: the PHY is dropped on the
    /// worker thread, so no path to a bus remains. Logging pauses (if
    /// Start was on, the worker reports NO_ADAPTER) and resumes when a
    /// new adapter is connected.
    pub fn disconnect(&self) -> Result<(), String> {
        self.worker
            .send(WorkerCommand::Disconnect)
            .map_err(|_| "worker gone".to_string())
    }

    pub fn configure_dynamic_push_v2(&self, channels: Vec<(String, u8)>) -> Result<(), String> {
        let (reply, rx) = std::sync::mpsc::channel();
        let timeout = std::time::Duration::from_secs(3);
        self.worker
            .send(WorkerCommand::ConfigureDynamicPushV2 {
                channels,
                deadline: std::time::Instant::now() + timeout,
                reply,
            })
            .map_err(|e| e.to_string())?;
        rx.recv_timeout(timeout)
            .map_err(|e| format!("dynamic push v2 configuration: {e}"))?
            .map_err(|e| e.to_string())
    }

    pub fn command(&self, cmd: WorkerCommand) {
        let _ = self.worker.send(cmd);
    }

    pub fn audit(&self, caller: &str, tool: &str, args: &serde_json::Value, outcome: &str) {
        audit(&self.audit_path, caller, tool, args, outcome);
    }

    /// UI resolves a queued agent action: approve re-runs the tool with
    /// the gate bypassed (registry dispatches), deny drops it.
    pub fn take_confirmation(&self, id: u64, approve: bool) -> Option<Confirmation> {
        let mut p = self.pending.lock().unwrap();
        let i = p.iter().position(|c| c.id == id)?;
        let c = p.remove(i);
        self.audit(
            &c.caller,
            &c.tool,
            &c.args,
            if approve { "approved" } else { "denied" },
        );
        if approve { Some(c) } else { None }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.worker.send(WorkerCommand::Shutdown).ok();
        self.worker.shutdown();
        if let Some(th) = self.trial_audit.take() {
            let _ = th.join();
        }
        self.finish_recording();
        if let Some(th) = self.mcp_thread.lock().unwrap().take() {
            self.mcp_alive.store(false, Ordering::Relaxed);
            // unblock accept(): connect to self once
            let _ =
                std::net::TcpStream::connect(("127.0.0.1", self.mcp_port.load(Ordering::Relaxed)));
            let _ = th.join();
        }
    }
}

/// One fresh sessions/<timestamp>.csv path per REC press; a '-N'
/// suffix disambiguates presses that land in the same second.
fn fresh_csv_path() -> std::io::Result<PathBuf> {
    let dir = app_dir().join("sessions");
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    for n in 1.. {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = dir.join(format!("rlivetuner-{stamp}{suffix}.csv"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// %APPDATA%/RLiveTuner (SPEC.md §9); ./AppData/RLiveTuner fallback.
pub fn app_dir() -> PathBuf {
    let dir = match std::env::var_os("APPDATA") {
        Some(dir) => PathBuf::from(dir).join("RLiveTuner"),
        None => PathBuf::from("./AppData/RLiveTuner"),
    };
    std::fs::create_dir_all(&dir).ok();
    dir
}

/// %APPDATA%/RLiveTuner/config.json (SPEC.md §9). Never holds API keys;
/// the `ai` block selects base_url/model for local or cloud providers.
pub fn config() -> Option<serde_json::Value> {
    let path = app_dir().join("config.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}
