//! Shared snapshot / sample types crossing thread boundaries.
//! The SampleFrame column order == ParamSet::params order.

use crate::params::ParamSet;

/// One decoded logging sample. `values[i]` indexes the ParamSet column
/// order; f64::NAN means "no data yet".
#[derive(Debug, Clone)]
pub struct SampleFrame {
    /// microseconds since worker start (monotonic)
    pub t_micros: i64,
    pub values: Box<[f64]>,
}

/// Latest-values snapshot for gauges / AI reads / MCP (ArcSwap'd).
#[derive(Debug, Clone, Default)]
pub struct ParamSnapshot {
    pub t_micros: i64,
    pub values: Vec<f64>,
    pub dtc_active: Vec<String>,
    pub switches: Vec<(String, bool)>,
    /// per-param logging-enabled flags (mirrors the worker's live
    /// ParamSet; the UI checkboxes follow this after the parameter list
    /// is repopulated from ECU logger definitions)
    pub enabled: Vec<bool>,
}

/// Per-table view of the MerpMod RAM live-tune engine, published by the
/// comms worker (ArcSwap'd) so the UI / AI can render the
/// allocate → load → run-from-RAM progression without touching the bus.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RamTableStatus {
    pub name: String,
    /// ECU flash address of the table's cell block (24-bit space)
    pub rom_addr: u32,
    pub num_bytes: usize,
    /// full RAM-header word (incl. 0xFF000000 active bit) once allocated
    pub ram_addr: Option<u32>,
    /// header says allocated on the ECU (verified write)
    pub allocated: bool,
    /// table is currently running from RAM
    pub active: bool,
    /// staged data differs from the RAM copy on the ECU
    pub modified: bool,
    pub pending_alloc: bool,
    pub pending_activate: bool,
    /// table bytes as last read from the ECU's RAM window (ground
    /// truth after a pull; `None` until the table has been seen there).
    /// commit_live_tune_to_rom bakes these into the ROM image. Kept out
    /// of the tune_state JSON — multi-KB arrays would bloat every poll
    /// (tune_state renders tables by hand, and skips this field).
    pub live: Option<Vec<u8>>,
    /// staged cell bytes (what will run on the ECU once pushed;
    /// the RAM-edit grid displays and patches these). Same size rules
    /// as `live`; out of the tune_state JSON for the same reason.
    pub staged: Option<Vec<u8>>,
}

/// Whole-window RAM-tune state (ArcSwap'd alongside WorkerStatus).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RamTuneSnapshot {
    /// livatune::LiveTuneState bits (0=uninit, 1=initialized, 2=pending, 4=finalize)
    pub state_bits: u32,
    /// have we probed the ECU for the MerpMod window yet?
    pub probed: bool,
    /// does the ECU expose the RAM-tune window (MerpMod patch present)?
    pub supported: bool,
    pub window_start: u32,
    pub window_end: u32,
    pub tables: Vec<RamTableStatus>,
    pub last_error: Option<String>,
    /// increments on every successful ECU window pull (lets tools wait
    /// for a fresh pull to land)
    pub pull_seq: u64,
    /// Worker connection for which this model was observed.
    pub connection_epoch: u64,
    /// Free bytes in the verified packed window; unknown if any slot's extent is unverified.
    pub remaining_bytes: Option<usize>,
    /// A write may have changed the directory without completing verification.
    pub requires_refresh: bool,
    /// Directory headers pass structural checks even if table sizes are unknown.
    pub directory_valid: bool,
    /// The internal ID (24-bit address and bytes) this ECU was last found to
    /// hold. The tables are only meaningful for a ROM that has the same.
    pub rom_id: Option<(u32, Vec<u8>)>,
    /// The ROM checksum read from this ECU along with `rom_id`, if it was
    /// asked for. It differs between revisions that share an ID.
    pub rom_checksum: Option<u32>,
}

impl RamTuneSnapshot {
    pub fn for_connection(&self, status: &WorkerStatus) -> bool {
        status.connected && self.connection_epoch == status.connection_epoch
    }

    pub fn directory_verified(&self) -> bool {
        self.supported && self.directory_valid && !self.requires_refresh
    }

    pub fn window_bytes(&self) -> Option<u32> {
        self.supported.then_some(())?;
        self.window_end.checked_sub(self.window_start)
    }
}

impl RamTableStatus {
    pub fn pending(&self) -> bool {
        self.pending_alloc || self.pending_activate || self.modified
    }
}

impl ParamSnapshot {
    pub fn from_frame(frame: &SampleFrame, set: &ParamSet, extra: &ExtraStatus) -> Self {
        Self {
            t_micros: frame.t_micros,
            values: frame.values.to_vec(),
            dtc_active: extra.dtc_active.clone(),
            switches: extra.switches.clone(),
            enabled: set.params.iter().map(|p| p.enabled).collect(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExtraStatus {
    pub dtc_active: Vec<String>,
    pub switches: Vec<(String, bool)>,
}

/// Read-only Mode 09 data for one connection. Never used for flash eligibility.
#[derive(Clone, PartialEq)]
pub struct VehicleInfo {
    pub vin: Result<String, &'static str>,
    pub calibration_ids: Vec<String>,
    pub cvns: Vec<String>,
}

impl std::fmt::Debug for VehicleInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VehicleInfo")
            .field("vin", &self.vin.as_ref().map(|_| "[redacted]"))
            .finish_non_exhaustive()
    }
}

/// Worker lifecycle/health for the status bar + `worker_status` tool.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerStatus {
    pub vehicle_info: Option<VehicleInfo>,
    pub merpmod: crate::patch_catalog::MerpModProbe,
    /// where the live parameter list came from: built-in defaults or
    /// the RomRaider logger definitions resolved for the connected ECU
    pub params_source: String,
    pub state: &'static str,
    pub running: bool,
    pub connected: bool,
    pub security_unlocked: bool,
    pub actual_sample_hz: f64,
    pub target_sample_hz: u32,
    pub total_samples: u64,
    pub dropped_samples: u64,
    /// Legacy key: non-timeout A8 polling failures, not calibration writes.
    pub write_errors: u64,
    pub poll_timeouts: u64,
    /// The most recent A8 polling failure, retained across automatic reconnect.
    pub last_poll_error: Option<String>,
    pub poll_addresses: usize,
    pub ecu_id: String,
    pub interface: String,
    pub protocol: &'static str,
    /// Identifies the current worker connection for connection-scoped UI edits.
    pub connection_epoch: u64,
    /// The attached simulator provides stored-diagnostic fixture data.
    pub simulated_diagnostics: bool,
    /// Eligible for OBD requests, not evidence that any PID is supported.
    pub obd_candidate: bool,
    /// The identified transport is the in-process flash simulator.
    pub mock_flash_backup: bool,
    /// How this ECU is flashed, or why it cannot be, in words.
    pub flash_method: String,
    /// Name of the flash profile matching this ECU and
    /// adapter (capability evidence only; the read itself is an explicit
    /// policy-gated action).
    pub denso_backup: Option<&'static str>,
    /// Evidence that a full physical backup completed successfully on
    /// THIS connection epoch (SPEC §14.3 fresh-backup gate for writes).
    pub denso_last_backup: Option<BackupRecord>,
    /// A flash write failed part way and the ECU has not started since. Only
    /// a retry or a restore may run: see SPEC §14.5.
    pub write_unfinished: bool,
    /// dynamic push v2 sample frames (CAN 0x643) per second, same
    /// sliding-window method; 0 while v2 is not streaming
    pub push_hz: f64,
    pub dynamic_push_v2: DynamicPushV2Status,
}

/// One successful full-ECU physical flash backup, recorded by the
/// worker at completion. Writes require a record whose
/// `connection_epoch` equals the live one.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BackupRecord {
    pub connection_epoch: u64,
    pub sha256: String,
    pub size: u64,
    pub unix_ms: u64,
}

impl WorkerStatus {
    pub fn push_available(&self) -> bool {
        let push = &self.dynamic_push_v2;
        self.connected && push.capable && !push.catalog_mismatch && !push.available.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct DynamicPushV2Status {
    pub capable: bool,
    pub catalog_mismatch: bool,
    /// Most channels this ECU sends at 100 Hz; 0 before its beacon arrives.
    pub max_fast: u32,
    pub available: Vec<(String, u8)>,
    pub selected: Vec<(String, u8)>,
    pub fresh: Vec<String>,
    pub active: bool,
    pub frames: u64,
    pub error: Option<String>,
    pub diagnostics: DynamicPushV2Diagnostics,
}

/// Host observations only; no CAN payloads. Retained across auto re-identify.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct DynamicPushV2Diagnostics {
    /// 0x643 records delivered to the worker, not an independent bus capture.
    pub raw_643: u64,
    pub v1_idle_beacons: u64,
    /// Structurally valid v1 samples, not necessarily accepted by the v1 receiver.
    pub v1_sample_shapes: u64,
    pub v2_candidate_shapes: u64,
    pub unclassified_643: u64,
    pub matching_capabilities: u64,
    pub mismatched_capabilities: u64,
    pub latest_attempt: Option<DynamicPushV2Attempt>,
    pub last_confirmation_timeout: Option<DynamicPushV2Attempt>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct DynamicPushV2Attempt {
    pub generation: u8,
    /// Successful local transport returns for BEGIN, four CHUNKs and COMMIT.
    /// These are not acknowledgements from ECU firmware.
    pub upload_adapter_acks: u8,
    pub upload_elapsed_ms: u64,
    pub commit_adapter_ack_ms: Option<u64>,
    pub idle_beacons_while_confirming: u64,
    pub v1_idle_beacons_while_confirming: u64,
    pub v1_sample_shapes_while_confirming: u64,
    pub v2_candidates_while_confirming: u64,
    pub first_candidate_after_commit_ms: Option<u64>,
    pub first_candidate: Option<DynamicPushV2Candidate>,
    pub first_generation_mismatch: Option<DynamicPushV2Candidate>,
    /// Fixed reason labels only; no frame contents or unbounded event list.
    pub rejects: std::collections::BTreeMap<&'static str, u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct DynamicPushV2Candidate {
    pub expected_generation: u8,
    pub received: crate::dynamic_push_v2::SampleMetadata,
}

impl WorkerStatus {
    pub fn reported_vin(&self) -> Option<&str> {
        self.vehicle_info.as_ref()?.vin.as_deref().ok()
    }

    pub fn matching_vehicles<'a>(
        &self,
        vehicles: &'a [crate::tunestore::Vehicle],
    ) -> Vec<&'a crate::tunestore::Vehicle> {
        let Some(vin) = self.reported_vin() else {
            return Vec::new();
        };
        vehicles
            .iter()
            .filter(|v| vin.eq_ignore_ascii_case(v.vin.trim()))
            .collect()
    }

    pub fn vin_conflict(&self, saved: &str) -> bool {
        !saved.trim().is_empty()
            && self
                .reported_vin()
                .is_some_and(|vin| !vin.eq_ignore_ascii_case(saved.trim()))
    }
}

impl Default for WorkerStatus {
    fn default() -> Self {
        Self {
            vehicle_info: None,
            state: "INITIALIZED",
            running: false,
            connected: false,
            security_unlocked: false,
            actual_sample_hz: 0.0,
            target_sample_hz: 30,
            total_samples: 0,
            dropped_samples: 0,
            write_errors: 0,
            poll_timeouts: 0,
            last_poll_error: None,
            poll_addresses: 0,
            ecu_id: String::new(),
            interface: String::new(),
            protocol: "SSM_CAN",
            params_source: String::new(),
            connection_epoch: 0,
            merpmod: Default::default(),
            simulated_diagnostics: false,
            obd_candidate: false,
            mock_flash_backup: false,
            flash_method: String::new(),
            denso_backup: None,
            denso_last_backup: None,
            write_unfinished: false,
            push_hz: 0.0,
            dynamic_push_v2: DynamicPushV2Status::default(),
        }
    }
}
