//! eframe application: VSCode-style dark single window with an
//! activity rail, param sidebar, tabbed central area and a status
//! bar (SPEC.md §8). The UI thread only ever reads ArcSwap snapshots
//! and drains bounded history — it can never slow the bus.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{Color32, FontId, Pos2, Rect, RichText, Sense, Shape, Stroke, Ui};

use crossbeam_channel::{Receiver, Sender, unbounded};
use serde_json::{Value, json};

use rt_agent::policy::Policy;
use rt_agent::provider::Provider;
use rt_agent::registry;
use rt_comms::worker::{LogData, WorkerCommand, read_log_csv};
use rt_core::logcfg::{
    LogCfgOptions, LogCfgParamSelection, LogCfgProtocol, LogCfgTrigger, OP2_MAX_PARAMS,
    generate_logcfg, parse_romraider_profile_xml,
};
use rt_core::loggerdef::LoggerDef;
use rt_core::maps::{RomDoc, eval_formula, load_defs_for_rom};
use rt_core::tunestore::{LogProfile, Store, TuneRev, Vehicle};

/// telemetry windows: view scaling caps at 30 s — live mode always
/// trails the live edge, file mode scrubs; neither ever stretches a
/// graph across a multi-hour log where one pixel = tens of seconds
const MAX_TELEM_WINDOW_S: f64 = 30.0;
const DEFAULT_TELEM_WINDOW_S: f64 = 30.0;
/// fixed resolution of the scrub strip activity overview
const ACTIVITY_BUCKETS: usize = 480;

use crate::session::Session;
use crate::theme;

#[path = "map_surface.rs"]
mod map_surface;
#[path = "active_dtc_ui.rs"]
mod active_dtc_ui;
#[path = "diagnostics_ui.rs"]
mod diagnostics_ui;
#[cfg(test)]
#[path = "diagnostics_ui_e2e.rs"]
mod diagnostics_ui_e2e;
#[path = "flash_backup_ui.rs"]
mod flash_backup_ui;
#[path = "tuning_workflow.rs"]
mod tuning_workflow;
#[cfg(test)]
#[path = "map_edit_e2e.rs"]
mod map_edit_e2e;
#[path = "wideband_ui.rs"]
mod wideband_ui;
#[cfg(test)]
#[path = "wideband_ui_e2e.rs"]
mod wideband_ui_e2e;
#[path = "marker_ui.rs"]
mod marker_ui;
#[cfg(test)]
#[path = "marker_ui_e2e.rs"]
mod marker_ui_e2e;
#[path = "rom_compare_ui.rs"]
mod rom_compare_ui;

/// Paint `key value` as ONE unit: same line if the rest of the line
/// can hold the pair; if not, the WHOLE pair moves down together; key
/// and value only end up on different lines when even a full line of
/// the pane is too narrow for the pair. The NBSP between key and value
/// makes the joined label unbreakable at word level.
fn kv(ui: &mut Ui, color: Color32, key: &str, value: &str) {
    let joined = format!("{key}\u{A0}{value}");
    let font = ui.style().text_styles[&egui::TextStyle::Body].clone();
    let w = ui
        .painter()
        .layout_no_wrap(joined.clone(), font, color)
        .size()
        .x;
    if w <= ui.available_width() {
        ui.colored_label(color, joined);
    } else {
        // pair cannot share the rest of this line — try the full next line
        ui.end_row();
        if w <= ui.available_width() {
            ui.colored_label(color, joined);
        } else {
            // pane too small even alone: only now split key from value
            ui.colored_label(color, format!("{key} {value}"));
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
pub enum Tab {
    Manager,
    Logger,
    Telemetry,
    Editor,
    Diagnostics,
    LogCfg,
}

/// UI state for the OpenPort 2.0 standalone SD-card `logcfg.txt` generator tab.
struct LogCfgState {
    def: Option<Arc<LoggerDef>>,
    def_path: String,
    ecu_ids: Vec<String>,
    ecu_id: String,
    protocol: LogCfgProtocol,
    trigger: LogCfgTrigger,
    zero_sample_count: bool,
    zero_time_count: bool,
    debug_noout: bool,
    filter: String,
    show_switches: bool,
    show_calc: bool,
    /// selected parameter/switch ID -> (chosen_units, sampgroup)
    selected: std::collections::BTreeMap<String, (Option<String>, u8)>,
    note: String,
}

impl LogCfgState {
    fn new(def: Option<Arc<LoggerDef>>, ecu_id: String) -> Self {
        let ecu_ids = def.as_ref().map(|d| d.ecu_ids()).unwrap_or_default();
        let note = match def.as_ref() {
            Some(d) => format!(
                "loaded logger defs{} ({} params, {} switches, {} ECUs)",
                if d.version.is_empty() {
                    String::new()
                } else {
                    format!(" v{}", d.version)
                },
                d.params.len(),
                d.switches.len(),
                ecu_ids.len()
            ),
            None => "no logger defs loaded — browse for a RomRaider logger_*.xml file".into(),
        };
        Self {
            def,
            def_path: String::new(),
            ecu_ids,
            ecu_id,
            protocol: LogCfgProtocol::SsmCan,
            trigger: LogCfgTrigger::Defogger,
            zero_sample_count: true,
            zero_time_count: true,
            debug_noout: false,
            filter: String::new(),
            show_switches: true,
            show_calc: true,
            selected: std::collections::BTreeMap::new(),
            note,
        }
    }

    fn options(&self) -> LogCfgOptions {
        LogCfgOptions {
            ecu_id: self.ecu_id.clone(),
            protocol: self.protocol,
            trigger: self.trigger,
            zero_sample_count: self.zero_sample_count,
            zero_time_count: self.zero_time_count,
            debug_noout: self.debug_noout,
            selected: self
                .selected
                .iter()
                .map(|(id, (units, sampgroup))| LogCfgParamSelection {
                    id: id.clone(),
                    units: units.clone(),
                    sampgroup: *sampgroup,
                })
                .collect(),
        }
    }
}

/// editable draft of a Vehicle's metadata for the manager forms; mods
/// kept as one-per-line text (joined back on save)
#[derive(Default, Clone)]
struct VehicleDraft {
    make: String,
    model: String,
    year: String,
    owner: String,
    rom_id: String,
    ecu_id: String,
    vin: String,
    mileage: String,
    mods: String,
    notes: String,
}

impl VehicleDraft {
    fn from_v(v: &Vehicle) -> Self {
        Self {
            make: v.make.clone(),
            model: v.model.clone(),
            year: v.year.clone(),
            owner: v.owner.clone(),
            rom_id: v.rom_id.clone(),
            ecu_id: v.ecu_id.clone(),
            vin: v.vin.clone(),
            mileage: v.mileage.clone(),
            mods: v.mods.join("\n"),
            notes: v.notes.clone(),
        }
    }
}

struct RecordingOwner {
    root: PathBuf,
    vehicle: String,
    connection_epoch: u64,
}

pub struct RtApp {
    session: Arc<Session>,
    tab: Tab,
    gauges: crate::gauge_ui::GaugeUi,
    // Telemetry tab: stacked relative-scale graphs + log-file viewer
    /// per-param graph visibility, independent of the logging selection
    telem_show: Vec<bool>,
    telem_legend: bool,
    pub telem_source_file: bool,
    /// stacked-graph viewport width, seconds (0 = whole source span)
    pub telem_window_s: f64,
    /// left edge of the scrub window in a file (seconds)
    pub telem_scrub: f64,
    /// graph ticks for a LOADED FILE's columns, keyed by the file's
    /// own column names -- a file can be viewed with nothing logging
    pub telem_show_file: std::collections::HashSet<String>,
    log_data: Option<LogData>,
    log_comparison: crate::log_compare_ui::LogComparison,
    log_loading: bool,
    // per-bucket activity score (0..1) for the scrub strip of the
    // loaded log; knock-event buckets are pinned to 1.0 (red)
    pub log_activity: Vec<ActivityBucket>,
    /// hash of (log file, graphed-column selection) the overview was
    /// last computed for -- recompute the moment selection changes
    pub log_activity_sig: u64,
    log_note: String,
    log_tx: Sender<Result<LogData, String>>,
    log_rx: Receiver<Result<LogData, String>>,
    // named logging profiles (Logger tab)
    profiles: Vec<LogProfile>,
    prof_pick: usize,
    prof_name: String,
    prof_note: String,
    ai_task: String,
    prof_msg: String,
    /// local mirror of param logging toggles (defaults: all enabled)
    enabled: Vec<bool>,
    parameter_filter: String,
    // editor tab
    pub rom_path_text: String,
    pub defs_path_text: String,
    defs_dirty: bool,
    editor_note: String,
    rom_compare: rom_compare_ui::ComparePanel,
    diagnostics: diagnostics_ui::DiagnosticsPanel,
    flash_backup: flash_backup_ui::FlashBackupPanel,
    workflow: tuning_workflow::Workflow,
    active_dtcs: active_dtc_ui::ActiveDtcPanel,
    table_filter: String,
    pub table_sel: Option<usize>,
    /// Scale selection per table window.
    scale_sel: std::collections::HashMap<usize, usize>,
    /// per-table grid data source: false = ROM image, true = live ECU RAM
    grid_ram: std::collections::HashMap<usize, bool>,
    surfaces: std::collections::HashMap<usize, map_surface::View>,
    /// tables currently loading into ECU RAM (keyed by 24-bit ECU table addr):
    /// holds the FIFO barrier receiver queued right after RamTuneAllocate so
    /// the spinner clears as soon as the worker finishes (success or error)
    ram_loading: std::collections::HashMap<
        u32,
        std::sync::mpsc::Receiver<rt_core::snapshot::RamTuneSnapshot>,
    >,
    /// Detect reconnects and adapter swaps even if no disconnected frame is drawn.
    ram_connection_epoch: Option<u64>,
    /// background ECU ROM-match + RAM-tune enumeration triggered on reconnect
    ram_sync_rx: Option<Receiver<EcuRamSync>>,
    /// cell selection per table: (y0, x0, y1, x1) inclusive, normalized
    sel: std::collections::HashMap<usize, (usize, usize, usize, usize)>,
    /// anchor for shift-extend selection
    sel_anchor: std::collections::HashMap<usize, (usize, usize)>,
    /// operand for the toolbar Set / Add / Multiply buttons
    op_value: String,
    /// map tracing: follow the live cell under the current RPM/load cursor
    tracing: bool,
    trace_step: String,
    /// last map-tracing cursor cell (highlighted while tracing)
    trace_cell: Option<(usize, usize)>,
    /// tables popped open in their own OS windows (table indices)
    open_maps: Vec<usize>,

    main_placement: crate::window_placement::Placement,
    map_placement: std::collections::HashMap<usize, crate::window_placement::Placement>,
    /// adapter the user picked for the Connect button ("mock"/"openport")
    adapter_sel: String,
    /// last adapter Connect/switch result shown next to the button
    adapter_note: String,
    /// show tables the defs list for the family but this ROM lacks
    show_undefined: bool,
    /// background open_rom in flight (result drained from rom_rx)
    /// table name from --map: popped into its own window once ROM open lands
    startup_map: String,
    rom_loading: bool,
    rom_rx: Receiver<Result<Value, String>>,
    // ROM/tune manager tab (SPEC.md §8.1)
    mgr_root_text: String,
    mgr_store: Option<Store>,
    mgr_note: String,
    mgr_filter: String,
    mgr_sel: Option<String>,
    mgr_vehicle: Option<String>,
    mgr_vehicle_name: String,
    mgr_saved_vin: String,
    mgr_draft: VehicleDraft,
    mgr_new_open: bool,
    mgr_new: VehicleDraft,
    mgr_tune_label: String,
    mgr_tune_notes: String,
    /// revision whose label/notes are loaded into the inputs for edit
    mgr_tune_edit: Option<String>,
    mgr_log_note: String,
    /// A stopped REC take awaiting the CSV writer's final flush.
    pending_rec_file: Option<(PathBuf, Option<RecordingOwner>)>,
    recording_owner: Option<RecordingOwner>,
    marker: marker_ui::MarkerUi,
    wideband: wideband_ui::Panel,
    /// path shown next to REC / opened by the folder button: the
    /// temp file while recording, the filed vehicle log after filing
    rec_shown: Option<PathBuf>,
    /// short feedback next to REC after filing ("filed…" / "not filed: …")
    rec_note: String,
    /// id awaiting a second click to confirm deletion
    mgr_confirm: Option<String>,
    // AI chat
    chat_input: String,
    chat_msgs: Vec<Value>,
    chat_busy: bool,
    chat_rx: Receiver<Result<String, String>>,
    provider: Option<Provider>,
    // OpenPort 2.0 standalone SD logcfg.txt generator tab
    logcfg: LogCfgState,
}

/// stacked-graph palette: distinct hues on the VSCode dark background
const SERIES_COLORS: [Color32; 8] = [
    theme::GOOD,
    Color32::from_rgb(0x56, 0xB6, 0xE6),
    Color32::from_rgb(0xC5, 0x86, 0xC0),
    theme::WARN,
    theme::BAD,
    Color32::from_rgb(0xDC, 0xD8, 0x67),
    Color32::from_rgb(0x8A, 0xC9, 0x8F),
    Color32::from_rgb(0xD4, 0xA0, 0x6A),
];

/// first index with `t[i] >= x` (t sorted ascending; ms for file logs)
fn lower_idx(t: &[f64], x: f64) -> usize {
    let (mut lo, mut hi) = (0usize, t.len());
    while lo < hi {
        let m = (lo + hi) / 2;
        if t[m] < x {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    lo
}

/// first index with `t[i] > x`
fn upper_idx(t: &[f64], x: f64) -> usize {
    let (mut lo, mut hi) = (0usize, t.len());
    while lo < hi {
        let m = (lo + hi) / 2;
        if t[m] <= x {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    lo
}

/// File a finished recording take under vehicle `vid`'s logs/ through
/// the store (which enforces the connected-ECU == vehicle-ECU gate,
/// the same policy manual log imports follow). Returns the filed
/// path; the caller removes the temp copy.
pub fn file_take(
    store: &Store,
    vid: &str,
    tmp: &Path,
    note: &str,
    ecu: &str,
) -> Result<PathBuf, String> {
    let entry = store
        .add_log(vid, tmp, note, ecu)
        .map_err(|e| format!("{e}"))?;
    Ok(store.log_path(vid, &entry))
}

impl RtApp {
    /// `adapter_pref` preselects the combo but connects nothing: the
    /// session always starts with no adapter attached.
    /// The Vehicles tab is the default even when a vehicle is remembered.
    pub fn new(
        session: Arc<Session>,
        adapter_pref: &str,
        start_tab: &str,
        startup_map: &str,
    ) -> Self {
        let ncols = session.column_list().len();
        let provider = Provider::from_env();
        log::info!(
            "ai provider: {}",
            provider
                .as_ref()
                .map(|p| p.model.clone())
                .unwrap_or_else(|| "offline (set RLIVETUNER_AI_KEY)".into())
        );
        // manager store: config.json manager.root > default_root(); the
        // last opened vehicle remains selected on the Vehicles tab.
        let cfg = rt_agent::hub::config();
        let mgr_root = cfg
            .as_ref()
            .and_then(|c| c["manager"]["root"].as_str().map(String::from))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Store::default_root().display().to_string());
        let mgr_store = Store::open(&mgr_root).ok();
        if let Some(s) = mgr_store.as_ref() {
            // the session follows the manager root: autosaved logs and
            // filed revs all live under the one store (SPEC.md §8.1)
            *session.store_root.lock().unwrap() = s.root().to_path_buf();
        }
        if mgr_store.is_none() {
            log::warn!("tune manager store not reachable at {mgr_root}");
        }
        let mgr_vehicle = cfg
            .as_ref()
            .and_then(|c| c["manager"]["last_vehicle"].as_str().map(String::from))
            .filter(|id| {
                mgr_store
                    .as_ref()
                    .map(|s| s.get_vehicle(id).is_some())
                    .unwrap_or(false)
            });
        session.set_dtc_vehicle(mgr_vehicle.as_deref());
        let saved = mgr_vehicle
            .as_ref()
            .and_then(|id| mgr_store.as_ref()?.get_vehicle(id));
        let mgr_draft = saved.as_ref().map(VehicleDraft::from_v).unwrap_or_default();
        let mgr_vehicle_name = saved
            .map(|v| {
                format!("{} {} {}", v.year, v.make, v.model)
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        let tab = match start_tab {
            "manager" | "vehicles" | "vehicle" => Tab::Manager,
            "editor" => Tab::Editor,
            "logger" => Tab::Logger,
            "telemetry" => Tab::Telemetry,
            "diagnostics" => Tab::Diagnostics,
            "logcfg" | "sd" => Tab::LogCfg,
            _ => Tab::Manager,
        };
        // ONE pair: `unbounded().0` + `unbounded().1` would be two
        // separate channels (orphaned sender + orphaned receiver) and
        // log parses would never arrive — infinite spinner bug
        let (log_tx, log_rx) = unbounded();
        let ram_connection_epoch = {
            let st = session.worker.status.load();
            st.connected.then_some(st.connection_epoch)
        };
        let initial_ecu = {
            let live_ecu = session.worker.status.load().ecu_id.clone();
            if !live_ecu.is_empty() {
                live_ecu
            } else if let (Some(st), Some(vid)) = (mgr_store.as_ref(), mgr_vehicle.as_ref()) {
                st.get_vehicle(vid).map(|v| v.ecu_id).unwrap_or_default()
            } else {
                String::new()
            }
        };
        let logcfg = LogCfgState::new(session.logger_def.clone(), initial_ecu);
        Self {
            session,
            tab,
            gauges: Default::default(),
            telem_show: vec![false; ncols],
            telem_legend: true,
            telem_source_file: false,
            telem_window_s: DEFAULT_TELEM_WINDOW_S,
            telem_scrub: 0.0,
            telem_show_file: std::collections::HashSet::new(),
            log_data: None,
            log_comparison: Default::default(),
            log_loading: false,
            log_activity: Vec::new(),
            log_activity_sig: 0,
            log_note: String::new(),
            log_tx,
            log_rx,
            profiles: Vec::new(),
            prof_pick: 0,
            prof_name: String::new(),
            prof_note: String::new(),
            ai_task: String::new(),
            prof_msg: String::new(),
            enabled: vec![false; ncols],
            parameter_filter: String::new(),
            rom_path_text: String::new(),
            defs_path_text: default_defs_path(cfg.as_ref()).unwrap_or_default(),
            defs_dirty: false,
            editor_note: "open a ROM image (.hex/.bin) and its MeRp/RomRaider defs (a defs repo folder or a single XML)".into(),
            rom_compare: Default::default(),
            diagnostics: Default::default(),
            flash_backup: Default::default(),
            workflow: Default::default(),
            active_dtcs: Default::default(),
            table_filter: String::new(),
            table_sel: None,
            scale_sel: Default::default(),
            grid_ram: Default::default(),
            surfaces: Default::default(),
            ram_loading: Default::default(),
            ram_connection_epoch,
            ram_sync_rx: None,
            sel: Default::default(),
            sel_anchor: Default::default(),
            op_value: String::new(),
            tracing: false,
            trace_step: "1".into(),
            trace_cell: None,
            open_maps: Vec::new(),

            main_placement: Default::default(),
            map_placement: Default::default(),
            adapter_sel: adapter_pref.to_string(),
            adapter_note: String::new(),
            show_undefined: false,
            startup_map: startup_map.to_string(),
            rom_loading: false,
            rom_rx: unbounded().1,
            mgr_root_text: mgr_root,
            mgr_store,
            mgr_note: String::new(),
            mgr_filter: String::new(),
            mgr_sel: mgr_vehicle.clone(),
            mgr_vehicle,
            mgr_vehicle_name,
            mgr_saved_vin: mgr_draft.vin.clone(),
            mgr_draft,
            mgr_new_open: false,
            mgr_new: VehicleDraft::default(),
            mgr_tune_label: String::new(),
            mgr_tune_notes: String::new(),
            mgr_tune_edit: None,
            mgr_log_note: String::new(),
            pending_rec_file: None,
            recording_owner: None,
            marker: Default::default(),
            wideband: Default::default(),
            rec_shown: None,
            rec_note: String::new(),
            mgr_confirm: None,
            chat_input: String::new(),
            chat_msgs: Vec::new(),
            chat_busy: false,
            chat_rx: unbounded().1,
            provider,
            logcfg,
        }
    }

    /// write the edited ROM model to disk (original path unless one is
    /// given); result lands in editor_note
    fn save_rom_now(&mut self, path: Option<String>) {
        let backup = self.session.rom.lock().unwrap().as_ref()
            .and_then(|rs| rs.doc.path.clone())
            .filter(|p| p.to_string_lossy().to_ascii_lowercase().ends_with(".ecu-flash.bin"));
        let path = if path.is_none() && let Some(source) = backup {
            let Some(new_path) = rfd::FileDialog::new()
                .set_directory(source.parent().unwrap_or(Path::new(".")))
                .set_file_name("tuned.bin")
                .set_title("Save a tuned copy and keep the ECU backup")
                .save_file() else { return };
            Some(new_path.display().to_string())
        } else { path };
        let args = match path {
            Some(p) => json!({"path": p}),
            None => json!({}),
        };
        match registry::call(&self.session, "save_rom", &args, "ui") {
            Ok(v) => self.editor_note = format!("saved {}", v["saved"].as_str().unwrap_or("?")),
            Err(e) => self.editor_note = format!("save failed: {e}"),
        }
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for (t, label) in [
                (Tab::Manager, "Vehicles"),
                (Tab::Logger, "Logger"),
                (Tab::Telemetry, "Telemetry"),
                (Tab::Editor, "Editor"),
                (Tab::Diagnostics, "Diagnostics"),
                (Tab::LogCfg, "SD LogCfg"),
            ] {
                let hover = match t {
                    Tab::Manager => "ROM / tune manager: vehicles, revisions, logs".to_string(),
                    Tab::LogCfg => {
                        "Generate OpenPort 2.0 standalone microSD logcfg.txt".to_string()
                    }
                    _ => format!("{label} tab"),
                };
                if ui
                    .selectable_label(self.tab == t, label)
                    .on_hover_text(hover)
                    .clicked()
                {
                    self.tab = t;
                }
            }
        });
    }

    // ---------------- ROM / tune manager (SPEC.md §8.1) ----------------

    fn manager_tab(&mut self, ui: &mut Ui) {
        // store root: configurable location for the whole vehicle store
        ui.horizontal(|ui| {
            ui.label("Store root:");
            let w = (ui.available_width() - 232.0).max(140.0);
            ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.mgr_root_text)
                    .hint_text("Choose a vehicle manager folder"),
            );
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Manager store folder")
                    .pick_folder()
                {
                    self.mgr_root_text = p.display().to_string();
                }
            }
            if ui.button("Apply").clicked() {
                match Store::open(&self.mgr_root_text) {
                    Ok(s) => {
                        self.mgr_note = format!("store: {}", s.root().display());
                        *self.session.store_root.lock().unwrap() = s.root().to_path_buf();
                        self.mgr_store = Some(s);
                        self.save_manager_cfg();
                    }
                    Err(e) => self.mgr_note = format!("cannot open store: {e}"),
                }
            }
            if self.mgr_store.is_some() && ui.button("Open folder").clicked() {
                if let Some(s) = self.mgr_store.as_ref() {
                    std::process::Command::new("explorer")
                        .arg(s.root())
                        .spawn()
                        .ok();
                }
            }
        });
        if !self.mgr_note.is_empty() {
            let c = if self.mgr_note.contains("refused") || self.mgr_note.contains("failed") {
                theme::BAD
            } else {
                theme::MUTED
            };
            ui.colored_label(c, &self.mgr_note);
        }
        let status = self.session.worker.status.load_full();
        if let Some(info) = &status.vehicle_info {
            ui.horizontal_wrapped(|ui| {
                match &info.vin {
                    Ok(vin) => {
                        ui.strong(format!("ECU-reported VIN: {vin}"));
                    }
                    Err(reason) => {
                        ui.label(format!(
                            "ECU-reported VIN unavailable ({reason}). Select a vehicle manually."
                        ));
                    }
                }
                if !info.calibration_ids.is_empty() {
                    ui.label(format!(
                        "Calibration IDs: {}",
                        info.calibration_ids.join(", ")
                    ));
                }
                if !info.cvns.is_empty() {
                    ui.label(format!("CVNs: {}", info.cvns.join(", ")));
                }
            });
        }
        // view selection: no store -> hint; no open vehicle -> picker;
        // open vehicle -> its detail (files tunes + logs)
        let vid = self.mgr_vehicle.clone();
        let has_store = self.mgr_store.is_some();
        let alive = vid
            .as_ref()
            .map(|id| has_store && self.mgr_store.as_ref().unwrap().get_vehicle(id).is_some())
            .unwrap_or(false);
        if !has_store {
            ui.colored_label(theme::WARN, "set a store root above and press Apply");
        } else if vid.is_some() && !alive {
            // vehicle vanished from disk under us — fall back to picker
            self.mgr_vehicle = None;
            self.mgr_vehicle_name.clear();
            self.vehicle_picker(ui);
        } else if vid.is_none() {
            self.vehicle_picker(ui);
        } else {
            self.vehicle_detail(ui, vid.as_ref().unwrap());
        }
    }

    /// first-run workflow: create or select the vehicle, then Enter lands
    /// in the main UI; every tune/log is filed under the open vehicle
    fn vehicle_picker(&mut self, ui: &mut Ui) {
        ui.heading("ROM / tune manager");
        let vehicles = self
            .mgr_store
            .as_ref()
            .map(Store::list_vehicles)
            .unwrap_or_default();
        let status = self.session.worker.status.load_full();
        if let Some(vin) = status.reported_vin() {
            let matches = status.matching_vehicles(&vehicles);
            ui.horizontal_wrapped(|ui| {
                match matches.len() {
                    0 => {
                        ui.label("No saved vehicle matches this VIN.");
                        if ui.button("New vehicle with this VIN").clicked() {
                            self.mgr_new_open = true;
                            self.mgr_new.vin = vin.to_owned();
                        }
                    }
                    1 => {
                        ui.label("VIN match:");
                    }
                    _ => {
                        ui.label("Shared VIN. Choose a profile:");
                    }
                }
                let shared = matches.len() > 1;
                for v in matches {
                    let mut text = format!("Open {} {} {} {}", v.year, v.make, v.model, v.owner);
                    if shared {
                        text.push_str(&format!(" ({})", v.id));
                    }
                    if ui.button(text).clicked() {
                        self.open_vehicle(&v.id);
                    }
                }
            });
        }
        ui.label(
            "Pick the vehicle whose ROM you are working on, or create it first. \
             Every tune revision and log is filed under the open vehicle.",
        );
        ui.horizontal(|ui| {
            ui.add_sized(
                [220.0, 20.0],
                egui::TextEdit::singleline(&mut self.mgr_filter)
                    .hint_text("filter make / model / owner / VIN"),
            );
            if ui.button("+ New vehicle").clicked() {
                self.mgr_new_open = !self.mgr_new_open;
            }
        });
        if self.mgr_new_open {
            ui.group(|ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("New vehicle:");
                    ui.add_sized(
                        [110.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.make)
                            .hint_text("make (Subaru)"),
                    );
                    ui.add_sized(
                        [130.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.model)
                            .hint_text("model (Legacy GT)"),
                    );
                    ui.add_sized(
                        [56.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.year).hint_text("year"),
                    );
                    ui.label("Owner:");
                    ui.add_sized(
                        [110.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.owner).hint_text("optional"),
                    );
                    ui.label("VIN:");
                    ui.add_sized(
                        [170.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.vin).hint_text("optional"),
                    );
                    ui.label("Mileage:");
                    ui.add_sized(
                        [80.0, 20.0],
                        egui::TextEdit::singleline(&mut self.mgr_new.mileage).hint_text("optional"),
                    );
                    if ui.button("Create").clicked() {
                        let created = self.mgr_store.as_ref().map(|s| {
                            let mut v = s.create_vehicle(
                                &self.mgr_new.make,
                                &self.mgr_new.model,
                                &self.mgr_new.year,
                            );
                            v.owner = self.mgr_new.owner.trim().to_string();
                            v.vin = self.mgr_new.vin.trim().to_ascii_uppercase();
                            v.mileage = self.mgr_new.mileage.trim().to_string();
                            if !(v.owner.is_empty() && v.vin.is_empty() && v.mileage.is_empty()) {
                                s.update_vehicle(v.clone()).ok();
                            }
                            v
                        });
                        if let Some(v) = created {
                            self.mgr_sel = Some(v.id.clone());
                            self.mgr_new = VehicleDraft::default();
                            self.mgr_new_open = false;
                            self.mgr_note = format!("created {} {} {}", v.year, v.make, v.model);
                        }
                    }
                });
            });
        }
        let filter = self.mgr_filter.to_lowercase();
        let rows: Vec<(String, String, usize, usize, String)> = self
            .mgr_store
            .as_ref()
            .map(|s| {
                vehicles
                    .into_iter()
                    .map(|v| {
                        (
                            v.id.clone(),
                            format!("{} {} {}", v.year, v.make, v.model)
                                .trim()
                                .to_string(),
                            s.list_tunes(&v.id).len(),
                            s.list_logs(&v.id).len(),
                            format!("{} {} {}", v.owner, v.vin, v.mileage),
                        )
                    })
                    .filter(|(_, label, _, _, tags)| {
                        filter.is_empty()
                            || label.to_lowercase().contains(&filter)
                            || tags.to_lowercase().contains(&filter)
                    })
                    .collect()
            })
            .unwrap_or_default();
        egui::ScrollArea::vertical()
            .id_salt("veh_list")
            .auto_shrink([false, false])
            .max_height(360.0)
            .show(ui, |ui| {
                if rows.is_empty() {
                    ui.colored_label(theme::MUTED, "no vehicles yet — \"+ New vehicle\" to start");
                }
                for (id, label, tunes, logs, tags) in rows {
                    let sel = self.mgr_sel.as_deref() == Some(id.as_str());
                    let row = ui
                        .selectable_label(sel, format!("{label}   ({tunes} tunes · {logs} logs)"))
                        .on_hover_text(tags);
                    if row.clicked() {
                        self.mgr_sel = Some(id);
                    }
                }
            });
        ui.horizontal(|ui| {
            let open = egui::Button::new(egui::RichText::new("Open vehicle →").strong().size(14.0));
            if ui.add_enabled(self.mgr_sel.is_some(), open).clicked() {
                if let Some(id) = self.mgr_sel.clone() {
                    self.open_vehicle(&id);
                }
            }
            let del = egui::Button::new(egui::RichText::new("Delete vehicle").color(theme::BAD));
            if ui.add_enabled(self.mgr_sel.is_some(), del).clicked() {
                let id = self.mgr_sel.clone().unwrap();
                if self.mgr_confirm.as_deref() == Some(id.as_str()) {
                    if let Some(s) = self.mgr_store.as_ref() {
                        if s.delete_vehicle(&id).is_ok() {
                            self.mgr_sel = None;
                            self.mgr_note = "vehicle deleted".into();
                        }
                    }
                    self.mgr_confirm = None;
                } else {
                    self.mgr_confirm = Some(id);
                    self.mgr_note =
                        "press Delete vehicle again to confirm (removes all tunes + logs)".into();
                }
            }
            if self.mgr_confirm.is_some() {
                ui.colored_label(theme::BAD, "click Delete again to confirm");
            }
        });
    }

    fn open_vehicle(&mut self, vid: &str) {
        let got = self.mgr_store.as_ref().and_then(|s| s.get_vehicle(vid));
        let Some(v) = got else { return };
        self.mgr_vehicle = Some(vid.to_string());
        self.mgr_vehicle_name = format!("{} {} {}", v.year, v.make, v.model)
            .trim()
            .to_string();
        self.mgr_saved_vin = v.vin.clone();
        self.mgr_draft = VehicleDraft::from_v(&v);
        self.mgr_sel = Some(vid.to_string());
        self.mgr_confirm = None;
        self.mgr_tune_edit = None;
        self.save_manager_cfg();
        // the workflow: pick a vehicle, then land in the main UI
        self.tab = Tab::Logger;
    }

    fn vehicle_detail(&mut self, ui: &mut Ui, vid: &str) {
        let mut v = match self.mgr_store.as_ref().and_then(|s| s.get_vehicle(vid)) {
            Some(v) => v,
            None => return,
        };
        // ECU id currently identified on the bus ($AA identify)
        let status = self.session.worker.status.load_full();
        let bus = status.ecu_id.clone();
        self.mgr_saved_vin.clone_from(&v.vin);
        let conflict = status.vin_conflict(&v.vin);
        if conflict {
            ui.colored_label(theme::BAD, "VIN mismatch. Check for a donor ECU or use Switch vehicle to review matches. Log filing and DTC capture are paused.");
        } else if v.vin.trim().is_empty() {
            if let Some(vin) = status.reported_vin() {
                if ui
                    .button("Copy ECU-reported VIN into vehicle details")
                    .clicked()
                {
                    self.mgr_draft.vin = vin.to_owned();
                }
            }
        }
        // workflow rule (SPEC.md §8.1): when a vehicle is connected the
        // identified ECU is added to the vehicle definition on first contact
        if status.connected && !conflict && !bus.is_empty() && v.ecu_id.is_empty() {
            if let Some(s) = self.mgr_store.as_ref() {
                let mut x = v.clone();
                x.ecu_id = bus.clone();
                if let Ok(vv) = s.update_vehicle(x) {
                    v = vv;
                    self.mgr_draft.ecu_id = v.ecu_id.clone();
                    self.mgr_note = format!("identified ECU {} — added to vehicle", v.ecu_id);
                }
            }
        }
        ui.horizontal(|ui| {
            ui.heading(&self.mgr_vehicle_name);
            if !v.owner.is_empty() {
                ui.colored_label(theme::MUTED, format!("owner: {}", v.owner));
            }
            if !v.vin.is_empty() {
                ui.colored_label(theme::MUTED, format!("VIN {}", v.vin));
            }
            if !v.mileage.is_empty() {
                ui.colored_label(theme::MUTED, v.mileage.clone());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Switch vehicle").clicked() {
                    self.mgr_vehicle = None;
                    self.mgr_vehicle_name.clear();
                    self.mgr_confirm = None;
                }
            });
        });
        // identity / verification state: gates what may be filed (SPEC §8.1)
        ui.horizontal_wrapped(|ui| {
            if v.rom_id.is_empty() {
                ui.colored_label(
                    theme::WARN,
                    "ROM ID not identified \u{2014} no tunes can be filed yet",
                );
            } else {
                ui.colored_label(theme::GOOD, format!("ROM ID {}", v.rom_id));
            }
            if v.ecu_id.is_empty() {
                ui.colored_label(
                    theme::MUTED,
                    "ECU not identified \u{2014} connect to the vehicle",
                );
            } else if conflict {
                ui.colored_label(theme::WARN, format!("Saved ECU ID {}", v.ecu_id));
            } else if !bus.is_empty() && bus != v.ecu_id {
                ui.colored_label(
                    theme::BAD,
                    format!(
                        "connected ECU {bus} \u{2260} this vehicle ({}) \u{2014} filings blocked",
                        v.ecu_id
                    ),
                );
            } else if !bus.is_empty() {
                ui.colored_label(theme::GOOD, format!("ECU {} verified on the bus", v.ecu_id));
            } else {
                ui.colored_label(theme::MUTED, format!("ECU {} (not connected)", v.ecu_id));
            }
        });
        // ---- metadata + mods + notes ----
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Make:");
                ui.add_sized(
                    [100.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.make),
                );
                ui.label("Model:");
                ui.add_sized(
                    [130.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.model),
                );
                ui.label("Year:");
                ui.add_sized(
                    [56.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.year),
                );
                ui.label("Owner:");
                ui.add_sized(
                    [110.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.owner),
                );
                ui.label("VIN:");
                ui.add_sized(
                    [170.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.vin),
                );
                ui.label("Mileage:");
                ui.add_sized(
                    [90.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.mileage),
                );
                ui.label("ROM ID:");
                ui.add_sized(
                    [90.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.rom_id).hint_text("A2TB000N"),
                );
                ui.label("ECU ID:");
                ui.add_sized(
                    [100.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_draft.ecu_id).hint_text("52125A5007"),
                );
            });
            // one-click bootstrap when the Editor already holds an identified ROM
            let open_rom_id = self
                .session
                .rom
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|rs| rs.store.roms[rs.rom_def_idx].id_string.clone())
                .unwrap_or_default();
            if !open_rom_id.is_empty()
                && open_rom_id != v.rom_id
                && ui
                    .button(format!("use open ROM ID {open_rom_id}"))
                    .clicked()
            {
                if self.adopt_rom_id(vid, &open_rom_id) {
                    self.mgr_note = format!("ROM ID {open_rom_id} set on vehicle");
                } else {
                    self.mgr_draft.rom_id = open_rom_id;
                }
            }
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label("Mods");
                    ui.label("(one per line)");
                });
                let w = (ui.available_width() - 8.0).max(120.0);
                ui.add_sized(
                    [w, 64.0],
                    egui::TextEdit::multiline(&mut self.mgr_draft.mods)
                        .hint_text("FMIC\ndownpipe\nSTI front-mount"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Notes");
                let w = (ui.available_width() - 48.0).max(120.0);
                ui.add_sized(
                    [w, 44.0],
                    egui::TextEdit::multiline(&mut self.mgr_draft.notes),
                );
            });
            ui.horizontal(|ui| {
                if ui.button("Save vehicle details").clicked() {
                    let mut nv = v.clone();
                    nv.make = self.mgr_draft.make.trim().to_string();
                    nv.model = self.mgr_draft.model.trim().to_string();
                    nv.year = self.mgr_draft.year.trim().to_string();
                    nv.owner = self.mgr_draft.owner.trim().to_string();
                    nv.rom_id = self.mgr_draft.rom_id.trim().to_ascii_uppercase();
                    nv.ecu_id = self.mgr_draft.ecu_id.trim().to_ascii_uppercase();
                    nv.vin = self.mgr_draft.vin.trim().to_ascii_uppercase();
                    nv.mileage = self.mgr_draft.mileage.trim().to_string();
                    nv.mods = self
                        .mgr_draft
                        .mods
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect();
                    nv.notes = self.mgr_draft.notes.clone();
                    if let Some(s) = self.mgr_store.as_ref() {
                        match s.update_vehicle(nv) {
                            Ok(vv) => {
                                self.mgr_saved_vin = vv.vin.clone();
                                self.mgr_vehicle_name =
                                    format!("{} {} {}", vv.year, vv.make, vv.model)
                                        .trim()
                                        .to_string();
                                self.mgr_note = "vehicle saved".into();
                            }
                            Err(e) => self.mgr_note = format!("save failed: {e}"),
                        }
                    }
                }
                if ui
                    .button("Delete vehicle")
                    .on_hover_text("removes the vehicle with ALL its tunes and logs")
                    .clicked()
                {
                    if self.mgr_confirm.as_deref() == Some(vid) {
                        if let Some(s) = self.mgr_store.as_ref() {
                            if s.delete_vehicle(vid).is_ok() {
                                self.mgr_vehicle = None;
                                self.mgr_vehicle_name.clear();
                                self.mgr_sel = None;
                                self.mgr_note = "vehicle deleted".into();
                            }
                        }
                        self.mgr_confirm = None;
                    } else {
                        self.mgr_confirm = Some(vid.to_string());
                        self.mgr_note = "press Delete vehicle again to confirm".into();
                    }
                }
                if self.mgr_confirm.as_deref() == Some(vid) {
                    ui.colored_label(theme::BAD, "click Delete again to confirm");
                }
            });
        });
        self.tunes_section(ui, vid);
        self.logs_section(ui, vid);
    }

    fn tunes_section(&mut self, ui: &mut Ui, vid: &str) {
        ui.group(|ui| {
            ui.heading("ROM revisions (tunes)");
            ui.horizontal_wrapped(|ui| {
                ui.add_sized(
                    [150.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_tune_label)
                        .hint_text("revision label"),
                );
                ui.add_sized(
                    [200.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_tune_notes).hint_text("notes"),
                );
                if ui.button("Open ROM folder").clicked() {
                    if let Some(store) = &self.mgr_store {
                        let dir = store.root().join("vehicles").join(vid).join("roms");
                        if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
                            self.mgr_note = format!("Cannot open {}: {e}", dir.display());
                        }
                    }
                }
                if ui.button("Import ROM revision…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("ROM image", &["hex", "bin", "smw", "sgen"])
                        .set_title("File a ROM revision under this vehicle")
                        .pick_file()
                    {
                        self.add_tune_rev(vid, &p);
                    }
                }
                let rom_open = self.session.rom.lock().unwrap().is_some();
                if ui
                    .add_enabled(rom_open, egui::Button::new("Archive open ROM as revision"))
                    .on_hover_text(
                        "writes the Editor's current ROM (edits included) into the store",
                    )
                    .clicked()
                {
                    self.archive_open_rom(vid);
                }
                if self.mgr_tune_edit.is_some() {
                    if ui.button("Update revision").clicked() {
                        let rid = self.mgr_tune_edit.clone().unwrap();
                        if let Some(s) = self.mgr_store.as_ref() {
                            let mut tunes = s.list_tunes(vid);
                            if let Some(t) = tunes.iter_mut().find(|t| t.id == rid) {
                                t.label = self.mgr_tune_label.trim().to_string();
                                t.notes = self.mgr_tune_notes.trim().to_string();
                                s.update_tune(vid, t.clone()).ok();
                                self.mgr_note = "revision updated".into();
                            }
                        }
                        self.mgr_tune_edit = None;
                        self.mgr_tune_label.clear();
                        self.mgr_tune_notes.clear();
                    }
                    if ui.button("Cancel edit").clicked() {
                        self.mgr_tune_edit = None;
                        self.mgr_tune_label.clear();
                        self.mgr_tune_notes.clear();
                    }
                }
            });
            let tunes: Vec<TuneRev> = self
                .mgr_store
                .as_ref()
                .map(|s| {
                    let mut t = s.list_tunes(vid);
                    t.reverse(); // archive appends; keep newest first even within one second
                    t.sort_by_key(|t| std::cmp::Reverse(t.created));
                    t
                })
                .unwrap_or_default();
            egui::ScrollArea::vertical()
                .id_salt(("tunes", vid))
                .auto_shrink([false, false])
                .max_height(200.0)
                .show(ui, |ui| {
                    if tunes.is_empty() {
                        ui.colored_label(
                            theme::MUTED,
                            "no revisions yet — import one, or archive the ROM open in the Editor",
                        );
                    }
                    for (i, t) in tunes.iter().enumerate() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(fmt_time(t.created));
                            ui.label(egui::RichText::new(&t.label).strong());
                            ui.colored_label(
                                theme::MUTED,
                                format!(
                                    "{} · {} · sha {}",
                                    t.origin,
                                    fmt_size(t.size),
                                    &t.sha256[..10]
                                ),
                            )
                            .on_hover_text(format!(
                                "source: {}\nROM id {}\n{}",
                                t.source_path,
                                if t.rom_id.is_empty() { "?" } else { &t.rom_id },
                                t.sha256
                            ));
                            if !t.notes.is_empty() {
                                ui.colored_label(theme::MUTED, &t.notes)
                                    .on_hover_text(&t.notes);
                            }
                            if ui.button("Open in Editor").clicked() {
                                if let Some(s) = self.mgr_store.as_ref() {
                                    let p = s.tune_path(vid, t);
                                    self.rom_path_text = p.display().to_string();
                                    self.open_rom_now();
                                    self.tab = Tab::Editor;
                                }
                            }
                            if let Some(prior) = tunes.get(i + 1) {
                                if ui.button("Compare previous").clicked() {
                                    self.rom_compare.open_archived(vid, prior, t);
                                    self.tab = Tab::Editor;
                                }
                            }
                            if ui.button("Edit").clicked() {
                                self.mgr_tune_label = t.label.clone();
                                self.mgr_tune_notes = t.notes.clone();
                                self.mgr_tune_edit = Some(t.id.clone());
                            }
                            let del =
                                egui::Button::new(egui::RichText::new("Delete").color(theme::BAD));
                            if ui.add(del).clicked() {
                                if self.mgr_confirm.as_deref() == Some(t.id.as_str()) {
                                    if let Some(s) = self.mgr_store.as_ref() {
                                        s.delete_tune(vid, &t.id).ok();
                                        self.mgr_note = "revision deleted".into();
                                    }
                                    self.mgr_confirm = None;
                                } else {
                                    self.mgr_confirm = Some(t.id.clone());
                                }
                            }
                            if self.mgr_confirm.as_deref() == Some(t.id.as_str()) {
                                ui.colored_label(theme::BAD, "click Delete again to confirm");
                            }
                        });
                    }
                });
        });
    }

    /// internal calibration id a ROM image identifies as, via the
    /// configured defs (the §8.1 gate proof), or a human reason why not
    fn identify_rom_file(&self, path: &std::path::Path) -> Result<String, String> {
        let dp = self.defs_path_text.trim().to_string();
        if dp.is_empty() {
            return Err("no defs configured (set the defs repo in the Editor tab)".into());
        }
        let doc = RomDoc::load(path).map_err(|e| format!("{e}"))?;
        let defs =
            load_defs_for_rom(std::path::Path::new(&dp), &doc).map_err(|e| format!("defs: {e}"))?;
        defs.rom_id_of(&doc)
            .ok_or_else(|| "no defs block matches this ROM's internal id".to_string())
    }

    /// first identified filing bootstraps the vehicle's ROM ID (same
    /// precedent as ecu_id auto-adoption on first connect): an empty
    /// rom_id adopts the identified file's id; a set rom_id is then
    /// enforced by add_tune's mismatch gate.
    fn adopt_rom_id(&mut self, vid: &str, rom_id: &str) -> bool {
        let rom_id = rom_id.trim().to_ascii_uppercase();
        let adopted = match self.mgr_store.as_ref().and_then(|s| s.get_vehicle(vid)) {
            Some(mut v) if v.rom_id.trim().is_empty() => {
                v.rom_id = rom_id.clone();
                self.mgr_store.as_ref().unwrap().update_vehicle(v).is_ok()
            }
            _ => false,
        };
        if adopted && self.mgr_vehicle.as_deref() == Some(vid) {
            self.mgr_draft.rom_id = rom_id;
        }
        adopted
    }

    /// copy an external ROM file into the store (identified + dup-hash guarded)
    fn add_tune_rev(&mut self, vid: &str, src: &std::path::Path) {
        let rom_id = match self.identify_rom_file(src) {
            Ok(id) => id,
            Err(e) => {
                self.mgr_note = format!("import refused, cannot identify ROM: {e}");
                return;
            }
        };
        let adopted = self.adopt_rom_id(vid, &rom_id);
        let res = self.mgr_store.as_ref().map(|s| {
            let (sha, _) = Store::hash_file(src);
            if let Some(dup) = s.find_tune_by_sha(vid, &sha) {
                Err(format!(
                    "identical bytes already filed as revision '{}'",
                    dup.label
                ))
            } else {
                let label = if self.mgr_tune_label.trim().is_empty() {
                    src.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "import".into())
                } else {
                    self.mgr_tune_label.trim().to_string()
                };
                s.add_tune(vid, src, &label, &self.mgr_tune_notes, "import", &rom_id)
                    .map_err(|e| e.to_string())
            }
        });
        match res {
            Some(Ok(rev)) => {
                self.mgr_note = format!(
                    "revision '{}' filed (sha {}){}",
                    rev.label,
                    &rev.sha256[..10],
                    if adopted {
                        " \u{2014} ROM ID {rom_id} adopted into vehicle"
                    } else {
                        ""
                    }
                );
                self.mgr_tune_label.clear();
                self.mgr_tune_notes.clear();
            }
            Some(Err(e)) => self.mgr_note = format!("import refused: {e}"),
            None => {}
        }
    }

    /// write the Editor's open ROM model (edits included) to a staging
    /// file, then file it as a new revision of the open vehicle
    fn archive_open_rom(&mut self, vid: &str) {
        // the open ROM's identity is already proven by defs matching (open_rom)
        let rom_id = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .map(|rs| {
                rs.store.roms[rs.rom_def_idx]
                    .id_string
                    .clone()
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if rom_id.is_empty() {
            self.mgr_note =
                "archive refused: the open ROM identifies as no known calibration".into();
            return;
        }
        let adopted = self.adopt_rom_id(vid, &rom_id);
        let staging = self.mgr_store.as_ref().map(|s| {
            let dir = s.root().join("vehicles").join(vid).join("staging");
            std::fs::create_dir_all(&dir).ok();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            dir.join(format!("rt-archive-{nanos:08x}.hex"))
        });
        let Some(path) = staging else { return };
        let saved = registry::call(
            &self.session,
            "save_rom",
            &json!({"path": path.display().to_string()}),
            "ui",
        );
        match saved {
            Ok(_) => {
                let label = if self.mgr_tune_label.trim().is_empty() {
                    "edited".to_string()
                } else {
                    self.mgr_tune_label.trim().to_string()
                };
                let notes = self.mgr_tune_notes.clone();
                let res = self
                    .mgr_store
                    .as_ref()
                    .map(|s| s.add_tune(vid, &path, &label, &notes, "save", &rom_id));
                std::fs::remove_file(&path).ok();
                match res {
                    Some(Ok(rev)) => {
                        self.mgr_note = format!(
                            "revision '{}' archived (sha {}){}",
                            rev.label,
                            &rev.sha256[..10],
                            if adopted {
                                " \u{2014} ROM ID {rom_id} adopted into vehicle"
                            } else {
                                ""
                            }
                        );
                        self.mgr_tune_label.clear();
                        self.mgr_tune_notes.clear();
                    }
                    Some(Err(e)) => self.mgr_note = format!("archive failed: {e}"),
                    None => {}
                }
            }
            Err(e) => self.mgr_note = format!("save failed: {e}"),
        }
    }

    /// Filing path for a finished REC take: with a vehicle open the
    /// take is filed under its logs/ through the store (which enforces
    /// the connected-ECU == vehicle-ECU gate, same policy as manual
    /// log imports); otherwise or on gate rejection the file stays in
    /// sessions/ and the note next to REC says why.
    fn file_recording(&mut self, tmp: &Path, owner: Option<RecordingOwner>) {
        self.rec_note.clear();
        let Some(owner) = owner else { return };
        let vid = owner.vehicle;
        let status = self.session.worker.status.load_full();
        if status.connection_epoch != owner.connection_epoch {
            self.rec_note = "not filed: connection changed during recording".into();
            return;
        }
        let Ok(store) = Store::open_existing(&owner.root) else {
            self.rec_note = "not filed: original vehicle store unavailable".into();
            return;
        };
        let Ok(vehicle) = store.saved_vehicle(&vid) else {
            self.rec_note = "not filed: original vehicle unavailable".into();
            return;
        };
        if status.vin_conflict(&vehicle.vin) {
            self.rec_shown = Some(tmp.to_path_buf());
            self.rec_note = "not filed: VIN mismatch".into();
            return;
        }
        let note = if self.mgr_log_note.trim().is_empty() {
            "session recording".to_string()
        } else {
            std::mem::take(&mut self.mgr_log_note)
        };
        match file_take(&store, &vid, tmp, &note, &status.ecu_id) {
            Ok(dest) => {
                let _ = std::fs::remove_file(tmp);
                self.rec_shown = Some(dest);
                self.rec_note = "filed to vehicle".into();
                self.mgr_note = "log filed".into();
            }
            Err(e) => {
                self.rec_shown = Some(tmp.to_path_buf());
                self.rec_note = format!("not filed: {e}");
            }
        }
    }

    fn logs_section(&mut self, ui: &mut Ui, vid: &str) {
        ui.group(|ui| {
            ui.heading("Logs");
            ui.horizontal_wrapped(|ui| {
                ui.add_sized(
                    [260.0, 20.0],
                    egui::TextEdit::singleline(&mut self.mgr_log_note)
                        .hint_text("what this log is (pull in 3rd, base map…)"),
                );
                if ui.button("Import log file…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("Log files", &["csv", "log", "rlt"])
                        .set_title("File a log under this vehicle")
                        .pick_file()
                    {
                        let status = self.session.worker.status.load_full();
                        if self
                            .mgr_store
                            .as_ref()
                            .and_then(|s| s.get_vehicle(vid))
                            .is_some_and(|v| status.vin_conflict(&v.vin))
                        {
                            self.mgr_note = "log import failed: VIN mismatch".into();
                            return;
                        }
                        let ecu = &status.ecu_id;
                        let res = self
                            .mgr_store
                            .as_ref()
                            .map(|s| s.add_log(vid, &p, &self.mgr_log_note, ecu));
                        match res {
                            Some(Ok(_)) => {
                                self.mgr_log_note.clear();
                                self.mgr_note = "log filed".into();
                            }
                            Some(Err(e)) => self.mgr_note = format!("log import failed: {e}"),
                            None => {}
                        }
                    }
                }
                if ui.button("Open logs folder").clicked() {
                    if let Some(s) = self.mgr_store.as_ref() {
                        std::process::Command::new("explorer")
                            .arg(s.root().join("vehicles").join(vid).join("logs"))
                            .spawn()
                            .ok();
                    }
                }
            });
            let logs = self
                .mgr_store
                .as_ref()
                .map(|s| {
                    let mut l = s.list_logs(vid);
                    l.sort_by_key(|x| std::cmp::Reverse(x.created));
                    l
                })
                .unwrap_or_default();
            egui::ScrollArea::vertical()
                .id_salt(("logs", vid))
                .auto_shrink([false, false])
                .max_height(160.0)
                .show(ui, |ui| {
                    if logs.is_empty() {
                        ui.colored_label(theme::MUTED, "no logs filed yet");
                    }
                    for l in logs {
                        ui.horizontal(|ui| {
                            ui.label(fmt_time(l.created));
                            let name = std::path::Path::new(&l.source_path)
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| l.file.clone());
                            ui.label(egui::RichText::new(name).strong())
                                .on_hover_text(format!(
                                    "source: {}\nfiled under ECU {}",
                                    l.source_path,
                                    if l.ecu_id.is_empty() { "?" } else { &l.ecu_id }
                                ));
                            ui.colored_label(theme::MUTED, fmt_size(l.size));
                            if ui.small_button("Compare").clicked()
                                && let Some(store) = &self.mgr_store
                            {
                                self.start_log_overlay(vec![store.log_path(vid, &l)]);
                            }
                            if !l.note.is_empty() {
                                ui.colored_label(theme::MUTED, &l.note)
                                    .on_hover_text(&l.note);
                            }
                            let del =
                                egui::Button::new(egui::RichText::new("Delete").color(theme::BAD));
                            if ui.add(del).clicked() {
                                if self.mgr_confirm.as_deref() == Some(l.id.as_str()) {
                                    if let Some(s) = self.mgr_store.as_ref() {
                                        s.delete_log(vid, &l.id).ok();
                                        self.mgr_note = "log deleted".into();
                                    }
                                    self.mgr_confirm = None;
                                } else {
                                    self.mgr_confirm = Some(l.id.clone());
                                }
                            }
                            if self.mgr_confirm.as_deref() == Some(l.id.as_str()) {
                                ui.colored_label(theme::BAD, "click Delete again to confirm");
                            }
                        });
                    }
                });
        });
    }

    /// persist manager.root + last_vehicle into config.json (merging
    /// with whatever else the file holds — never drops the ai block)
    fn save_defs_if_changed(&mut self) {
        if std::mem::take(&mut self.defs_dirty) {
            let path = rt_agent::hub::app_dir().join("config.json");
            if let Err(e) = save_defs_path(&path, &self.defs_path_text) {
                self.editor_note = format!("Could not remember definitions: {e}");
                log::warn!("{}", self.editor_note);
            }
        }
    }

    fn save_manager_cfg(&self) {
        let mut cfg = rt_agent::hub::config().unwrap_or_else(|| json!({}));
        if !cfg.is_object() {
            cfg = json!({});
        }
        if !cfg["manager"].is_object() {
            cfg["manager"] = json!({});
        }
        cfg["manager"]["root"] = json!(self.mgr_root_text);
        match &self.mgr_vehicle {
            Some(id) => cfg["manager"]["last_vehicle"] = json!(id),
            None => {
                if let Some(m) = cfg
                    .as_object_mut()
                    .and_then(|c| c.get_mut("manager"))
                    .and_then(|m| m.as_object_mut())
                {
                    m.remove("last_vehicle");
                }
            }
        }
        let path = rt_agent::hub::app_dir().join("config.json");
        match serde_json::to_string_pretty(&cfg) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    log::warn!("manager config not saved: {e}");
                }
            }
            Err(e) => log::warn!("manager config not serialized: {e}"),
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let st = self.session.worker.status.load_full().as_ref().clone();
        let was_unlocked = st.security_unlocked;
        ui.horizontal(|ui| {
            ui.menu_button("License", |ui| {
                ui.set_max_width(380.0);
                ui.label("RLiveTuner · Early alpha · No warranty");
                ui.label("Based on PyRRhic © Shamit Som. Includes adaptations of FastECU protocols. See THIRD_PARTY.md for credits.");
                ui.label("You may modify and redistribute the app under GNU AGPL v3 or later. GPL components retain their terms. See LICENSE and LICENSES for details.");
                ui.label("Matching source accompanies each release. Only test equipment you own or are authorized to use. Check local emissions and road-use laws. ECU changes can damage equipment.");
                ui.hyperlink_to("GNU AGPL v3", "https://www.gnu.org/licenses/agpl-3.0.html");
            });
            let state_color = if st.connected {
                theme::GOOD
            } else if st.running {
                theme::WARN
            } else {
                theme::MUTED
            };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.0, state_color);
            let adapter_shown = if st.interface.is_empty() { "no adapter" } else { &st.interface };
            ui.label(format!("{} · {}", adapter_shown, st.protocol));
            ui.label(format!("[{}]", st.state));
            if !st.ecu_id.is_empty() {
                ui.label(format!("ECU {}", st.ecu_id));
            }
            if let Some(rs) = self.session.rom.lock().unwrap().as_ref() {
                let n = rs.doc.edited.len();
                ui.label(format!(
                    "ROM {}{}",
                    rs.store.roms[rs.rom_def_idx].xmlid,
                    if n > 0 { format!(" ({n} edited)") } else { String::new() }
                ));
            }
            // open vehicle context (manager tab) — every tune/log filed
            // from here belongs to this vehicle (SPEC.md §8.1)
            if self.mgr_vehicle.is_some() && st.vin_conflict(&self.mgr_saved_vin) {
                if ui.button(egui::RichText::new("VIN mismatch - check Vehicles").color(theme::BAD)).clicked() {
                    self.tab = Tab::Manager;
                }
            } else if !self.mgr_vehicle_name.is_empty() {
                ui.colored_label(theme::GOOD, &self.mgr_vehicle_name);
            }
            ui.separator();
            if st.target_sample_hz == 0 {
                // unpaced adapter: the hardware is the limit, show only what it delivers
                ui.label(format!("{:.1} Hz (adapter max)", st.actual_sample_hz))
                    .on_hover_text("unpaced adapter (OpenPort): no artificial poll cap — rate is bounded by the adapter and ECU responses");
            } else {
                ui.label(format!("{:.1}/{} Hz", st.actual_sample_hz, st.target_sample_hz));
            }
            if crate::dynamic_push_v2_ui::available(&st)
                && st.running && st.dynamic_push_v2.active && st.push_hz > 0.0
            {
                ui.colored_label(theme::GOOD, format!("Push v2 {:.0} Hz", st.push_hz))
                    .on_hover_text("Decoded v2 sample frames per second, not per-channel sample rate");
            }
            ui.label(format!("samples {}", st.total_samples));
            if st.dropped_samples > 0 {
                ui.colored_label(theme::WARN, format!("drops {}", st.dropped_samples));
            }
            if let Some(error) = &st.last_poll_error {
                ui.colored_label(theme::BAD, format!("A8 poll: {} errors · {} timeouts", st.write_errors, st.poll_timeouts))
                    .on_hover_text(format!("Last failure: {error}\nCurrent A8 plan: {} addresses", st.poll_addresses));
            }
            let mcp = self.session.mcp_port.load(std::sync::atomic::Ordering::Relaxed);
            ui.colored_label(theme::MUTED, format!("MCP:{mcp}"));
            ui.separator();
            // adapter picker: the user chooses the PHY (mock driver is a
            // selectable adapter); Connect swaps it under the worker.
            // Logging never auto-starts — Start is separate.
            egui::ComboBox::from_id_salt("adapter")
                .selected_text(self.adapter_sel.clone())
                .show_ui(ui, |ui| {
                    for (d, hint) in [
                        ("mock", "built-in ECU simulator (no cable)"),
                        ("openport", "Tactrix Openport 2.0 (J2534/AT)"),
                    ] {
                        ui.selectable_value(
                            &mut self.adapter_sel,
                            d.to_string(),
                            format!("{d} — {hint}"),
                        );
                    }
                });
            // one adapter at a time: the button toggles Connect /
            // Disconnect on whatever is attached (not what the combo
            // points at); nothing is connected until the user presses
            // Connect — not even the mock driver
            let attached = !st.interface.is_empty();
            let btn = egui::Button::new(
                egui::RichText::new(if attached { "Disconnect" } else { "Connect" })
                    .color(if attached { theme::BAD } else { theme::GOOD }),
            );
            if ui
                .add(btn)
                .on_hover_text(if attached {
                    format!(
                        "detach {} (closes the bus link; logging pauses \
                         until the next Connect)",
                        st.interface
                    )
                } else {
                    format!(
                        "attach the selected adapter and open the ECU link \
                         (only one adapter can be connected at a time; \
                         connecting while one is live swaps it out)"
                    )
                })
                .clicked()
            {
                if attached && !self.confirm_end_session() {
                    return;
                }
                let tool = if attached { "disconnect" } else { "connect" };
                let args = if attached {
                    json!({})
                } else {
                    json!({"driver": self.adapter_sel.clone()})
                };
                match registry::call(&self.session, tool, &args, "ui") {
                    Ok(v) => {
                        if attached {
                            self.ram_loading.clear();
                            self.grid_ram.clear();
                            self.surfaces.clear();
                            self.ram_sync_rx = None;
                            self.adapter_note = "disconnected".to_string();
                        } else {
                            self.adapter_note =
                                format!("on {}", v["interface"].as_str().unwrap_or("?"));
                        }
                    }
                    Err(e) => self.adapter_note = format!("{tool} failed: {e}"),
                }
            }
            if !self.adapter_note.is_empty() {
                ui.colored_label(
                    if self.adapter_note.starts_with("connect failed") {
                        theme::BAD
                    } else {
                        theme::GOOD
                    },
                    &self.adapter_note,
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let rec = self.session.recording();
                let csv = self
                    .rec_shown
                    .clone()
                    .unwrap_or_else(|| self.session.csv_path());
                if ui
                    .selectable_label(rec, if rec { "● REC" } else { "REC" })
                    .on_hover_text(if csv.as_os_str().is_empty() {
                        "record the running log to a CSV file".to_string()
                    } else {
                        // the file is easy to lose track of otherwise
                        format!("CSV log:\n{}", csv.display())
                    })
                    .clicked()
                {
                    self.session.set_recording(!rec);
                    if rec {
                        // stopped: file it once the writer has flushed
                        let p = self.session.csv_path();
                        if !p.as_os_str().is_empty() {
                            self.pending_rec_file = Some((p, self.recording_owner.take()));
                        }
                    } else {
                        self.recording_owner = self.mgr_store.as_ref().zip(self.mgr_vehicle.as_ref())
                            .map(|(store, vid)| RecordingOwner {
                                root: store.root().to_owned(),
                                vehicle: vid.clone(),
                                connection_epoch: st.connection_epoch,
                            });
                        self.rec_shown = Some(self.session.csv_path());
                        self.rec_note.clear();
                    }
                }
                self.add_marker_button(ui, rec);
                if !self.rec_note.is_empty() {
                    ui.label(
                        RichText::new(self.rec_note.clone())
                            .small()
                            .color(theme::MUTED),
                    );
                }
                if !csv.as_os_str().is_empty() {
                    if let Some(name) = csv.file_name() {
                        ui.label(
                            RichText::new(name.to_string_lossy().to_string())
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                    if ui
                        .button("📂")
                        .on_hover_text("open the sessions folder")
                        .clicked()
                    {
                        if let Some(dir) = csv.parent() {
                            #[cfg(windows)]
                            std::process::Command::new("explorer")
                                .arg(dir)
                                .spawn()
                                .ok();
                            #[cfg(not(windows))]
                            std::process::Command::new("xdg-open")
                                .arg(dir)
                                .spawn()
                                .ok();
                        }
                    }
                    ui.separator();
                }
                ui.separator();
                if ui
                    .selectable_label(st.running, if st.running { "Stop" } else { "Start" })
                    .clicked()
                {
                    self.session.command(if st.running {
                        WorkerCommand::Stop
                    } else {
                        WorkerCommand::Start
                    });
                }
                if ui
                    .selectable_label(
                        st.security_unlocked,
                        if st.security_unlocked { "🔓 27" } else { "🔒 27" },
                    )
                    .on_hover_text("request security access (service 0x27)")
                    .clicked()
                    && !was_unlocked
                {
                    self.session.command(WorkerCommand::Unlock);
                }
            });
        });
    }

    fn param_sidebar(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        // the worker republishes the column list when the ECU's logger
        // definitions resolve at connect; re-sync the local toggle
        // mirror to the worker's actual enablement when that happens
        // logging ticks mirror the worker — the source of truth survives
        // profile loads and copilot/MCP applies; a fresh set starts dark
        if self.enabled.len() != cols.len() {
            self.enabled = if snap.enabled.len() == cols.len() {
                snap.enabled.clone()
            } else {
                vec![false; cols.len()]
            };
        }
        ui.heading("Parameters");
        let st = self.session.worker.status.load_full();
        let show_push = crate::dynamic_push_v2_ui::available(&st);
        let reset_scroll = ui.horizontal(|ui| {
            let width = (ui.available_width() - 94.0).max(60.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.parameter_filter)
                    .desired_width(width)
                    .hint_text("Filter parameters…"),
            ).on_hover_text("Search Poll and Push by name or unit. All words must match, in any order.");
            let clear = ui.add_enabled(!self.parameter_filter.is_empty(), egui::Button::new("Clear filter")).clicked();
            if clear {
                self.parameter_filter.clear();
            }
            response.changed() || clear
        }).inner;
        let query = self.parameter_filter.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let filtering = !terms.is_empty();
        let visible: Vec<_> = cols.iter().enumerate().filter(|(_, (name, unit))| {
            if rt_comms::wideband_analysis::managed(name) {
                return false;
            }
            if !filtering {
                return true;
            }
            let text = format!("{name} {unit}").to_lowercase();
            terms.iter().all(|term| text.contains(term))
        }).collect();
        let matches: std::collections::HashSet<&str> = visible.iter().map(|(_, col)| col.0.as_str()).collect();
        let poll_height = if show_push {
            (ui.available_height() * 0.42).max(0.0)
        } else {
            crate::dynamic_push_v2_ui::clear_draft(ui.ctx());
            f32::INFINITY // the Poll scroller takes the full remaining panel
        };
        ui.heading("Poll");
        let is_push = |name: &str| st.dynamic_push_v2.selected.iter().any(|(n, _)| n == name);
        ui.label(
            egui::RichText::new("☐ tick = collect + record · graph them on Telemetry")
                .small()
                .color(theme::MUTED),
        );
        ui.horizontal(|ui| {
            for (on, label) in [(true, "All"), (false, "None")] {
                let label = if filtering { format!("{label} shown") } else { label.into() };
                if ui.add_enabled(!visible.is_empty(), egui::Button::new(label))
                    .on_hover_text("Change only visible Poll rows. Applied Push channels keep Poll fallback.")
                    .clicked()
                {
                    for &(i, (name, _)) in &visible {
                        self.enabled[i] = on || is_push(name);
                    }
                    self.session.command(WorkerCommand::SetPollRows {
                        names: matches.iter().map(|n| (*n).to_owned()).collect(),
                        enabled: on,
                    });
                }
            }
            if filtering {
                ui.small(format!("{} shown", visible.len()));
            }
        });
        if !st.params_source.is_empty() {
            ui.label(egui::RichText::new(st.params_source.clone()).weak().small());
        }
        for (i, (name, _)) in cols.iter().enumerate() {
            if is_push(name) || rt_comms::wideband_analysis::managed(name) {
                self.enabled[i] = true;
            }
        }
        let poll = egui::ScrollArea::vertical()
            .id_salt("logger_poll_rows")
            .max_height(poll_height)
            .auto_shrink([false, false]);
        let poll = if reset_scroll { poll.vertical_scroll_offset(0.0) } else { poll };
        poll.show(ui, |ui| {
                if filtering && visible.is_empty() {
                    ui.weak("No Poll matches");
                }
                for (i, (name, unit)) in visible {
                    let v = snap.values.get(i).copied().unwrap_or(f64::NAN);
                    let frame = egui::Frame::new()
                        .fill(theme::SIDE)
                        .inner_margin(egui::Margin::symmetric(4, 2));
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let mut on = self.enabled[i];
                            if ui
                                .push_id(i, |ui| ui.add_enabled(!is_push(name), egui::Checkbox::without_text(&mut on))).inner
                                .on_disabled_hover_text(
                                    "Kept enabled for Push fallback; clear its Push rate first",
                                )
                                .on_hover_text("collect + record this parameter")
                                .changed()
                            {
                                self.enabled[i] = on;
                                self.session.command(WorkerCommand::SetParamEnabled {
                                    name: name.clone(),
                                    enabled: on,
                                });
                            }
                            // truncate name/value/unit: the mock feed can emit
                            // absurdly long names and values which previously
                            // overflowed the row right-to-left into negative x
                            let has_unit = !unit.is_empty();
                            let unit_w = if has_unit {
                                46.0f32.min(ui.available_width())
                            } else {
                                0.0
                            };
                            let value_w = 120.0f32.min(ui.available_width() - unit_w);
                            let name_w = (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                            ui.add_sized(
                                [name_w, 16.0],
                                egui::Label::new(name.as_str()).truncate(),
                            ).on_hover_text(name);
                            if has_unit {
                                ui.add_sized(
                                    [unit_w, 14.0],
                                    egui::Label::new(
                                        egui::RichText::new(unit.clone())
                                            .color(theme::MUTED)
                                            .size(11.0),
                                    )
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                                );
                            }
                            ui.add_sized(
                                [value_w, 14.0],
                                egui::Label::new(egui::RichText::new(fmt(v)).monospace())
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                            );
                        });
                    });
                }
            });
        if show_push {
            ui.separator();
            crate::dynamic_push_v2_ui::controls(ui, &self.session, &st, filtering.then_some(&matches), reset_scroll);
        }
    }

    fn logger_tab(&mut self, ui: &mut Ui) {
        // param list belongs to the logger: nested left panel, only here
        egui::Panel::left("params")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| self.param_sidebar(ui));

        // named logging profiles: load / save / AI-built; the graph
        // itself lives on the Telemetry tab now
        self.profiles_bar(ui);
        self.wideband_controls(ui);
        ui.separator();
        self.marker_controls(ui);
        ui.separator();

        if !self.gauges.show(ui, &self.session) {
            self.dashboard(ui);
        }
        ui.separator();

        // DTC strip
        let snap = self.session.worker.latest.load_full();
        if !snap.dtc_active.is_empty() {
            ui.separator();
            ui.colored_label(
                theme::BAD,
                format!("DTCs active: {}", snap.dtc_active.join(", ")),
            );
        }
    }

    /// kick off the background open_rom call for the current path fields
    pub fn open_rom_now(&mut self) {
        self.open_editor_rom(!self.workflow.awaiting_key_cycle());
    }

    fn open_editor_rom(&mut self, sync: bool) {
        if self.rom_loading {
            return;
        }
        self.workflow.reset_match();
        self.ram_sync_rx = None;
        self.rom_loading = true;
        self.editor_note = "opening ROM + defs…".into();
        let s = Arc::clone(&self.session);
        let rp = self.rom_path_text.trim().to_string();
        let dp = self.defs_path_text.trim().to_string();
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            let mut out = registry::call(
                &s,
                "open_rom",
                &json!({"rom_path": rp, "defs_path": dp}),
                "ui",
            );
            if let Ok(Value::Object(ref mut map)) = out {
                let status = s.worker.status.load_full();
                if sync && status.connected {
                    map.insert("sync_epoch".into(), json!(status.connection_epoch));
                    if let Some(sync) = enumerate_ecu_ramtune(&s) {
                        match sync {
                            EcuRamSync::RomMismatch => {
                                map.insert("ramtune_status".into(), json!("mismatch"));
                            }
                            EcuRamSync::Unsupported => {
                                map.insert("ramtune_status".into(), json!("unsupported"));
                            }
                            EcuRamSync::Failed(error) => {
                                map.insert("ramtune_error".into(), json!(error));
                            }
                            EcuRamSync::Ready { in_ram, running } => {
                                map.insert("ramtune_status".into(), json!("ready"));
                                map.insert("ramtune_in_ram".into(), json!(in_ram));
                                map.insert("ramtune_running".into(), json!(running));
                            }
                        }
                    }
                }
            }
            let _ = tx.send(out);
        });
        self.rom_rx = rx;
    }

    fn poll_ram_loading(&mut self) {
        self.ram_loading
            .retain(|_, rx| matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    }

    #[doc(hidden)]
    pub fn track_ram_loading(
        &mut self,
        ecu_addr: u32,
        rx: std::sync::mpsc::Receiver<rt_core::snapshot::RamTuneSnapshot>,
    ) {
        self.ram_loading.insert(ecu_addr, rx);
    }

    fn start_ram_sync(&mut self) {
        let s = Arc::clone(&self.session);
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            if let Some(sync) = enumerate_ecu_ramtune(&s) {
                let _ = tx.send(sync);
            }
        });
        self.ram_sync_rx = Some(rx);
    }

    fn patch_catalog_and_window(&mut self, ui: &mut Ui) {
        let st = self.session.worker.status.load_full();
        let rt = self.session.worker.ramtune.load_full();
        let observed = rt.for_connection(&st);
        let directory_verified = observed && rt.directory_verified();
        let requires_refresh = observed && rt.requires_refresh;
        let has_rom = self.session.rom.lock().unwrap().is_some();
        ui.horizontal_wrapped(|ui| {
            ui.strong("ECU patch catalog & RAM window");
            let busy = self.rom_loading || self.ram_sync_rx.is_some();
            if ui
                .add_enabled(
                    st.connected && has_rom && !busy,
                    egui::Button::new("Refresh & adopt RAM tables"),
                )
                .on_disabled_hover_text("Connect an ECU and open its matching ROM and definitions")
                .clicked()
            {
                self.start_ram_sync();
            }
            if self.ram_sync_rx.is_some() {
                ui.spinner();
            }
        });
        if requires_refresh {
            let pending = rt.tables.iter().filter(|t| t.pending()).count();
            ui.colored_label(
                theme::WARN,
                format!(
                    "Directory uncertain after a write · {pending} pending · refresh before editing"
                ),
            );
        } else if directory_verified {
            let allocated = rt.tables.iter().filter(|t| t.allocated).count();
            let active = rt.tables.iter().filter(|t| t.active).count();
            let pending = rt.tables.iter().filter(|t| t.pending()).count();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{allocated} allocated · {active} active · {pending} pending"
                ));
                ui.label(match (rt.remaining_bytes, rt.window_bytes()) {
                    (Some(free), Some(total)) => format!("{free} / {total} bytes remaining"),
                    _ => "Remaining capacity unknown (layout not verified)".into(),
                });
            });
        } else {
            ui.colored_label(
                theme::MUTED,
                if st.connected {
                    "RAM window not verified"
                } else {
                    "No ECU connected"
                },
            );
        }
        if observed && let Some(message) = &rt.last_error {
            ui.colored_label(theme::WARN, message);
        }
        egui::CollapsingHeader::new("Patch capability evidence").show(ui, |ui| {
            ui.label("MerpMod signatures identify installed features, not the currently selected mode. Reconnect to refresh.");
            for row in rt_core::patch_catalog::catalog(&st, &rt) {
                ui.label(format!(
                    "{} — {}: {}",
                    row.label,
                    row.status.label(),
                    row.evidence
                ));
            }
        });
        if directory_verified || requires_refresh {
            egui::CollapsingHeader::new("RAM table tree").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("ram_window_slots")
                    .max_height(200.0)
                    .show(ui, |ui| {
                        let groups = ["Active", "Allocated (running from ROM)", "Pending"];
                        for (group, label) in groups.into_iter().enumerate() {
                            egui::CollapsingHeader::new(label)
                                .default_open(true)
                                .show(ui, |ui| {
                                    let mut found = false;
                                    for table in &rt.tables {
                                        let listed = match group {
                                            0 => directory_verified && table.active,
                                            1 => {
                                                directory_verified
                                                    && table.allocated
                                                    && !table.active
                                            }
                                            _ => table.pending(),
                                        };
                                        if !listed {
                                            continue;
                                        }
                                        found = true;
                                        ui.horizontal_wrapped(|ui| {
                                            ui.monospace(format!("{:#08X}", table.rom_addr));
                                            let map = if table.live.is_some() && !self.rom_loading {
                                                let rom = self.session.rom.lock().unwrap();
                                                rom.as_ref().and_then(|rs| {
                                                    rs.store.roms[rs.rom_def_idx]
                                                        .tables
                                                        .iter()
                                                        .position(|t| {
                                                            t.name.trim() == table.name
                                                                && t.complete()
                                                                && t.fits(&rs.doc)
                                                                && t.addr.map(|a| {
                                                                    (rs.doc.origin + a)
                                                                        & 0x00FF_FFFF
                                                                }) == Some(table.rom_addr)
                                                                && t.sizex * t.sizey * t.st.size()
                                                                    == table.num_bytes
                                                        })
                                                })
                                            } else {
                                                None
                                            };
                                            if let Some(index) = map {
                                                if ui
                                                    .link(&table.name)
                                                    .on_hover_text(
                                                        "Open this map in its own window",
                                                    )
                                                    .clicked()
                                                {
                                                    self.open_map(ui.ctx(), index);
                                                }
                                            } else {
                                                if table.name != format!("{:#08X}", table.rom_addr)
                                                {
                                                    ui.label(&table.name);
                                                }
                                                if directory_verified && table.allocated {
                                                    ui.colored_label(
                                                        theme::MUTED,
                                                        "not adopted into open defs",
                                                    );
                                                }
                                            }
                                            if directory_verified && let Some(addr) = table.ram_addr
                                            {
                                                ui.monospace(format!(
                                                    "RAM {:#08X}",
                                                    addr & 0x00FF_FFFF
                                                ));
                                            }
                                            if table.num_bytes != 0 {
                                                ui.label(format!("{} bytes", table.num_bytes));
                                            }
                                            if table.pending_alloc {
                                                ui.label("slot change pending");
                                            }
                                            if table.pending_activate {
                                                ui.label("activation change pending");
                                            }
                                            if table.modified {
                                                ui.label("data change pending");
                                            }
                                        });
                                    }
                                    if !found {
                                        ui.label("None");
                                    }
                                });
                        }
                    });
            });
        }
    }

    fn close_map_windows(&mut self) {
        self.open_maps.clear();
        self.map_placement.clear();
    }

    fn editor_tab(&mut self, ui: &mut Ui) {
        self.draw_rom_compare(ui.ctx());
        // background open_rom may have finished — drain before painting
        if self.rom_loading {
            if let Ok(r) = self.rom_rx.try_recv() {
                self.rom_loading = false;
                match r {
                    Ok(v) => {
                        let mut note = format!(
                            "matched {} — {} tables ({} editable)",
                            v["xmlid"].as_str().unwrap_or("?"),
                            v["total_tables"].as_u64().unwrap_or(0),
                            v["editable"].as_u64().unwrap_or(0),
                        );
                        let st = self.session.worker.status.load_full();
                        if st.connected && !self.workflow.awaiting_key_cycle()
                            && v["sync_epoch"].as_u64() != Some(st.connection_epoch)
                        {
                            self.start_ram_sync();
                        } else {
                            self.workflow.observe_open(&v, &self.session);
                        }
                        match v["ramtune_status"].as_str() {
                            Some("ready") => {
                                let in_ram = v["ramtune_in_ram"].as_u64().unwrap_or(0);
                                let running = v["ramtune_running"].as_u64().unwrap_or(0);
                                if in_ram > 0 {
                                    note.push_str(&format!(
                                        " · ECU RAM: {in_ram} in RAM ({running} running)"
                                    ));
                                } else {
                                    note.push_str(" · ECU RAM tuning ready");
                                }
                            }
                            Some("unsupported") => {
                                note.push_str(" · ECU RAM-tune profile not verified");
                            }
                            Some("mismatch") => {
                                note.push_str(
                                    " · connected ECU ROM does not match (RAM tuning skipped)",
                                );
                            }
                            _ => {}
                        }
                        if let Some(error) = v["ramtune_error"].as_str() {
                            note.push_str(&format!(" · RAM sync: {error}"));
                        }
                        self.editor_note = note;
                        self.table_sel = None;
                        self.close_map_windows();
                        self.scale_sel.clear();
                        self.grid_ram.clear();
                        self.surfaces.clear();
                        self.ram_loading.clear();
                        if !self.startup_map.is_empty() {
                            // --map NAME: pop the table straight into its
                            // own window (layout verification + convenience)
                            let want = std::mem::take(&mut self.startup_map);
                            let g = self.session.rom.lock().unwrap();
                            if let Some(rs) = g.as_ref() {
                                let rd = &rs.store.roms[rs.rom_def_idx];
                                if let Some(i) = rd.tables.iter().position(|t| {
                                    // defs can carry a same-named entry
                                    // with no address (not in this ROM);
                                    // only the addressed one is decodable
                                    t.addr.is_some()
                                        && t.name.trim().eq_ignore_ascii_case(want.trim())
                                }) {
                                    self.table_sel = Some(i);
                                    self.open_maps.push(i);
                                    self.editor_note = format!(
                                        "--map: matched '{}' {}x{} addr {:?}",
                                        rd.tables[i].name.trim(),
                                        rd.tables[i].sizex,
                                        rd.tables[i].sizey,
                                        rd.tables[i].addr
                                    );
                                } else {
                                    let cands: Vec<String> = rd
                                        .tables
                                        .iter()
                                        .filter(|t| {
                                            t.name.to_lowercase().contains(&want.to_lowercase())
                                        })
                                        .map(|t| {
                                            format!(
                                                "'{}' {}x{} addr {:?}",
                                                t.name.trim(),
                                                t.sizex,
                                                t.sizey,
                                                t.addr
                                            )
                                        })
                                        .collect();
                                    self.editor_note = format!(
                                        "--map: no table named {want}; cands: {}",
                                        cands.join(" | ")
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => self.editor_note = format!("open failed: {e}"),
                }
            }
        }
        if self.editor_workflow(ui) {
            return;
        }
        // ---- open bar ----
        ui.horizontal(|ui| {
            ui.label("ROM:");
            let w = (ui.available_width() - 96.0).max(140.0);
            ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.rom_path_text)
                    .hint_text("C:\\path\\rom.hex or rom.bin"),
            );
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("ROM image", &["hex", "bin", "smw", "sgen"])
                    .set_title("Open ROM image")
                    .pick_file()
                {
                    self.rom_path_text = p.display().to_string();
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Defs:");
            let w = (ui.available_width() - 236.0).max(140.0);
            let field = ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.defs_path_text)
                    .hint_text("Subaru definitions XML or folder"),
            );
            self.defs_dirty |= field.changed();
            if !field.has_focus() {
                self.save_defs_if_changed();
            }
            field.on_hover_text("RLiveTuner remembers this file or folder between sessions.");
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("Definitions XML", &["xml"])
                    .set_title("Open definitions XML")
                    .pick_file()
                {
                    self.defs_path_text = p.display().to_string();
                    self.defs_dirty = true;
                    self.save_defs_if_changed();
                }
            }
            if ui.button("Browse folder…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Open defs repo folder (eg MerpMod 'subaru standard')")
                    .pick_folder()
                {
                    self.defs_path_text = p.display().to_string();
                    self.defs_dirty = true;
                    self.save_defs_if_changed();
                }
            }
        });
        // Open + load status on their OWN row: the defs row already
        // carries two browse buttons, and appending the Open button +
        // spinner to it overflowed the window (spinner off-page)
        ui.horizontal(|ui| {
            let busy = self.rom_loading;
            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(if busy { "Loading…" } else { "Open ROM" }),
                )
                .clicked()
            {
                self.open_rom_now();
            }
            if self.rom_loading {
                // spinner+label as one unit: horizontal_wrapped moves
                // the whole pair down a line if this one can't hold it
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    ui.colored_label(theme::MUTED, "loading ROM + definitions…");
                });
            }
            if self.session.rom.lock().unwrap().is_some() {
                if ui.button("Close").clicked() {
                    let _ = registry::call(&self.session, "close_rom", &json!({}), "ui");
                    self.table_sel = None;
                    self.close_map_windows();
                    self.scale_sel.clear();
                    self.grid_ram.clear();
                    self.surfaces.clear();
                    self.ram_loading.clear();
                    self.editor_note = "ROM closed".into();
                }
            }
            if ui.button("Compare ROM…").clicked() {
                self.open_rom_compare();
            }
        });
        ui.label(egui::RichText::new(&self.editor_note).color(theme::MUTED));
        self.patch_catalog_and_window(ui);
        if self.session.rom.lock().unwrap().is_some() {
            // save row
            let edited_n = self
                .session
                .rom
                .lock()
                .unwrap()
                .as_ref()
                .map(|rs| rs.doc.edited.len())
                .unwrap_or(0);
            ui.horizontal(|ui| {
                if ui.button("Save ROM").clicked() {
                    self.save_rom_now(None);
                }
                if ui.button("Save as…").clicked() {
                    let mut dialog = rfd::FileDialog::new();
                    if let Ok(Some(dir)) = self.session.vehicle_rom_dir(&self.session.worker.status.load()) {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(p) = dialog
                        .add_filter("ROM image", &["hex", "bin"])
                        .set_title("Save ROM as")
                        .save_file()
                    {
                        self.save_rom_now(Some(p.display().to_string()));
                    }
                }
                if self.workflow.live_matched(&self.session)
                    && ui.button("Capture RAM to file…").on_hover_text("Save a new revision without writing the ECU").clicked()
                {
                    self.prepare_edited_rom(true, false);
                }
                ui.colored_label(
                    if edited_n > 0 { theme::WARN } else { theme::MUTED },
                    format!("{edited_n} edited location(s){}", if edited_n > 0 { " — unsaved" } else { "" }),
                );
            });
        }
        ui.separator();

        // Map contents belong exclusively to their native windows.
        let mut open_table = None;
        ui.push_id("map_tables", |ui| {
            ui.add_sized(
                [ui.available_width(), 20.0],
                egui::TextEdit::singleline(&mut self.table_filter).hint_text("filter tables…"),
            );
            ui.checkbox(&mut self.show_undefined, "show tables not in this ROM")
                .on_hover_text(
                    "the defs list every table any ROM of this family could have;\n\
                         ones this ROM lacks are hidden unless enabled",
                );
            if self.rom_loading {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    ui.colored_label(theme::MUTED, "loading ROM…");
                });
                return;
            }
            let g = self.session.rom.lock().unwrap();
            if let Some(rs) = g.as_ref() {
                let rd = &rs.store.roms[rs.rom_def_idx];
                let filt = self.table_filter.to_lowercase();
                let show_undef = self.show_undefined;
                // (category, table index, editable, modified), sorted
                // by category then name for easy scanning
                let mut rows: Vec<(&str, usize, bool, bool)> = rd
                    .tables
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| {
                        let editable = t.complete() && t.fits(&rs.doc);
                        if !editable && !show_undef {
                            return None;
                        }
                        if !filt.is_empty()
                            && !t.name.to_lowercase().contains(&filt)
                            && !t.category.to_lowercase().contains(&filt)
                        {
                            return None;
                        }
                        let modified = RomDoc::table_span(t).iter().any(|(a, len)| {
                            rs.doc
                                .edited
                                .iter()
                                .any(|e| *e >= *a && *e < *a + *len as u32)
                        });
                        Some((t.category.as_str(), i, editable, modified))
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    a.0.cmp(b.0)
                        .then_with(|| rd.tables[a.1].name.trim().cmp(rd.tables[b.1].name.trim()))
                });
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut at = 0;
                        while at < rows.len() {
                            let cat = rows[at].0;
                            let end = at + rows[at..].iter().take_while(|r| r.0 == cat).count();
                            let head = format!(
                                "{}  ({})",
                                if cat.trim().is_empty() {
                                    "uncategorized"
                                } else {
                                    cat
                                },
                                end - at
                            );
                            let hdr = egui::CollapsingHeader::new(head)
                                .id_salt(("catgrp", cat))
                                // collapsed by default for scanning; a
                                // filter that surfaces rows here forces
                                // the group open so matches are visible
                                .default_open(false)
                                // None = remember per-category state
                                .open((!filt.is_empty()).then_some(true));
                            hdr.show(ui, |ui| {
                                for &(_, i, editable, modified) in &rows[at..end] {
                                    let t = &rd.tables[i];
                                    let label = format!(
                                        "{}{}{}",
                                        t.name.trim(),
                                        if modified { " ★" } else { "" },
                                        if editable { "" } else { " ·" }
                                    );
                                    let color = if !editable {
                                        theme::MUTED
                                    } else if modified {
                                        theme::WARN
                                    } else {
                                        theme::FG
                                    };
                                    let sel = self.table_sel == Some(i);
                                    let re = ui.selectable_label(
                                        sel,
                                        egui::RichText::new(label).color(color).size(12.0),
                                    );
                                    let re = re.on_hover_text(format!(
                                        "{}{}\naddr {:?} {}x{} {}",
                                        t.category,
                                        if t.desc.is_empty() { "" } else { &t.desc },
                                        t.addr,
                                        t.sizex,
                                        t.sizey,
                                        if editable {
                                            "editable"
                                        } else {
                                            "no address yet"
                                        }
                                    ));
                                    if re.clicked() && editable {
                                        open_table = Some(i);
                                    }
                                }
                            });
                            at = end;
                        }
                        if rows.is_empty() {
                            ui.colored_label(theme::MUTED, "no tables match");
                        }
                    });
            } else {
                ui.colored_label(theme::MUTED, "no ROM open");
            }
        });

        if let Some(i) = open_table {
            self.open_map(ui.ctx(), i);
        }
    }

    fn open_map(&mut self, ctx: &egui::Context, index: usize) {
        self.table_sel = Some(index);
        if self.open_maps.contains(&index) {
            let id = egui::ViewportId::from_hash_of(("mapwin", index));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
        } else {
            self.open_maps.push(index);
        }
    }

    /// owned snapshot of everything a map grid needs; the rom lock is held
    /// only for the snapshot, commits re-take it. Cells come from the ROM
    /// image, or from the ECU's staged RAM copy when this table's grid is
    /// toggled to RAM view (and the table is loaded in the RAM window).
    fn grid_snapshot(&self, ti: usize) -> Option<Grid> {
        let g = self.session.rom.lock().unwrap();
        let rs = g.as_ref()?;
        let rd = &rs.store.roms[rs.rom_def_idx];
        let t = rd.tables.get(ti)?;
        let d = rs.doc.decode(t).ok()?;
        let si = (*self.scale_sel.get(&ti).unwrap_or(&0)).min(t.scalings.len().saturating_sub(1));
        let sc = t.scaling(si);
        let fmtv = |v: f64| -> String {
            if !v.is_finite() {
                "—".into()
            } else if v == v.round() && v.abs() < 1e7 {
                format!("{}", v as i64)
            } else {
                format!("{v:.3}")
            }
        };
        let addr = t.addr.unwrap();
        let ecu_addr = (rs.doc.origin + addr) & 0x00FF_FFFF;
        let n = t.st.size();
        let count = t.sizex * t.sizey;
        // RAM live-tune slot for this table (drives RAM view + buttons)
        let rt = self.session.worker.ramtune.load_full();
        let slot = rt.tables.iter().find(|x| x.rom_addr == ecu_addr);
        let staged = slot.and_then(|s| s.staged.clone().or_else(|| s.live.clone()));
        let ram_avail = staged
            .as_ref()
            .map(|b| b.len() == count * n)
            .unwrap_or(false);
        let from_ram = *self.grid_ram.get(&ti).unwrap_or(&false) && ram_avail;
        let active = slot.map(|s| s.active).unwrap_or(false);
        let (cell_edited, cell_eng): (Vec<bool>, Vec<f64>) = if from_ram {
            let b = staged.unwrap();
            let romb = rs
                .doc
                .get(addr, count * n)
                .map(|v| v.to_vec())
                .unwrap_or_default();
            let edited = (0..count)
                .map(|i| !romb.is_empty() && b[i * n..i * n + n] != romb[i * n..i * n + n])
                .collect();
            let eng = (0..count)
                .map(|i| {
                    let raw = t.st.decode(&b[i * n..i * n + n], t.endian);
                    eval_formula(&sc.expr, raw).unwrap_or(f64::NAN)
                })
                .collect();
            (edited, eng)
        } else {
            let edited = (0..count)
                .map(|i| rs.doc.edited.contains(&(addr + i as u32 * n as u32)))
                .collect();
            let eng = d
                .cells
                .iter()
                .map(|v| eval_formula(&sc.expr, *v).unwrap_or(f64::NAN))
                .collect();
            (edited, eng)
        };
        // axis captions straight from the defs' axis <scaling name= units=>
        let ax_label = |ax: Option<&rt_core::maps::AxisDef>, fallback: &str| -> String {
            match ax {
                Some(a) => {
                    let n = if a.name.trim().is_empty() {
                        fallback
                    } else {
                        a.name.trim()
                    };
                    let u = a.scaling.units.trim();
                    if u.is_empty() {
                        n.to_string()
                    } else {
                        format!("{n} ({u})")
                    }
                }
                None => fallback.to_string(),
            }
        };
        // axis engineering values (map tracing maps live params to cursor)
        let ax_eng = |ax: Option<&rt_core::maps::AxisDef>, vals: &[f64]| -> Vec<f64> {
            vals.iter()
                .map(|v| {
                    ax.and_then(|a| eval_formula(&a.scaling.expr, *v).ok())
                        .unwrap_or(f64::NAN)
                })
                .collect()
        };
        let ax_name = |ax: Option<&rt_core::maps::AxisDef>| -> String {
            ax.map(|a| a.name.trim().to_string()).unwrap_or_default()
        };
        let x_eng = ax_eng(t.x.as_ref(), &d.x);
        let y_eng = ax_eng(t.y.as_ref(), &d.y);
        let mut heat_min = f64::INFINITY;
        let mut heat_max = f64::NEG_INFINITY;
        for v in &cell_eng {
            if v.is_finite() {
                heat_min = heat_min.min(*v);
                heat_max = heat_max.max(*v);
            }
        }
        Some(Grid {
            ti,
            name: t.name.trim().to_string(),
            addr: format!("{addr:#x}"),
            ecu_addr,
            sizex: t.sizex,
            sizey: t.sizey,
            scale_names: t
                .scalings
                .iter()
                .map(|s| format!("{} · {}", s.name, s.units))
                .collect(),
            units: sc.units.clone(),
            x_label: ax_label(t.x.as_ref(), "X axis"),
            y_label: ax_label(t.y.as_ref(), "Y axis"),
            x_name: ax_name(t.x.as_ref()),
            y_name: ax_name(t.y.as_ref()),
            x_eng: x_eng.clone(),
            y_eng: y_eng.clone(),
            x_txt: x_eng.iter().map(|v| fmtv(*v)).collect(),
            y_txt: y_eng.iter().map(|v| fmtv(*v)).collect(),
            cell_txt: cell_eng.iter().map(|v| fmtv(*v)).collect(),
            cell_edited,
            cell_eng,
            heat_min,
            heat_max,
            ram_avail,
            from_ram,
            ram_active: active,
        })
    }

    fn map_controls(&mut self, ui: &mut Ui, gd: &Grid, cur_si: usize, surface: bool) {
        ui.horizontal_wrapped(|ui| {
            if gd.sizex > 1 && gd.sizey > 1 {
                let view = self.surfaces.entry(gd.ti).or_default();
                ui.selectable_value(&mut view.enabled, false, "Grid");
                ui.selectable_value(&mut view.enabled, true, "3D Surface")
                    .on_hover_text("Rotate, zoom and inspect this map in 3D");
                ui.separator();
            } else {
                ui.add_enabled(false, egui::Button::new("3D Surface"))
                    .on_disabled_hover_text("Requires at least two rows and two columns");
            }
            ui.heading(&gd.name);
            ui.colored_label(
                theme::MUTED,
                format!("{} · {}x{}", gd.addr, gd.sizex, gd.sizey),
            );
            if gd.scale_names.len() > 1 {
                egui::ComboBox::from_id_salt(("map_scale", gd.ti))
                    .selected_text(
                        gd.scale_names
                            .get(cur_si)
                            .cloned()
                            .unwrap_or_else(|| "?".into()),
                    )
                    .show_ui(ui, |ui| {
                        let cur = self.scale_sel.entry(gd.ti).or_insert(0);
                        for (i, s) in gd.scale_names.iter().enumerate() {
                            ui.selectable_value(cur, i, s);
                        }
                    });
            } else {
                ui.colored_label(theme::MUTED, &gd.units);
            }
            if gd.ram_avail {
                let to_ram = !gd.from_ram;
                let lbl = if gd.from_ram {
                    "view: RAM"
                } else {
                    "view: ROM"
                };
                if ui
                    .button(lbl)
                    .on_hover_text(
                        "toggle this grid between the ROM image and the ECU's live RAM copy\n\
                         (edits in RAM view stage straight to the running ECU)",
                    )
                    .clicked()
                {
                    self.grid_ram.insert(gd.ti, to_ram);
                    self.sel.remove(&gd.ti);
                    self.editor_note = format!(
                        "{}: grid now shows {}",
                        gd.name,
                        if to_ram {
                            "ECU RAM (staged)"
                        } else {
                            "the ROM image"
                        }
                    );
                }
            }
        });
        if surface {
            self.surfaces.get_mut(&gd.ti).unwrap().controls(ui, gd);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            // MerpMod RAM live-tune: state chip + actions for this table
            {
                let rt = self.session.worker.ramtune.load_full();
                let slot = rt.tables.iter().find(|x| x.rom_addr == gd.ecu_addr);
                let (allocated, active) = slot
                    .map(|s| (s.allocated, s.active))
                    .unwrap_or((false, false));
                let loading = self.ram_loading.contains_key(&gd.ecu_addr);
                if loading {
                    // right-to-left: renders visually as [Loading…] [spinner] loading to RAM…
                    // matching the ROM-open spinner look and feel
                    ui.colored_label(theme::MUTED, "loading to RAM…");
                    ui.spinner();
                    ui.add_enabled(false, egui::Button::new("Loading…"));
                } else {
                    if active {
                        ui.colored_label(theme::GOOD, "▶ running from RAM");
                    } else if allocated {
                        ui.colored_label(theme::WARN, "■ in RAM (from ROM)");
                    }
                    if !allocated {
                        if ui.button("Load to RAM").clicked() {
                            match registry::call(
                                &self.session,
                                "ramtune_load_table",
                                &json!({"name": gd.name}),
                                "ui",
                            ) {
                                Ok(_) => {
                                    let (reply, recv) = std::sync::mpsc::channel();
                                    let _ = self
                                        .session
                                        .worker
                                        .send(WorkerCommand::RamTuneBarrier { reply });
                                    self.ram_loading.insert(gd.ecu_addr, recv);
                                    self.editor_note =
                                        format!("{}: register + allocate queued", gd.name);
                                }
                                Err(e) => self.editor_note = format!("load to RAM: {e}"),
                            }
                        }
                    } else {
                        if ui
                            .button(if active {
                                "Stop RAM run"
                            } else {
                                "Run from RAM"
                            })
                            .clicked()
                        {
                            let tool = if active {
                                "ramtune_disable"
                            } else {
                                "ramtune_enable"
                            };
                            match registry::call(
                                &self.session,
                                tool,
                                &json!({"name": gd.name}),
                                "ui",
                            ) {
                                Ok(_) => {
                                    self.editor_note = format!("{}: RAM-run toggle queued", gd.name)
                                }
                                Err(e) => self.editor_note = format!("{tool}: {e}"),
                            }
                        }
                        if !active && ui.button("Release").clicked() {
                            let _ = registry::call(
                                &self.session,
                                "ramtune_release",
                                &json!({"name": gd.name}),
                                "ui",
                            );
                            self.editor_note = format!("{}: slot release queued", gd.name);
                        }
                    }
                    if let Some(err) = rt.last_error.as_deref() {
                        ui.colored_label(theme::BAD, format!("RAM tune: {err}"));
                    }
                }
            }
            if ui.button("Revert table").clicked() {
                let args = json!({"name": gd.name});
                let _ = registry::call(&self.session, "revert_map_table", &args, "ui");
                self.editor_note = format!("reverted {}", gd.name);
            }
        });
        // axis captions (what the row/column headers mean), from the defs
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(theme::GOOD, format!("X → {}", gd.x_label));
            ui.separator();
            ui.colored_label(theme::GOOD, format!("Y ↓ {}", gd.y_label));
        });
        ui.colored_label(
            theme::MUTED,
            "cells in engineering units — type a value, Enter or Tab/click-away commits; axes editable too; shading = low (blue) → mid (yellow) → high (red)",
        );
        // ---- cell-operation toolbar over the current selection ----
        let selyx = self.sel.get(&gd.ti).copied();
        let has_sel = selyx.is_some();
        ui.horizontal_wrapped(|ui| {
            if let Some((y0, x0, y1, x1)) = selyx {
                ui.colored_label(
                    theme::ACCENT,
                    format!(
                        "sel {}x{} @({x0},{y0})–({x1},{y1})",
                        x1 - x0 + 1,
                        y1 - y0 + 1
                    ),
                );
            } else {
                ui.colored_label(theme::MUTED, "no selection — click a cell, shift+click extends");
            }
            ui.separator();
            if ui
                .add_enabled(has_sel, egui::Button::new("Revert"))
                .on_hover_text("restore selected cells from the original file (ROM) or ROM bytes (RAM view)")
                .clicked()
            {
                self.run_op(gd, "revert");
            }
            for (lbl, op, hint) in [
                ("Inc", "increment", "selected cells +1 engineering unit"),
                ("Dec", "decrement", "selected cells -1 engineering unit"),
                ("Inc raw", "increment_raw", "selected cells +1 in raw stored value (1 LSB)"),
                ("Dec raw", "decrement_raw", "selected cells -1 in raw stored value (1 LSB)"),
            ] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            ui.separator();
            ui.add_sized(
                [72.0, 18.0],
                egui::TextEdit::singleline(&mut self.op_value)
                    .hint_text("value")
                    .font(egui::TextStyle::Monospace),
            );
            for (lbl, op) in [("Set", "set"), ("Add", "add"), ("Mul", "multiply")] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(format!("{op} selected cells using the value field"))
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            ui.separator();
            for (lbl, op, hint) in [
                ("Interp ↔", "interp_horizontal", "linear fill across each selected row from the nearest outside cells"),
                ("Interp ↕", "interp_vertical", "linear fill down each selected column from the nearest outside cells"),
                ("Interp 2D", "interp_2d", "2D fill: single cell = mean of its orthogonal neighbours; area = bilinear from the selection corners"),
            ] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            if gd.ram_avail {
                ui.separator();
                if ui
                    .button("Copy RAM → ROM")
                    .on_hover_text(
                        "single operation: pull this table's current ECU RAM bytes and write\n\
                         them into the ROM model (Save ROM / new-file commit persists them)",
                    )
                    .clicked()
                {
                    match registry::call(
                        &self.session,
                        "copy_ram_table_to_rom",
                        &json!({"name": gd.name}),
                        "ui",
                    ) {
                        Ok(v) => self.editor_note = format!(
                            "{}: {} byte(s) copied ECU RAM → ROM model — Save ROM to persist",
                            gd.name,
                            v["bytes_changed"].as_u64().unwrap_or(0)
                        ),
                        Err(e) => self.editor_note = format!("copy RAM→ROM: {e}"),
                    }
                }
            }
            ui.separator();
            if ui
                .selectable_label(self.tracing, "Trace")
                .on_hover_text(
                    "map tracing: a cursor cell follows the live axis parameters (e.g. RPM/load);\n\
                     ▲/▼ (or arrow keys when no text box has focus) nudge that cell by the step",
                )
                .clicked()
            {
                self.tracing = !self.tracing;
                if !self.tracing {
                    self.trace_cell = None;
                }
            }
            if self.tracing {
                ui.add_sized(
                    [46.0, 18.0],
                    egui::TextEdit::singleline(&mut self.trace_step)
                        .hint_text("step")
                        .font(egui::TextStyle::Monospace),
                );
                if ui.button("▲").clicked() {
                    self.trace_bump(gd, 1.0);
                }
                if ui.button("▼").clicked() {
                    self.trace_bump(gd, -1.0);
                }
            }
        });
        if gd.from_ram {
            ui.colored_label(
                theme::WARN,
                "cells show the ECU's live RAM (staged) copy — edits go straight to the ECU; Copy RAM → ROM brings them into the ROM image",
            );
        }
        // ---- map tracing status: cursor follows the live axis params ----
        if self.tracing {
            match self.trace_cursor(gd) {
                Some((cx, cy)) => {
                    self.trace_cell = Some((cy, cx));
                    let val = gd
                        .cell_eng
                        .get(cy * gd.sizex + cx)
                        .copied()
                        .unwrap_or(f64::NAN);
                    ui.colored_label(
                        theme::GOOD,
                        format!(
                            "trace cursor: cell [{cx},{cy}] = {} ({} / {} live) — arrow keys or ▲▼ nudge by step",
                            fmt(val),
                            gd.x_label,
                            gd.y_label
                        ),
                    );
                    let (up, dn) = ui.input(|i| {
                        (
                            i.key_pressed(egui::Key::ArrowUp),
                            i.key_pressed(egui::Key::ArrowDown),
                        )
                    });
                    let free = ui.ctx().memory(|m| m.focused().is_none());
                    if free && up {
                        self.trace_bump(gd, 1.0);
                    }
                    if free && dn {
                        self.trace_bump(gd, -1.0);
                    }
                }
                None => {
                    ui.colored_label(
                        theme::WARN,
                        format!(
                            "trace: no live logging parameter matches the axes '{}' / '{}' — start the logger (trace needs those params live)",
                            gd.x_name, gd.y_name
                        ),
                    );
                }
            }
        }
    }

    fn map_grid(&mut self, ui: &mut Ui, gd: &Grid) {
        let cur_si =
            (*self.scale_sel.get(&gd.ti).unwrap_or(&0)).min(gd.scale_names.len().saturating_sub(1));
        // Finish the current frame (including pending focus-loss commits)
        // before switching views.
        let surface = gd.sizex > 1 && gd.sizey > 1
            && self.surfaces.get(&gd.ti).is_some_and(|v| v.enabled);
        // Keep a usable grid even when controls wrap in a short window.
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .id_salt(("map_controls", gd.ti))
            .max_height(ui.available_height() * 0.55)
            .auto_shrink([false, true])
            .show(ui, |ui| self.map_controls(ui, gd, cur_si, surface));

        if surface {
            self.surfaces.get_mut(&gd.ti).unwrap().draw(ui, gd);
            return;
        }
        let (cw, ch) = cell_metrics(ui.ctx(), gd);

        let selyx = self.sel.get(&gd.ti).copied();
        // Preserve readable cell widths. Reserve real space for each needed
        // scrollbar instead of overlaying the final row or column.
        egui::ScrollArea::both()
            .id_salt(("map_scroll", gd.ti))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new(("mapgrid", gd.ti))
                    .num_columns(gd.sizex + 1)
                    .spacing([2.0, 2.0])
                    .show(ui, |ui| {
                        let grid = ui.make_persistent_id((
                            "map_edit",
                            ui.ctx().viewport_id(),
                            gd.ti,
                            gd.ecu_addr,
                            gd.from_ram,
                            cur_si,
                        ));
                        ui.weak("");
                        for x in 0..gd.sizex {
                            let value = gd.x_txt.get(x).map_or("", String::as_str);
                            let (_, commit) =
                                map_field(ui, grid.with(("x", x)), value, [cw, ch], |te| te);
                            if let Some(txt) = commit {
                                self.commit_axis(gd.ti, true, x, &txt);
                            }
                        }
                        ui.end_row();
                        for y in 0..gd.sizey {
                            let value = gd.y_txt.get(y).map_or("", String::as_str);
                            let (_, commit) =
                                map_field(ui, grid.with(("y", y)), value, [cw, ch], |te| te);
                            if let Some(txt) = commit {
                                self.commit_axis(gd.ti, false, y, &txt);
                            }
                            for x in 0..gd.sizex {
                                let idx = y * gd.sizex + x;
                                let value = gd.cell_txt.get(idx).map_or("", String::as_str);
                                let edited = gd.cell_edited.get(idx).copied().unwrap_or(false);
                                // tri-color heat: cold blue -> yellow -> hot red,
                                // full-saturation fill so the gradient pops
                                let v = gd.cell_eng.get(idx).copied().unwrap_or(f64::NAN);
                                let hot = gd.heat_max > gd.heat_min && v.is_finite();
                                let fill = if hot {
                                    let t = ((v - gd.heat_min) / (gd.heat_max - gd.heat_min))
                                        .clamp(0.0, 1.0);
                                    heat_tint(t)
                                } else {
                                    theme::SIDE
                                };
                                let selected = selyx.is_some_and(|(sy0, sx0, sy1, sx1)| {
                                    (sy0..=sy1).contains(&y) && (sx0..=sx1).contains(&x)
                                });
                                let traced = self.tracing && self.trace_cell == Some((y, x));
                                let stroke = if selected {
                                    Stroke::new(1.6, theme::ACCENT)
                                } else if traced {
                                    Stroke::new(1.6, theme::GOOD)
                                } else {
                                    Stroke::NONE
                                };
                                let (re, commit) =
                                    map_field(ui, grid.with((y, x)), value, [cw, ch], |te| {
                                        let mut te = te
                                            // fill via the TextEdit's own frame: a wrapping
                                            // egui::Frame gets covered by TextEdit's default
                                            // rounded background (text_edit_bg_color), which
                                            // hid the heat fill down to 4 corner pixels
                                            .frame(
                                                egui::Frame::new()
                                                    .fill(fill)
                                                    .corner_radius(2.0)
                                                    .inner_margin(0.0)
                                                    .stroke(stroke),
                                            );
                                        if edited {
                                            te = te.text_color(theme::WARN);
                                        } else if hot {
                                            te = te.text_color(heat_text(fill));
                                        }
                                        te
                                    });
                                if re.clicked() {
                                    // select (click also focuses the editor, so
                                    // typing over the value still works as before)
                                    if ui.input(|i| i.modifiers.shift) {
                                        if let Some((ay, ax)) = self.sel_anchor.get(&gd.ti).copied()
                                        {
                                            self.sel.insert(
                                                gd.ti,
                                                (ay.min(y), ax.min(x), ay.max(y), ax.max(x)),
                                            );
                                        } else {
                                            self.sel_anchor.insert(gd.ti, (y, x));
                                            self.sel.insert(gd.ti, (y, x, y, x));
                                        }
                                    } else {
                                        self.sel_anchor.insert(gd.ti, (y, x));
                                        self.sel.insert(gd.ti, (y, x, y, x));
                                    }
                                }
                                if let Some(txt) = commit {
                                    self.commit_cell(gd, y, x, &txt);
                                }
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    /// commit one edited grid cell — routes to the grid's current source:
    /// ROM view edits the ROM model, RAM view stages the live ECU copy
    fn commit_cell(&mut self, gd: &Grid, y: usize, x: usize, txt: &str) {
        let Ok(v) = txt.trim().parse::<f64>() else {
            self.editor_note = format!("not a number: {txt:?}");
            return;
        };
        if gd.from_ram {
            let args = json!({
                "name": gd.name, "op": "set", "value": v,
                "target": "ram", "cells": [[x, y]],
            });
            self.editor_note = match registry::call(&self.session, "edit_map_cells", &args, "ui") {
                Ok(_) => format!(
                    "{} [{},{}] = {} {} → staged to ECU RAM{}",
                    gd.name,
                    x,
                    y,
                    fmt(v),
                    gd.units,
                    if gd.ram_active { " (live now)" } else { "" }
                ),
                Err(e) => format!("RAM edit {} [{},{}]: {e}", gd.name, x, y),
            };
            return;
        }
        let mut g = self.session.rom.lock().unwrap();
        if let Some(rs) = g.as_mut() {
            let rd = &rs.store.roms[rs.rom_def_idx];
            if let Some(t) = rd.tables.get(gd.ti) {
                let si = (*self.scale_sel.get(&gd.ti).unwrap_or(&0))
                    .min(t.scalings.len().saturating_sub(1));
                match rs.doc.edit_cell(t, y, x, v, si) {
                    Ok(()) => {
                        let back = rs.doc.decode(t).ok().map(|d| {
                            eval_formula(&t.scaling(si).expr, d.cells[y * t.sizex + x])
                                .unwrap_or(f64::NAN)
                        });
                        self.editor_note = match back {
                            Some(b) if b.is_finite() => format!(
                                "{} [{},{}] = {} {} [ROM]",
                                t.name.trim(),
                                x,
                                y,
                                fmt(b),
                                t.scaling(si).units
                            ),
                            _ => format!("{} [{},{}] edited [ROM]", t.name.trim(), x, y),
                        };
                    }
                    Err(e) => self.editor_note = format!("edit failed: {e}"),
                }
            }
        }
    }

    fn commit_axis(&mut self, ti: usize, is_x: bool, idx: usize, txt: &str) {
        let mut g = self.session.rom.lock().unwrap();
        if let Some(rs) = g.as_mut() {
            let rd = &rs.store.roms[rs.rom_def_idx];
            if let Some(t) = rd.tables.get(ti) {
                match txt.trim().parse::<f64>() {
                    Ok(v) => {
                        self.editor_note = match rs.doc.edit_axis(t, is_x, idx, v) {
                            Ok(()) => format!(
                                "{} {} axis[{idx}] = {v}",
                                t.name.trim(),
                                if is_x { "x" } else { "y" }
                            ),
                            Err(e) => format!("axis edit failed: {e}"),
                        };
                    }
                    Err(_) => self.editor_note = format!("not a number: {txt:?}"),
                }
            }
        }
    }

    /// run a toolbar cell operation over the current selection, against the
    /// grid's current source (ROM model, or staged ECU RAM in RAM view)
    fn run_op(&mut self, gd: &Grid, op: &str) {
        let Some((y0, x0, y1, x1)) = self.sel.get(&gd.ti).copied() else {
            self.editor_note = "select cells first (click a cell, shift+click to extend)".into();
            return;
        };
        let mut args = json!({
            "name": gd.name,
            "op": op,
            "target": if gd.from_ram { "ram" } else { "rom" },
            "scale_idx": (*self.scale_sel.get(&gd.ti).unwrap_or(&0)) as u64,
            "rect": {"x0": x0, "y0": y0, "x1": x1, "y1": y1},
        });
        if matches!(op, "set" | "add" | "multiply") {
            match self.op_value.trim().parse::<f64>() {
                Ok(v) => args["value"] = json!(v),
                Err(_) => {
                    self.editor_note = format!(
                        "'{op}' needs a number in the value field (got {:?})",
                        self.op_value
                    );
                    return;
                }
            }
        }
        match registry::call(&self.session, "edit_map_cells", &args, "ui") {
            Ok(v) => {
                let n = v["applied"].as_u64().unwrap_or(0);
                let samp = v["sample"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s["new"].as_f64())
                            .map(fmt)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let live = v["live_pushed_to_ram"]
                    .as_bool()
                    .filter(|b| *b)
                    .map(|_| " (also pushed to live RAM)")
                    .unwrap_or("");
                self.editor_note = format!(
                    "{}: {op} applied to {n} cell(s) [{}]{}{}{}",
                    gd.name,
                    if gd.from_ram { "ECU RAM" } else { "ROM" },
                    if samp.is_empty() {
                        String::new()
                    } else {
                        format!(" → new: {samp}")
                    },
                    live,
                    if gd.from_ram {
                        ""
                    } else {
                        " — Save ROM to persist"
                    }
                );
            }
            Err(e) => self.editor_note = format!("{} {op}: {e}", gd.name),
        }
    }

    /// map-tracing cursor: nearest cell to the live values of the grid's
    /// axis parameters (e.g. EngineSpeed / Load) from the logger snapshot
    fn trace_cursor(&self, gd: &Grid) -> Option<(usize, usize)> {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        let live = |want: &str| -> Option<f64> {
            if want.trim().is_empty() {
                return None;
            }
            let w = want.trim().to_lowercase();
            cols.iter()
                .enumerate()
                .find(|(_, (n, _))| {
                    let n = n.to_lowercase().replace([' ', '_'], "");
                    let w = w.replace([' ', '_'], "");
                    n == w || n.contains(&w) || w.contains(&n)
                })
                .and_then(|(i, _)| snap.values.get(i).copied())
        };
        let xv = live(&gd.x_name)?;
        let yv = live(&gd.y_name)?;
        let nearest = |xs: &[f64], v: f64| -> Option<usize> {
            xs.iter()
                .enumerate()
                .filter(|(_, a)| a.is_finite())
                .min_by(|a, b| (a.1 - v).abs().partial_cmp(&(b.1 - v).abs()).unwrap())
                .map(|(i, _)| i)
        };
        Some((nearest(&gd.x_eng, xv)?, nearest(&gd.y_eng, yv)?))
    }

    /// nudge the map-tracing cursor cell by +/- step (engineering units)
    fn trace_bump(&mut self, gd: &Grid, dir: f64) {
        let Some((cy, cx)) = self.trace_cell else {
            self.editor_note = "trace: no cursor cell yet (axes not live yet)".into();
            return;
        };
        let step = self.trace_step.trim().parse::<f64>().unwrap_or(1.0);
        let args = json!({
            "name": gd.name, "op": "add", "value": step * dir,
            "target": if gd.from_ram { "ram" } else { "rom" },
            "scale_idx": (*self.scale_sel.get(&gd.ti).unwrap_or(&0)) as u64,
            "cells": [[cx, cy]],
        });
        match registry::call(&self.session, "edit_map_cells", &args, "ui") {
            Ok(v) => {
                self.editor_note = format!(
                    "trace {} [{},{}] {} {} → {}",
                    gd.name,
                    cx,
                    cy,
                    if dir > 0.0 { "+" } else { "-" },
                    fmt(step.abs()),
                    v["sample"]
                        .get(0)
                        .and_then(|s| s["new"].as_f64())
                        .map(fmt)
                        .unwrap_or_else(|| "?".into())
                )
            }
            Err(e) => self.editor_note = format!("trace: {e}"),
        }
    }

    fn ai_tab(&mut self, ui: &mut Ui) {
        // drain async chat replies
        while let Ok(r) = self.chat_rx.try_recv() {
            self.chat_busy = false;
            let text = match r {
                Ok(t) => t,
                Err(e) => format!("[provider error] {e}"),
            };
            self.chat_msgs
                .push(json!({"role": "assistant", "content": text}));
        }

        // action-tool policy picker + MCP status (wrapped: the pane is
        // narrow and a plain horizontal row overflowed into overlap)
        ui.horizontal_wrapped(|ui| {
            ui.label("agent policy:");
            let cur = self.session.policy();
            for (pol, label) in [
                (Policy::ReadOnly, "read-only"),
                (Policy::Confirm, "confirm"),
                (Policy::Unattended, "unattended"),
            ] {
                if ui.selectable_label(cur == pol, label).clicked() {
                    self.session.set_policy(pol);
                }
            }
            // each status is ONE label — key and value can never land
            // on different lines unless the pane is too narrow for the
            // whole pair (a right_to_left sub-layout here used to
            // overlap the MCP label instead of wrapping)
            let port = self
                .session
                .mcp_port
                .load(std::sync::atomic::Ordering::Relaxed);
            kv(ui, theme::MUTED, "MCP:", &format!("127.0.0.1:{port}"));
            match self.provider.as_ref() {
                Some(p) => kv(ui, theme::GOOD, "model:", &p.model),
                None => kv(ui, theme::WARN, "offline:", "RLIVETUNER_AI_KEY unset"),
            }
        });
        ui.separator();

        // confirmation cards for queued agent actions
        let ids: Vec<(u64, String, Value)> = self
            .session
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.id, c.tool.clone(), c.args.clone()))
            .collect();
        for (id, tool, args) in ids {
            let frame = egui::Frame::new()
                .fill(Color32::from_rgb(0x2D, 0x24, 0x14))
                .inner_margin(egui::Margin::same(6));
            frame.show(ui, |ui| {
                // key+value as one label per line: the long args JSON
                // gets the full pane width instead of overflowing, and
                // the buttons never collide with either
                ui.colored_label(theme::WARN, format!("agent requests: {tool}"));
                ui.colored_label(theme::MUTED, args.to_string());
                ui.horizontal(|ui| {
                    if ui.button("Approve").clicked() {
                        if let Some(c) = self.session.take_confirmation(id, true) {
                            let s = self.session.clone();
                            std::thread::spawn(move || {
                                match registry::run_approved(&s, &c.tool, &c.args) {
                                    Ok(v) => {
                                        log::info!("approved agent action {} -> ok: {v}", c.tool)
                                    }
                                    Err(e) => {
                                        log::warn!("approved agent action {} failed: {e}", c.tool)
                                    }
                                }
                            });
                        }
                    }
                    if ui.button("Deny").clicked() {
                        self.session.take_confirmation(id, false);
                    }
                });
            });
        }

        // transcript — cap its height so the composer row below stays
        // visible (an uncapped auto_shrink ScrollArea claims the whole
        // remaining pane and clips the input row off-screen)
        let composer_h = 64.0; // separator + composer row + slack
        let transcript_h = (ui.available_height() - composer_h).max(80.0);
        egui::ScrollArea::vertical()
            .id_salt("chat_scroll")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height(transcript_h)
            .show(ui, |ui| {
                for m in &self.chat_msgs {
                    let role = m["role"].as_str().unwrap_or("?");
                    let content = m["content"].as_str().unwrap_or("");
                    if role == "user" {
                        ui.colored_label(theme::ACCENT, format!("you: {content}"));
                    } else if role == "assistant" {
                        ui.label(content);
                    }
                }
                if self.chat_busy {
                    ui.colored_label(theme::MUTED, "thinking… (tool rounds run against the same registry the MCP server serves)");
                }
            });
        ui.separator();
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 130.0).max(120.0);
            let re = ui.add_sized(
                [w, 22.0],
                egui::TextEdit::singleline(&mut self.chat_input).hint_text("ask about logs, params, or tuning…"),
            );
            let send = ui.button(if self.chat_busy { "…" } else { "Send" }).clicked()
                || (re.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if send && !self.chat_busy && !self.chat_input.trim().is_empty() {
                let text = std::mem::take(&mut self.chat_input);
                self.chat_msgs.push(json!({"role": "user", "content": text}));
                if let Some(p) = self.provider.clone() {
                    self.chat_busy = true;
                    let s = self.session.clone();
                    let mut msgs = self.chat_msgs.clone();
                    let (tx, rx) = unbounded();
                    self.chat_rx = rx;
                    std::thread::spawn(move || {
                        let out = p.chat(&s, &mut msgs);
                        let _ = tx.send(out);
                    });
                } else {
                    self.chat_msgs.push(json!({"role": "assistant", "content":
                        "no model configured: set RLIVETUNER_AI_KEY (and optionally RLIVETUNER_AI_BASE / RLIVETUNER_AI_MODEL), \
                         or an ai:{base_url,model} block in %APPDATA%\\RLiveTuner\\config.json (keyless local servers OK). \
                         External agents can already drive the app over MCP on the tool registry."}));
                }
            }
        });
    }

    // ---------------- logging profiles (Logger tab) ----------------

    fn profiles_bar(&mut self, ui: &mut Ui) {
        if let Some(s) = self.mgr_store.as_ref() {
            self.profiles = s.list_profiles();
        }
        let names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        if self.prof_pick > names.len() {
            self.prof_pick = 0;
        }
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label("Logging profile:");
                let cur = if self.prof_pick == 0 {
                    "(none)".to_string()
                } else {
                    names[self.prof_pick - 1].clone()
                };
                egui::ComboBox::from_id_salt("prof_pick")
                    .selected_text(cur)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.prof_pick, 0, "(none)");
                        for (i, nm) in names.iter().enumerate() {
                            ui.selectable_value(&mut self.prof_pick, i + 1, nm);
                        }
                    });
                if self.prof_pick > 0 && ui.button("Load").clicked() {
                    let nm = names[self.prof_pick - 1].clone();
                    if let Some(p) = self.profiles.iter().find(|p| p.name == nm) {
                        self.session
                            .command(WorkerCommand::ApplyParamSelection {
                                names: p.params.clone(),
                            });
                        self.prof_msg =
                            format!("profile '{nm}' loaded ({} params)", p.params.len());
                    }
                }
                if self.prof_pick > 0 && ui.button("Delete").clicked() {
                    let nm = names[self.prof_pick - 1].clone();
                    if let Some(s) = self.mgr_store.as_ref() {
                        match s.delete_profile(&nm) {
                            Ok(()) => {
                                self.prof_pick = 0;
                                self.prof_msg = format!("profile '{nm}' deleted");
                            }
                            Err(e) => self.prof_msg = format!("profile delete failed: {e}"),
                        }
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_sized(
                    [170.0, 18.0],
                    egui::TextEdit::singleline(&mut self.prof_name).hint_text("new profile name"),
                );
                ui.add_sized(
                    [210.0, 18.0],
                    egui::TextEdit::singleline(&mut self.prof_note)
                        .hint_text("notes \u{2014} what task is this log for"),
                );
                if ui.button("Save current selection").clicked() {
                    let cols = self.session.column_list();
                    let sel: Vec<String> = cols
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| self.enabled.get(*i).copied().unwrap_or(false))
                        .map(|(_, (n, _))| n.clone())
                        .collect();
                    if sel.is_empty() {
                        self.prof_msg = "nothing selected to save".into();
                    } else if let Some(s) = self.mgr_store.as_ref() {
                        let pr = LogProfile {
                            name: self.prof_name.clone(),
                            params: sel,
                            notes: self.prof_note.clone(),
                            created: 0,
                        };
                        match s.save_profile(pr) {
                            Ok(p) => {
                                self.prof_msg =
                                    format!("profile '{}' saved ({} params)", p.name, p.params.len());
                                self.prof_name.clear();
                                self.prof_note.clear();
                            }
                            Err(e) => self.prof_msg = format!("profile save failed: {e}"),
                        }
                    } else {
                        self.prof_msg = "set a manager root on the Vehicles tab first".into();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_sized(
                    [330.0, 18.0],
                    egui::TextEdit::singleline(&mut self.ai_task)
                        .hint_text("tuning task for an AI-built profile (knock pull, part-throttle AFR\u{2026})"),
                );
                if ui
                    .button("Ask copilot")
                    .on_hover_text(
                        "writes a profile-building prompt into the copilot chat; the copilot \
                         lists params, picks them, saves and applies the profile",
                    )
                    .clicked()
                {
                    let task = if self.ai_task.trim().is_empty() {
                        "general drive-quality logging".to_string()
                    } else {
                        self.ai_task.trim().to_string()
                    };
                    self.chat_input = format!(
                        "Build a logging profile for this tuning task: {task}. Call \
                         list_logging_params to see what this ECU supports, choose the \
                         parameters that actually matter for the task (stay focused, 10-25 \
                         params), save_logging_profile with a short descriptive name, then \
                         apply_logging_profile."
                    );
                    self.prof_msg = "prompt written into the copilot chat \u{2014} send it there".into();
                }
            });
            if !self.prof_msg.is_empty() {
                let bad = self.prof_msg.contains("failed") || self.prof_msg.contains("nothing");
                ui.colored_label(if bad { theme::BAD } else { theme::MUTED }, &self.prof_msg);
            }
        });
    }

    /// Legacy numeric fallback when no custom gauge layout is saved.
    fn dashboard(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        let active: Vec<(usize, &String, &String)> = cols
            .iter()
            .enumerate()
            .filter(|(i, _)| self.enabled.get(*i).copied().unwrap_or(false))
            .map(|(i, (n, u))| (i, n, u))
            .collect();
        if active.is_empty() {
            ui.colored_label(
                theme::MUTED,
                "Nothing selected \u{2014} tick parameters in the list (left), load a profile, or ask the copilot.",
            );
            return;
        }
        let tile_w = 190.0f32;
        let per = ((ui.available_width() / tile_w).floor() as usize).max(1);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for chunk in active.chunks(per) {
                    ui.horizontal(|ui| {
                        for (i, name, unit) in chunk {
                            let v = snap.values.get(*i).copied().unwrap_or(f64::NAN);
                            egui::Frame::new()
                                .fill(theme::SIDE)
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(tile_w - 24.0);
                                    ui.label(
                                        egui::RichText::new(name.as_str())
                                            .small()
                                            .color(theme::MUTED),
                                    );
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(fmt(v)).monospace().size(20.0),
                                        );
                                        if !unit.is_empty() {
                                            ui.label(
                                                egui::RichText::new(unit.as_str())
                                                    .small()
                                                    .color(theme::MUTED),
                                            );
                                        }
                                    });
                                });
                            ui.add_space(8.0);
                        }
                    });
                    ui.add_space(6.0);
                }
            });
    }

    // ---------------- Telemetry tab (stacked graphs + log viewer) ----------------

    /// Telemetry parameter list: one row per LOGGED parameter; the
    /// checkbox toggles its graph. Parameters the Logger does not
    /// collect cannot be graphed, so they do not appear at all — the
    /// way to graph more is to log more (Logger tab).
    fn telemetry_sidebar(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        // graph ticks are UI state over the current column set; a
        // republished column list (defs swap at connect) restarts them
        if self.telem_show.len() != cols.len() {
            self.telem_show = vec![false; cols.len()];
        }
        ui.heading("Parameters");
        // file mode: the list is the FILE's own columns -- viewing a
        // log needs no adapter, no logging session, nothing live
        if self.telem_source_file {
            let file_cols: Vec<(String, String, f64)> = self
                .log_data
                .as_ref()
                .map(|ld| {
                    let cols = self.session.column_list();
                    ld.names
                        .iter()
                        .enumerate()
                        .map(|(j, n)| {
                            let unit = cols
                                .iter()
                                .find(|c| &c.0 == n)
                                .map(|c| c.1.clone())
                                .unwrap_or_default();
                            let last = ld
                                .columns
                                .get(j)
                                .and_then(|c| c.iter().rev().find(|v| v.is_finite()))
                                .copied()
                                .unwrap_or(f64::NAN);
                            (n.clone(), unit, last)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if file_cols.is_empty() {
                ui.label(
                    egui::RichText::new("no log loaded \u{2014} use Open log\u{2026}")
                        .color(theme::MUTED),
                );
                return;
            }
            ui.label(
                egui::RichText::new(format!(
                    "\u{2610} tick row or name = graph \u{b7} {} columns in {}",
                    file_cols.len(),
                    self.log_data
                        .as_ref()
                        .map(|ld| {
                            ld.path
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        })
                        .unwrap_or_default(),
                ))
                .small()
                .color(theme::MUTED),
            );
            ui.horizontal(|ui| {
                if ui
                    .button("All")
                    .on_hover_text("graph every column in the file")
                    .clicked()
                {
                    self.telem_show_file
                        .extend(file_cols.iter().cloned().map(|c| c.0));
                }
                if ui
                    .button("None")
                    .on_hover_text("clear all graphs")
                    .clicked()
                {
                    self.telem_show_file.clear();
                }
            });
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, unit, v) in &file_cols {
                        let on = self.telem_show_file.contains(name);
                        let frame = egui::Frame::new()
                            .fill(if on {
                                Color32::from_rgb(0x09, 0x47, 0x70)
                            } else {
                                theme::SIDE
                            })
                            .inner_margin(egui::Margin::symmetric(4, 2));
                        frame.show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let mut graph = on;
                                if ui
                                    .checkbox(&mut graph, "")
                                    .on_hover_text("graph this column from the file")
                                    .changed()
                                {
                                    if graph {
                                        self.telem_show_file.insert(name.clone());
                                    } else {
                                        self.telem_show_file.remove(name);
                                    }
                                }
                                let has_unit = !unit.is_empty();
                                let unit_w = if has_unit {
                                    46.0f32.min(ui.available_width())
                                } else {
                                    0.0
                                };
                                let value_w = 120.0f32.min(ui.available_width() - unit_w);
                                let name_w =
                                    (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                                let name_btn =
                                    egui::Button::selectable(on, name.as_str()).truncate();
                                if ui
                                    .add_sized([name_w, 16.0], name_btn)
                                    .on_hover_text("click to graph this column")
                                    .clicked()
                                {
                                    if on {
                                        self.telem_show_file.remove(name);
                                    } else {
                                        self.telem_show_file.insert(name.clone());
                                    }
                                }
                                if has_unit {
                                    ui.add_sized(
                                        [unit_w, 14.0],
                                        egui::Label::new(
                                            egui::RichText::new(unit.clone())
                                                .color(theme::MUTED)
                                                .size(11.0),
                                        )
                                        .truncate()
                                        .halign(egui::Align::RIGHT),
                                    );
                                }
                                ui.add_sized(
                                    [value_w, 14.0],
                                    egui::Label::new(egui::RichText::new(fmt(*v)).monospace())
                                        .truncate()
                                        .halign(egui::Align::RIGHT),
                                );
                            });
                        });
                    }
                });
            return;
        }
        ui.label(
            egui::RichText::new("\u{2610} tick row or name = graph \u{b7} only logged params")
                .small()
                .color(theme::MUTED),
        );
        let st = self.session.worker.status.load_full();
        if !st.params_source.is_empty() {
            ui.label(egui::RichText::new(st.params_source.clone()).weak().small());
        }
        let logged: Vec<usize> = (0..cols.len())
            .filter(|i| snap.enabled.get(*i).copied().unwrap_or(false))
            .collect();
        if !logged.is_empty() {
            // select/deselect graphs in bulk: "all" means every LOGGED
            // param (unlogged ones cannot be graphed at all)
            ui.horizontal(|ui| {
                if ui
                    .button("All")
                    .on_hover_text(format!(
                        "graph every logged parameter ({} total)",
                        logged.len()
                    ))
                    .clicked()
                {
                    for &i in &logged {
                        self.telem_show[i] = true;
                    }
                }
                if ui
                    .button("None")
                    .on_hover_text("clear all graphs")
                    .clicked()
                {
                    for &i in &logged {
                        self.telem_show[i] = false;
                    }
                }
            });
        }
        if logged.is_empty() {
            ui.label(
                egui::RichText::new(
                    "nothing is being logged \u{2014} tick parameters on the Logger tab first",
                )
                .color(theme::MUTED),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for &i in &logged {
                    let (name, unit) = &cols[i];
                    let v = snap.values.get(i).copied().unwrap_or(f64::NAN);
                    let frame = egui::Frame::new()
                        .fill(if self.telem_show[i] {
                            Color32::from_rgb(0x09, 0x47, 0x70)
                        } else {
                            theme::SIDE
                        })
                        .inner_margin(egui::Margin::symmetric(4, 2));
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let mut graph = self.telem_show[i];
                            if ui
                                .checkbox(&mut graph, "")
                                .on_hover_text("graph this parameter on the Telemetry tab")
                                .changed()
                            {
                                self.telem_show[i] = graph;
                            }
                            let has_unit = !unit.is_empty();
                            let unit_w = if has_unit {
                                46.0f32.min(ui.available_width())
                            } else {
                                0.0
                            };
                            let value_w = 120.0f32.min(ui.available_width() - unit_w);
                            let name_w = (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                            // the name is a second toggle target so the
                            // whole row responds, not just the tiny box
                            let name_btn =
                                egui::Button::selectable(self.telem_show[i], name.as_str())
                                    .truncate();
                            if ui
                                .add_sized([name_w, 16.0], name_btn)
                                .on_hover_text("click to graph this parameter")
                                .clicked()
                            {
                                self.telem_show[i] = !self.telem_show[i];
                            }
                            if has_unit {
                                ui.add_sized(
                                    [unit_w, 14.0],
                                    egui::Label::new(
                                        egui::RichText::new(unit.clone())
                                            .color(theme::MUTED)
                                            .size(11.0),
                                    )
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                                );
                            }
                            ui.add_sized(
                                [value_w, 14.0],
                                egui::Label::new(egui::RichText::new(fmt(v)).monospace())
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                            );
                        });
                    });
                }
            });
    }

    fn telemetry_tab(&mut self, ui: &mut Ui) {
        if self.log_comparison.active {
            if let Some(draft) = self.log_comparison.show(ui) {
                self.chat_input = draft;
            }
            return;
        }
        // graphing list: only parameters the Logger collects appear here,
        // and the checkbox ticks the GRAPH (not the collection)
        egui::Panel::left("telem_params")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| self.telemetry_sidebar(ui));

        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(!self.telem_source_file, "Live")
                .on_hover_text("trace the running session")
                .clicked()
            {
                self.telem_source_file = false;
            }
            let file_label = self
                .log_data
                .as_ref()
                .and_then(|ld| {
                    ld.path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "no log loaded".into());
            if ui
                .selectable_label(self.telem_source_file, format!("File: {file_label}"))
                .on_hover_text("view a saved log; disabled until one is loaded")
                .clicked()
            {
                if self.log_data.is_some() {
                    self.telem_source_file = true;
                }
            }
            if ui.button("Open log\u{2026}").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Log files", &["csv", "log", "rlt"])
                    .set_title("View log in telemetry")
                    .pick_file()
                {
                    self.start_log_load(path);
                }
            }
            if ui.button("Compare logs…").clicked() {
                let paths = if self.telem_source_file {
                    self.log_data.iter().map(|log| log.path.clone()).collect()
                } else {
                    Vec::new()
                };
                self.start_log_overlay(paths);
            }
            ui.add_space(12.0);
            ui.label("window");
            ui.add(
                egui::DragValue::new(&mut self.telem_window_s)
                    .speed(0.5)
                    .suffix(" s")
                    .range(1.0..=MAX_TELEM_WINDOW_S),
            );
            if ui
                .button(if self.telem_legend {
                    "legend \u{25be}"
                } else {
                    "legend \u{25b8}"
                })
                .on_hover_text("show/hide the graph legend")
                .clicked()
            {
                self.telem_legend = !self.telem_legend;
            }
            if self.log_loading {
                ui.spinner();
            }
            if !self.log_note.is_empty() {
                ui.colored_label(theme::MUTED, &self.log_note);
            }
        });
        ui.separator();
        self.telemetry_charts(ui);
    }

    /// Enter comparison mode and asynchronously add saved recordings.
    pub fn start_log_overlay(&mut self, paths: Vec<std::path::PathBuf>) {
        self.tab = Tab::Telemetry;
        self.log_comparison.load(paths);
    }

    /// harvest one finished parse (what draw_frame's loop drains;
    /// exposed so tests can assert the channel wiring itself)
    pub fn poll_log_load(&mut self) -> Option<Result<rt_comms::worker::LogData, String>> {
        self.log_rx.try_recv().ok()
    }

    /// spawn a background CSV parse; the result lands in log_rx and
    /// draw_frame's harvest loop clears the spinner (seam so the
    /// wiring is testable without the modal file dialog)
    pub fn start_log_load(&mut self, path: std::path::PathBuf) {
        self.log_loading = true;
        self.log_note = "parsing\u{2026}".into();
        let tx = self.log_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_log_csv(&path).map_err(|e| e.to_string()));
        });
    }

    /// stacked graphs: one relative-scale strip per shown parameter,
    /// all strips sharing the same time window; only parameters the
    /// Logger collects can be shown
    fn telemetry_charts(&mut self, ui: &mut Ui) {
        let cols = self.session.column_list();
        let vis: Vec<usize> = (0..cols.len())
            .filter(|i| self.telem_show.get(*i).copied().unwrap_or(false))
            .collect();
        let live_markers = if self.telem_source_file {
            Vec::new()
        } else {
            self.session.worker.markers.events()
        };
        let markers: Vec<(f64, &str)> = if self.telem_source_file {
            self.log_data
                .iter()
                .flat_map(|ld| ld.markers.iter())
                .map(|m| (m.time_ms / 1000.0, m.label.as_str()))
                .collect()
        } else {
            live_markers
                .iter()
                .map(|m| (m.t_micros as f64 / 1e6, m.label.as_str()))
                .collect()
        };
        if vis.is_empty()
            && markers.is_empty()
            && !(self.telem_source_file && !self.telem_show_file.is_empty())
        {
            ui.colored_label(
                theme::MUTED,
                if self.telem_source_file {
                    "No graphs \u{2014} tick the file's columns in the list (left) to plot them."
                } else {
                    "No graphs \u{2014} tick parameters in the list (left) to graph them. \
                     Only logged parameters appear there \u{2014} enable more on the Logger tab."
                },
            );
            return;
        }
        // time bounds of the active source
        let (mut t_lo, mut t_hi) = if self.telem_source_file {
            match self.log_data.as_ref() {
                Some(ld) if !ld.times_ms.is_empty() => (
                    ld.times_ms[0] / 1e3,
                    ld.times_ms[ld.times_ms.len() - 1] / 1e3,
                ),
                Some(ld) if !ld.markers.is_empty() => (
                    ld.markers[0].time_ms / 1000.0,
                    ld.markers[0].time_ms / 1000.0,
                ),
                _ => {
                    ui.colored_label(theme::MUTED, "no log loaded \u{2014} open one or pick Live");
                    (0.0, 0.0)
                }
            }
        } else {
            let h = self.session.history.lock().unwrap();
            match (h.front(), h.back()) {
                (Some(a), Some(b)) => (a.t_micros as f64 / 1e6, b.t_micros as f64 / 1e6),
                _ => markers.first().map_or((0.0, 0.0), |&(t, _)| (t, t)),
            }
        };
        // File markers extend the scrub strip even when no sample was
        // taken at the marker time. Live markers also advance the tail.
        for &(t, _) in &markers {
            if self.telem_source_file {
                t_lo = t_lo.min(t);
            }
            t_hi = t_hi.max(t);
        }
        let span = (t_hi - t_lo).max(0.0);
        let win = self
            .telem_window_s
            .clamp(1.0, MAX_TELEM_WINDOW_S)
            .min(span.max(0.001));
        let max_left = (t_hi - win).max(t_lo);
        self.telem_scrub = self.telem_scrub.clamp(t_lo, max_left);
        let (w0, w1) = if self.telem_source_file {
            (self.telem_scrub, self.telem_scrub + win)
        } else {
            (t_hi - win, t_hi)
        };

        // overview tracks the CURRENT graph selection: recompute when
        // the file or the ticked column set changes (deferred assignment
        // so the ld borrow ends first)
        if self.telem_source_file {
            let mut refresh: Option<(u64, Vec<ActivityBucket>)> = None;
            if let Some(ld) = self.log_data.as_ref() {
                if !ld.times_ms.is_empty() {
                    use std::hash::{Hash, Hasher};
                    let mut names: Vec<&String> = self.telem_show_file.iter().collect();
                    names.sort();
                    let mut h = std::hash::DefaultHasher::new();
                    ld.path.hash(&mut h);
                    ld.times_ms.len().hash(&mut h);
                    names.hash(&mut h);
                    let sig = h.finish();
                    if sig != self.log_activity_sig {
                        refresh = Some((
                            sig,
                            log_activity_overview(
                                ld,
                                ACTIVITY_BUCKETS,
                                Some(&self.telem_show_file),
                            ),
                        ));
                    }
                }
            }
            if let Some((sig, act)) = refresh {
                self.log_activity_sig = sig;
                self.log_activity = act;
            }
        }

        // decimated series, window-aligned across all strips
        let mut series: Vec<(String, Color32, Vec<(f64, f64)>)> = Vec::new();
        if self.telem_source_file {
            if let Some(ld) = self.log_data.as_ref() {
                let a = lower_idx(&ld.times_ms, w0 * 1e3);
                let b = upper_idx(&ld.times_ms, w1 * 1e3);
                let stride = ((b - a) / 2000).max(1);
                // the FILE's columns drive the strips: names, order and
                // data all come from the CSV header, never the live
                // session column set (which may have changed since)
                let mut k = 0usize;
                for (j, name) in ld.names.iter().enumerate() {
                    if !self.telem_show_file.contains(name) {
                        continue;
                    }
                    let Some(col) = ld.columns.get(j) else {
                        continue;
                    };
                    let pts: Vec<(f64, f64)> = (a..b)
                        .step_by(stride)
                        .filter_map(|j2| {
                            let v = col[j2];
                            v.is_finite().then(|| (ld.times_ms[j2] / 1e3, v))
                        })
                        .collect();
                    series.push((name.clone(), SERIES_COLORS[k % SERIES_COLORS.len()], pts));
                    k += 1;
                }
            }
        } else {
            let h = self.session.history.lock().unwrap();
            let stride = (h.len() / 2000).max(1);
            for (k, &i) in vis.iter().enumerate() {
                let pts: Vec<(f64, f64)> = h
                    .iter()
                    .step_by(stride)
                    .filter_map(|f| {
                        let t = f.t_micros as f64 / 1e6;
                        if t < w0 {
                            return None;
                        }
                        let v = f.values.get(i).copied()?;
                        v.is_finite().then(|| (t, v))
                    })
                    .collect();
                series.push((
                    cols.get(i).map(|c| c.0.clone()).unwrap_or_default(),
                    SERIES_COLORS[k % SERIES_COLORS.len()],
                    pts,
                ));
            }
        }

        // collapsible legend: name + latest in-window value per strip
        if self.telem_legend {
            ui.horizontal_wrapped(|ui| {
                for (name, color, pts) in &series {
                    ui.colored_label(*color, format!("\u{25a0} {name}"));
                    if let Some(p) = pts.last() {
                        ui.label(egui::RichText::new(fmt(p.1)).monospace().size(11.0));
                    }
                    ui.label("   ");
                }
            });
            ui.separator();
        }

        // scrubbable timeline with an activity overview of the whole
        // log: every strip column = one time bucket, blue->teal->amber by
        // contrast-normalized signal MOVEMENT; knock-event buckets red.
        ui.separator();
        if self.telem_source_file && (t_hi > t_lo || !markers.is_empty()) {
            let w0v = w0;
            let w1v = w1;
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:.1}s", w0v))
                        .monospace()
                        .size(11.0),
                );
                let wide = (ui.available_width() - 170.0).max(80.0);
                let (srect, sres) =
                    ui.allocate_exact_size(egui::vec2(wide, 26.0), egui::Sense::click_and_drag());
                let painter = ui.painter();
                painter.rect_filled(srect, 2.0, theme::BG);
                border(painter, srect);
                // Keep movement bars over the numeric sample span when
                // a leading or trailing marker extends this strip.
                let map_t = |tv: f64| -> f32 {
                    srect.left()
                        + (((tv - t_lo) / (t_hi - t_lo).max(1e-9)) * srect.width() as f64) as f32
                };
                let sample_span = self.log_data.as_ref().and_then(|ld| {
                    Some((
                        map_t(*ld.times_ms.first()? / 1e3),
                        map_t(*ld.times_ms.last()? / 1e3),
                    ))
                });
                if !self.log_activity.is_empty()
                    && let Some((left, right)) = sample_span
                {
                    let nb = self.log_activity.len();
                    let bw = (right - left) / nb as f32;
                    let mid = srect.center().y;
                    for (j, cell) in self.log_activity.iter().enumerate() {
                        let s = cell.score.clamp(0.0, 1.0);
                        let x0 = left + j as f32 * bw;
                        let half = srect.height() * (0.06 + 0.44 * s);
                        let bar = Rect::from_min_max(
                            egui::pos2(x0, mid - half),
                            egui::pos2(x0 + bw + 0.5, mid + half),
                        );
                        // red is RESERVED for knock; ordinary activity runs
                        // blue -> teal -> amber so a busy log never reads as
                        // a wall of knock
                        let col = if cell.knock {
                            Color32::from_rgb(0xE0, 0x30, 0x30)
                        } else {
                            scrub_tint(s)
                        };
                        painter.rect_filled(bar, 0.0, col);
                    }
                }
                // dim outside the visible window, outline the window
                let dim = Color32::from_rgba_unmultiplied(10, 10, 12, 150);
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(srect.left(), srect.top()),
                        egui::pos2(map_t(w0v), srect.bottom()),
                    ),
                    0.0,
                    dim,
                );
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(map_t(w1v), srect.top()),
                        egui::pos2(srect.right(), srect.bottom()),
                    ),
                    0.0,
                    dim,
                );
                painter.rect_stroke(
                    Rect::from_min_max(
                        egui::pos2(map_t(w0v), srect.top() + 1.0),
                        egui::pos2(map_t(w1v), srect.bottom() - 1.0),
                    ),
                    1.0,
                    Stroke::new(1.5, theme::ACCENT),
                    egui::StrokeKind::Middle,
                );
                let ticks: Vec<_> = markers
                    .iter()
                    .map(|&(t, label)| (t, label, theme::GOOD))
                    .collect();
                crate::marker_timeline::paint_ticks(ui, &sres, srect, &ticks, t_lo, t_hi);
                if sres.hovered() {
                    if let Some(p) = sres.hover_pos() {
                        let frac = ((p.x - srect.left()) / srect.width().max(1.0)) as f64;
                        let tv = t_lo + frac.clamp(0.0, 1.0) * (t_hi - t_lo);
                        painter.text(
                            egui::pos2(p.x, srect.top() - 3.0),
                            egui::Align2::CENTER_BOTTOM,
                            format!("{:.1}s", tv),
                            FontId::proportional(10.0),
                            theme::FG,
                        );
                    }
                }
                if (sres.clicked() || sres.dragged()) {
                    if let Some(p) = sres.interact_pointer_pos() {
                        let frac = ((p.x - srect.left()) / srect.width().max(1.0)) as f64;
                        let span_scrub = (max_left - t_lo).max(0.0);
                        self.telem_scrub = t_lo + frac.clamp(0.0, 1.0) * span_scrub;
                    }
                }
                if sres.hovered() {
                    ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
                }
                ui.label(
                    egui::RichText::new(format!("{:.0}s / {win:.0}s window", t_hi))
                        .monospace()
                        .size(11.0),
                );
            });
            ui.label(
                egui::RichText::new(
                    "red = knock \u{b7} bar height/color = how much the parameters MOVED there vs this log\u{2019}s baseline (pulls, tip-ins, shifts glow; steady cruise stays dark) \u{b7} click or drag the strip to jump the \u{2264}30 s window",
                )
                .small()
                .color(theme::MUTED),
            );
        } else if !self.telem_source_file {
            let ticks: Vec<_> = markers
                .iter()
                .map(|&(t, label)| (t, label, theme::GOOD))
                .collect();
            crate::marker_timeline::strip(ui, &ticks, w0, w1);
            ui.colored_label(
                theme::MUTED,
                format!(
                    "live window: last {win:.0} s \u{2014} open a log file to scrub its timeline"
                ),
            );
        }

        // stacked strips: the timeline row above already
        // claimed its height -- strips share what is left

        let n = series.len().max(1);
        let sh = (ui.available_height() / n as f32).max(64.0);
        let strip = |ui: &mut Ui, name: &str, color: Color32, pts: &[(f64, f64)]| {
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), sh), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 2.0, theme::BG);
            border(painter, rect);
            painter.text(
                Pos2::new(rect.left() + 6.0, rect.top() + 3.0),
                egui::Align2::LEFT_TOP,
                name,
                FontId::proportional(11.0),
                color,
            );
            if pts.len() > 1 {
                let vmin = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                let vmax = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
                let (vmin, vmax) = if vmin == vmax {
                    (vmin - 1.0, vmax + 1.0)
                } else {
                    (vmin, vmax)
                };
                painter.text(
                    Pos2::new(rect.right() - 4.0, rect.top() + 3.0),
                    egui::Align2::RIGHT_TOP,
                    format!("{vmin:.2} \u{2026} {vmax:.2}"),
                    FontId::proportional(10.0),
                    theme::MUTED,
                );
                let map = |t: f64, v: f64| -> Pos2 {
                    let x = rect.left()
                        + (((t - w0) / (w1 - w0).max(1e-9)) * rect.width() as f64) as f32;
                    let y = rect.bottom()
                        - (((v - vmin) / (vmax - vmin)) * rect.height() as f64) as f32;
                    Pos2::new(x, y)
                };
                for f in [0.0, 0.5, 1.0] {
                    let v = vmin + f * (vmax - vmin);
                    let p = map(w0, v);
                    painter.line_segment(
                        [Pos2::new(rect.left(), p.y), Pos2::new(rect.right(), p.y)],
                        Stroke::new(0.5, Color32::from_rgb(0x2D, 0x2D, 0x30)),
                    );
                    painter.text(
                        Pos2::new(rect.left() + 4.0, p.y - 8.0),
                        egui::Align2::LEFT_TOP,
                        format!("{v:.2}"),
                        FontId::proportional(10.0),
                        theme::MUTED,
                    );
                }
                let line: Vec<Pos2> = pts.iter().map(|(t, v)| map(*t, *v)).collect();
                painter.add(Shape::line(line, Stroke::new(1.5, color)));
            } else {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "no data in window",
                    FontId::proportional(11.0),
                    theme::MUTED,
                );
            }
            ui.add_space(4.0);
        };
        if sh * n as f32 > ui.available_height() {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, color, pts) in &series {
                        strip(ui, name, *color, pts);
                    }
                });
        } else {
            for (name, color, pts) in &series {
                strip(ui, name, *color, pts);
            }
        }
    }
    // ---------------- OpenPort 2.0 SD LogCfg generator tab ----------------

    fn logcfg_copy_from_logger(&mut self) {
        let Some(def) = self.logcfg.def.as_ref() else {
            self.logcfg.note = "load a logger_*.xml definition first".into();
            return;
        };
        let cols = self.session.column_list();
        let snap = self.session.worker.latest.load_full();
        let enabled_names: std::collections::HashSet<String> = cols
            .iter()
            .enumerate()
            .filter(|(i, _)| snap.enabled.get(*i).copied().unwrap_or(false))
            .map(|(_, (n, _))| n.to_ascii_lowercase())
            .collect();
        if enabled_names.is_empty() {
            self.logcfg.note = "no parameters currently enabled on the Logger tab".into();
            return;
        }
        let ecu = self.logcfg.ecu_id.trim().to_ascii_lowercase();
        let mut added = 0usize;
        for p in &def.params {
            if p.depends {
                continue;
            }
            if !p.ecu_addresses.is_empty()
                && !p
                    .ecu_addresses
                    .iter()
                    .any(|b| b.ecu_ids.iter().any(|i| i == &ecu))
            {
                continue;
            }
            let pname = p.name.to_ascii_lowercase();
            let pname_id = format!("{} ({})", p.name, p.id).to_ascii_lowercase();
            if enabled_names.contains(&pname) || enabled_names.contains(&pname_id) {
                self.logcfg.selected.entry(p.id.clone()).or_insert_with(|| {
                    added += 1;
                    (p.conversions.first().map(|c| c.units.clone()), 0)
                });
            }
        }
        self.logcfg.note = format!(
            "copied {added} parameter(s) from Logger selection ({} total selected)",
            self.logcfg.selected.len()
        );
    }

    #[doc(hidden)]
    pub fn logcfg_preview_text(&self) -> String {
        let Some(def) = self.logcfg.def.as_ref() else {
            return String::new();
        };
        generate_logcfg(def, &self.logcfg.options()).text
    }

    fn logcfg_tab(&mut self, ui: &mut Ui) {
        // ---- Row 1: Logger definition XML ----
        ui.horizontal(|ui| {
            ui.label("Logger defs:");
            let w = (ui.available_width() - 160.0).max(120.0);
            ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.logcfg.def_path)
                    .hint_text("auto-loaded from session (or browse for logger_*.xml)"),
            );
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("RomRaider Logger Defs", &["xml"])
                    .set_title("Open RomRaider logger definition XML")
                    .pick_file()
                {
                    match LoggerDef::load(&p) {
                        Ok(d) => {
                            let arc = Arc::new(d);
                            let ecu_ids = arc.ecu_ids();
                            self.logcfg.def_path = p.display().to_string();
                            self.logcfg.note = format!(
                                "loaded {} ({} params, {} switches, {} ECUs)",
                                p.file_name().and_then(|s| s.to_str()).unwrap_or("defs"),
                                arc.params.len(),
                                arc.switches.len(),
                                ecu_ids.len()
                            );
                            self.logcfg.ecu_ids = ecu_ids;
                            self.logcfg.def = Some(arc);
                        }
                        Err(e) => {
                            self.logcfg.note = format!("failed to load logger defs: {e}");
                        }
                    }
                }
            }
        });

        // ---- Row 2: ECU ID, Protocol, Trigger ----
        ui.horizontal_wrapped(|ui| {
            ui.label("ECU ID:");
            ui.add_sized(
                [120.0, 20.0],
                egui::TextEdit::singleline(&mut self.logcfg.ecu_id).hint_text("e.g. 52125A5007"),
            );
            if !self.logcfg.ecu_ids.is_empty() {
                egui::ComboBox::from_id_salt("logcfg_ecu_pick")
                    .selected_text(if self.logcfg.ecu_id.is_empty() {
                        "Pick ECU…"
                    } else {
                        self.logcfg.ecu_id.as_str()
                    })
                    .width(130.0)
                    .show_ui(ui, |ui| {
                        for id in &self.logcfg.ecu_ids {
                            ui.selectable_value(&mut self.logcfg.ecu_id, id.clone(), id);
                        }
                    });
            }
            let live_ecu = self.session.worker.status.load().ecu_id.clone();
            if !live_ecu.is_empty()
                && ui
                    .button(format!("Use ECU {live_ecu}"))
                    .on_hover_text("fill ECU ID from the connected ECU")
                    .clicked()
            {
                self.logcfg.ecu_id = live_ecu;
            }
            ui.separator();
            ui.label("Protocol:");
            ui.radio_value(
                &mut self.logcfg.protocol,
                LogCfgProtocol::SsmCan,
                "CAN (ssmcan)",
            );
            ui.radio_value(
                &mut self.logcfg.protocol,
                LogCfgProtocol::SsmK,
                "K-Line (ssmk)",
            );
            ui.separator();
            ui.label("Trigger:");
            egui::ComboBox::from_id_salt("logcfg_trigger")
                .selected_text(match self.logcfg.trigger {
                    LogCfgTrigger::Defogger => "Defogger Switch",
                    LogCfgTrigger::EngineRunning => "Engine Running (RPM > 0)",
                    LogCfgTrigger::AlwaysOn => "Always On",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::Defogger,
                        "Defogger Switch",
                    );
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::EngineRunning,
                        "Engine Running (RPM > 0)",
                    );
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::AlwaysOn,
                        "Always On",
                    );
                });
        });

        // ---- Row 3: OpenPort 2.0 options + actions ----
        let generated = self
            .logcfg
            .def
            .as_ref()
            .map(|d| generate_logcfg(d, &self.logcfg.options()));

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.logcfg.zero_sample_count, "zerosamplecount = 1");
            ui.checkbox(&mut self.logcfg.zero_time_count, "zerotimecount = 1");
            ui.checkbox(&mut self.logcfg.debug_noout, "debug = noout")
                .on_hover_text("suppress logcfg.out on SD card for faster OpenPort startup");
            ui.separator();
            if ui
                .button("Copy from Logger")
                .on_hover_text("add every parameter currently ticked on the Logger tab")
                .clicked()
            {
                self.logcfg_copy_from_logger();
            }
            if ui
                .button("Import profile.xml…")
                .on_hover_text("import selected parameters from a RomRaider Logger profile XML")
                .clicked()
            {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("RomRaider Profile", &["xml"])
                    .set_title("Import RomRaider Logger profile.xml")
                    .pick_file()
                {
                    match std::fs::read(&p).and_then(|b| {
                        parse_romraider_profile_xml(&b).map_err(|e| {
                            std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                        })
                    }) {
                        Ok(items) => {
                            let n = items.len();
                            self.logcfg.selected.clear();
                            for it in items {
                                self.logcfg.selected.insert(it.id, (it.units, it.sampgroup));
                            }
                            self.logcfg.note = format!(
                                "imported {n} selected parameter(s) from {}",
                                p.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("profile.xml")
                            );
                        }
                        Err(e) => {
                            self.logcfg.note = format!("profile import failed: {e}");
                        }
                    }
                }
            }
            if ui.button("Clear").clicked() {
                self.logcfg.selected.clear();
                self.logcfg.note = "cleared parameter selection".into();
            }
            let has_text = generated.as_ref().is_some_and(|g| !g.text.is_empty());
            if ui
                .add_enabled(has_text, egui::Button::new("Copy text"))
                .clicked()
            {
                if let Some(g) = generated.as_ref() {
                    ui.ctx().copy_text(g.text.clone());
                    self.logcfg.note = "copied logcfg.txt to clipboard".into();
                }
            }
            if ui
                .add_enabled(has_text, egui::Button::new("Save logcfg.txt…"))
                .clicked()
            {
                if let Some(g) = generated.as_ref() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_file_name("logcfg.txt")
                        .add_filter("OpenPort LogCfg", &["txt"])
                        .set_title("Save logcfg.txt to OpenPort 2.0 microSD root")
                        .save_file()
                    {
                        match std::fs::write(&p, &g.text) {
                            Ok(_) => {
                                self.logcfg.note = format!("saved {}", p.display());
                            }
                            Err(e) => {
                                self.logcfg.note = format!("save failed: {e}");
                            }
                        }
                    }
                }
            }
        });

        // ---- Status / warnings row ----
        ui.horizontal_wrapped(|ui| {
            if let Some(g) = generated.as_ref() {
                let count_color = if g.param_count > OP2_MAX_PARAMS {
                    theme::BAD
                } else {
                    theme::ACCENT
                };
                ui.colored_label(
                    count_color,
                    format!("{} / {} params", g.param_count, OP2_MAX_PARAMS),
                );
                if !g.warnings.is_empty() {
                    ui.separator();
                    ui.colored_label(theme::WARN, g.warnings.join(" · "));
                }
            }
            if !self.logcfg.note.is_empty() {
                ui.separator();
                ui.colored_label(theme::MUTED, &self.logcfg.note);
            }
        });
        ui.separator();

        let Some(def) = self.logcfg.def.clone() else {
            ui.colored_label(
                theme::MUTED,
                "Load a RomRaider logger definition XML (e.g. logger_STD_EN_v290.xml) to configure OpenPort 2.0 standalone logging.",
            );
            return;
        };

        // ---- Left pane: selectable parameter list ----
        let ecu_lower = self.logcfg.ecu_id.trim().to_ascii_lowercase();
        let filt = self.logcfg.filter.to_ascii_lowercase();
        egui::Panel::left("logcfg_params")
            .resizable(true)
            .default_size(400.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 165.0).max(100.0);
                    ui.add_sized(
                        [w, 20.0],
                        egui::TextEdit::singleline(&mut self.logcfg.filter)
                            .hint_text("filter parameters…"),
                    );
                    ui.checkbox(&mut self.logcfg.show_calc, "calc");
                    ui.checkbox(&mut self.logcfg.show_switches, "switches");
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for p in &def.params {
                            if p.depends && !self.logcfg.show_calc {
                                continue;
                            }
                            if !p.ecu_addresses.is_empty() {
                                if ecu_lower.is_empty()
                                    || !p
                                        .ecu_addresses
                                        .iter()
                                        .any(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower))
                                {
                                    continue;
                                }
                            }
                            if !filt.is_empty()
                                && !p.name.to_ascii_lowercase().contains(&filt)
                                && !p.id.to_ascii_lowercase().contains(&filt)
                            {
                                continue;
                            }
                            let mut checked = self.logcfg.selected.contains_key(&p.id);
                            ui.horizontal(|ui| {
                                let tag = if p.depends {
                                    " [calc]"
                                } else if !p.ecu_addresses.is_empty() {
                                    " [ECU]"
                                } else {
                                    ""
                                };
                                let label = format!("{} · {}{}", p.id, p.name, tag);
                                if ui.checkbox(&mut checked, label).changed() {
                                    if checked {
                                        let default_u =
                                            p.conversions.first().map(|c| c.units.clone());
                                        self.logcfg.selected.insert(p.id.clone(), (default_u, 0));
                                    } else {
                                        self.logcfg.selected.remove(&p.id);
                                    }
                                }
                                if let Some((chosen_u, grp)) = self.logcfg.selected.get_mut(&p.id) {
                                    if p.conversions.len() > 1 {
                                        let cur_u = chosen_u
                                            .as_deref()
                                            .unwrap_or(p.unit.as_str())
                                            .to_string();
                                        egui::ComboBox::from_id_salt(("lc_u", &p.id))
                                            .selected_text(&cur_u)
                                            .width(64.0)
                                            .show_ui(ui, |ui| {
                                                for c in &p.conversions {
                                                    if ui
                                                        .selectable_label(
                                                            cur_u == c.units,
                                                            &c.units,
                                                        )
                                                        .clicked()
                                                    {
                                                        *chosen_u = Some(c.units.clone());
                                                    }
                                                }
                                            });
                                    }
                                    egui::ComboBox::from_id_salt(("lc_g", &p.id))
                                        .selected_text(if *grp == 0 {
                                            "fast".to_string()
                                        } else {
                                            format!("g{grp}")
                                        })
                                        .width(50.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(grp, 0, "fast");
                                            for g in 1..=15u8 {
                                                ui.selectable_value(grp, g, format!("g{g}"));
                                            }
                                        });
                                }
                            });
                        }

                        if self.logcfg.show_switches {
                            for sw in &def.switches {
                                if !filt.is_empty()
                                    && !sw.name.to_ascii_lowercase().contains(&filt)
                                    && !sw.id.to_ascii_lowercase().contains(&filt)
                                {
                                    continue;
                                }
                                let mut checked = self.logcfg.selected.contains_key(&sw.id);
                                let label = format!("{} · {} [switch]", sw.id, sw.name);
                                if ui.checkbox(&mut checked, label).changed() {
                                    if checked {
                                        self.logcfg.selected.insert(sw.id.clone(), (None, 0));
                                    } else {
                                        self.logcfg.selected.remove(&sw.id);
                                    }
                                }
                            }
                        }
                    });
            });

        // ---- Right pane: live logcfg.txt preview ----
        ui.heading("logcfg.txt preview");
        let mut preview = generated.map(|g| g.text).unwrap_or_default();
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_sized(
                    ui.available_size(),
                    egui::TextEdit::multiline(&mut preview)
                        .font(egui::TextStyle::Monospace)
                        .interactive(false),
                );
            });
    }
}

enum EcuRamSync {
    /// Connected ECU's ROM ID does not match the ROM loaded in the editor
    /// (or the loaded ROM has no verifiable internal ID): no RAM-tuning
    /// checks were performed.
    RomMismatch,
    /// Connected ECU matches the open ROM, but dynamic RAM tuning was not verified.
    Unsupported,
    /// Connected ECU matches the open ROM and dynamic RAM tuning is enabled.
    Ready {
        in_ram: usize,
        running: usize,
    },
    Failed(String),
}

/// Verify that the connected ECU's ROM ID matches the ROM currently open in
/// the editor; if it does not, skip all RAM-tuning checks. If it matches,
/// probe whether MerpMod dynamic RAM tuning is enabled and register every
/// matching editable table currently in ECU RAM so the live-tune engine
/// adopts their RAM addresses, active flags, and live bytes.
fn enumerate_ecu_ramtune(s: &Session) -> Option<EcuRamSync> {
    let value = match registry::call(s, "ramtune_sync", &json!({}), "ui") {
        Ok(value) => value,
        Err(error) => return Some(EcuRamSync::Failed(error)),
    };
    match value["status"].as_str()? {
        "rom_mismatch" => Some(EcuRamSync::RomMismatch),
        "unsupported" => Some(EcuRamSync::Unsupported),
        "ready" => Some(EcuRamSync::Ready {
            in_ram: value["in_ram"].as_u64()? as usize,
            running: value["running"].as_u64()? as usize,
        }),
        _ => None,
    }
}

impl RtApp {
    /// one UI frame, factored out of eframe::App::ui so headless tests
    /// can drive the REAL tab code through a plain egui::Context
    pub fn draw_frame(&mut self, ui: &mut egui::Ui) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
        self.poll_ram_loading();
        self.sync_marker_vehicle();
        self.marker_keyboard(ui);

        // Detect ECU disconnect -> reconnect transitions when a ROM is
        // already open in the editor (manual Connect, MCP connect, or
        // worker auto-reconnect): verify the connected ECU matches the
        // loaded ROM and re-validate/enumerate dynamic RAM tuning.
        let epoch = {
            let st = self.session.worker.status.load();
            st.connected.then_some(st.connection_epoch)
        };
        if self.ram_connection_epoch != epoch {
            self.ram_loading.clear();
            self.grid_ram.clear();
            self.surfaces.clear();
            self.ram_sync_rx = None;
            self.ram_connection_epoch = epoch;
            self.workflow.reset_match();
            if epoch.is_some() && !self.workflow.awaiting_key_cycle() && !self.rom_loading && self.session.rom.lock().unwrap().is_some() {
                self.start_ram_sync();
            }
        }
        if let Some(rx) = self.ram_sync_rx.as_ref() {
            match rx.try_recv() {
                Ok(sync) => {
                    self.ram_sync_rx = None;
                    self.workflow.observe_sync(&sync, &self.session);
                    self.editor_note = match sync {
                        EcuRamSync::Failed(error) => format!("RAM sync failed: {error}"),
                        EcuRamSync::Ready { in_ram, running } if in_ram > 0 => {
                            format!("ECU connected · ECU RAM: {in_ram} in RAM ({running} running)")
                        }
                        EcuRamSync::Ready { .. } => "ECU connected · ECU RAM tuning ready".into(),
                        EcuRamSync::Unsupported => {
                            "ECU connected · ECU RAM-tune profile not verified".into()
                        }
                        EcuRamSync::RomMismatch => {
                            "ECU connected · connected ECU ROM does not match (RAM tuning skipped)"
                                .into()
                        }
                    };
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.ram_sync_rx = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
            }
        }

        // Wait for the exact take to flush, including markers after its last sample.
        if let Some((p, _)) = &self.pending_rec_file
            && let Some(result) = self.session.csv_write_result(p)
        {
            let (p, owner) = self.pending_rec_file.take().unwrap();
            match result {
                Ok(_) => self.file_recording(&p, owner),
                Err(err) => self.rec_note = format!("CSV write failed: {err}"),
            }
        }

        // background log-file parses that finished land here
        while let Ok(r) = self.log_rx.try_recv() {
            self.log_loading = false;
            match r {
                Ok(ld) => {
                    self.log_note = format!(
                        "{} · {} samples",
                        ld.path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        ld.times_ms.len()
                    );
                    if !ld.markers.is_empty() {
                        self.log_note
                            .push_str(&format!(" · {} markers", ld.markers.len()));
                    }
                    self.telem_scrub = 0.0;
                    self.log_activity.clear();
                    self.log_activity_sig = 0; // strip recomputes from the current selection
                    self.log_data = Some(ld);
                    self.telem_source_file = true;
                }
                Err(e) => self.log_note = format!("log load failed: {e}"),
            }
        }

        self.tuning_status(ui);
        egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        // AI chat lives in the always-visible left pane (agent stays
        // reachable from every tab); params moved into the Logger tab
        egui::Panel::left("ai")
            .resizable(true)
            .default_size(380.0)
            .show(ui, |ui| self.ai_tab(ui));
        if self.tab != Tab::Diagnostics {
            self.diagnostics.cancel_confirmation();
            self.active_dtcs.cancel_prompt();
        }
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Manager => {
                self.manager_tab(ui);
                self.session.set_dtc_vehicle(self.mgr_vehicle.as_deref());
            }
            Tab::Logger => self.logger_tab(ui),
            Tab::Telemetry => self.telemetry_tab(ui),
            Tab::Editor => self.editor_tab(ui),
            Tab::Diagnostics => {
                let epoch = self.session.set_dtc_vehicle(self.mgr_vehicle.as_deref());
                if self.active_dtcs.show_report(ui, epoch) {
                    self.diagnostics.cancel_confirmation();
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt("diagnostics_page")
                    .show(ui, |ui| {
                        self.flash_backup.show(ui, &self.session);
                        ui.separator();
                        self.active_dtcs
                            .show(ui, &self.session, epoch, &mut self.diagnostics);
                    });
            }
            Tab::LogCfg => self.logcfg_tab(ui),
        });
        crate::gauge_ui::poll_sound(&self.session);

        // Ctrl/Cmd+S saves the edited ROM from anywhere while a ROM is
        // open (map edits are otherwise persisted by the Save buttons)
        if self.session.rom.lock().unwrap().is_some()
            && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S))
        {
            self.save_rom_now(None);
        }

        // per-table map windows (SPEC §8 multi-viewport): rendered at the
        // root so they survive tab switches while the ROM is open
        if !self.open_maps.is_empty() && self.session.rom.lock().unwrap().is_some() {
            let ctx = ui.ctx().clone();
            let mut closed: Vec<usize> = Vec::new();
            for ti in self.open_maps.clone() {
                let Some(gd) = self.grid_snapshot(ti) else {
                    closed.push(ti);
                    continue;
                };
                let mut is_closed = false;
                let mut builder = egui::ViewportBuilder::default().with_title(format!(
                    "{} — RLiveTuner · {}",
                    gd.name,
                    build_stamp()
                ));
                // Only seed geometry when opening. Windows owns the size from
                // then on, including maximize, restore, and manual resizing.
                if !self.map_placement.contains_key(&ti) {
                    let size = fit_map_window(&ctx, &gd);
                    builder = builder.with_inner_size(size);
                    if let Some(pos) = crate::window_placement::initial_position(&ctx, size) {
                        builder = builder.with_position(pos);
                    }
                }
                ctx.show_viewport_immediate(
                    egui::ViewportId::from_hash_of(("mapwin", ti)),
                    builder,
                    |vctx, class| {
                        let placement = self.map_placement.entry(ti).or_default();
                        if class == egui::ViewportClass::Immediate {
                            placement.on_open(vctx);
                        }
                        egui::CentralPanel::default()
                            .frame(egui::Frame::new().fill(theme::BG).inner_margin(10.0))
                            .show(vctx, |ui| self.map_grid(ui, &gd));
                        if vctx.input(|i| i.viewport().close_requested()) {
                            is_closed = true;
                        }
                    },
                );
                if is_closed {
                    closed.push(ti);
                }
            }
            for ti in closed {
                self.open_maps.retain(|&t| t != ti);

                self.surfaces.remove(&ti);
                self.map_placement.remove(&ti);
            }
        }
    }
}
impl eframe::App for RtApp {
    fn on_exit(&mut self) {
        self.save_defs_if_changed();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.main_placement.on_open(ui.ctx());
        self.draw_frame(ui);
    }
}

// TextEdit owns cursor state, not the string. Keep only the active draft
// across redraws, and never carry it across a source/scale/value change.
fn map_field(
    ui: &mut Ui,
    id: egui::Id,
    value: &str,
    size: [f32; 2],
    style: impl FnOnce(egui::TextEdit<'_>) -> egui::TextEdit<'_>,
) -> (egui::Response, Option<String>) {
    let id = id.with(value);
    let frame = ui.ctx().cumulative_frame_nr();
    let mut text = ui
        .data_mut(|data| data.remove_temp::<(u64, String)>(id))
        .filter(|(last, _)| frame.saturating_sub(*last) <= 1)
        .map_or_else(|| value.to_owned(), |(_, draft)| draft);
    let edit = egui::TextEdit::singleline(&mut text)
        .id(id)
        .font(egui::TextStyle::Monospace)
        .align(egui::Align2::CENTER_CENTER);
    let response = ui.add_sized(size, style(edit));
    if response.gained_focus() && !response.changed() {
        let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::select_all_str(&text)));
        state.store(ui.ctx(), id);
    }
    if response.lost_focus() && text != value && !ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return (response, Some(text));
    }
    if response.has_focus() && text != value {
        ui.data_mut(|data| data.insert_temp(id, (frame, text)));
    }
    (response, None)
}

/// A user-selected path takes priority over the environment default.
pub fn default_defs_path(config: Option<&Value>) -> Option<String> {
    config
        .and_then(|c| c["editor"]["defs_path"].as_str())
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var("RLIVETUNER_DEFS").ok())
}

fn save_defs_path(path: &std::path::Path, selection: &str) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    let mut cfg: Value = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e),
    };
    let invalid = || Error::new(ErrorKind::InvalidData, "invalid editor configuration");
    let editor = cfg.as_object_mut().ok_or_else(invalid)?
        .entry("editor").or_insert_with(|| json!({}))
        .as_object_mut().ok_or_else(invalid)?;
    let selection = selection.trim();
    if selection.is_empty() {
        editor.remove("defs_path");
    } else {
        editor.insert("defs_path".into(), json!(selection));
    }
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(&cfg)?)?;
    std::fs::rename(temp, path)
}

/// owned snapshot of everything a map grid needs (see RtApp::grid_snapshot)
struct Grid {
    ti: usize,
    name: String,
    addr: String,
    /// 24-bit ECU flash address of the cell block (RAM-tune matching)
    ecu_addr: u32,
    sizex: usize,
    sizey: usize,
    scale_names: Vec<String>,
    units: String,
    x_label: String,
    y_label: String,
    x_name: String,
    y_name: String,
    x_eng: Vec<f64>,
    y_eng: Vec<f64>,
    x_txt: Vec<String>,
    y_txt: Vec<String>,
    cell_txt: Vec<String>,
    cell_eng: Vec<f64>,
    cell_edited: Vec<bool>,
    heat_min: f64,
    heat_max: f64,
    /// table is loaded in the ECU RAM live-tune window (has bytes)
    ram_avail: bool,
    /// this grid snapshot was built from the RAM staged copy
    from_ram: bool,
    /// ECU is currently executing this table from RAM
    ram_active: bool,
}

/// uniform cell size for one map grid: monospace glyph width times the
/// longest text present in the grid (data cells AND both axis headers)
/// plus padding — every cell (including X/Y headers) gets that same
/// width, so nothing like "-12.71" clips mid-glyph.
fn cell_metrics(ctx: &egui::Context, gd: &Grid) -> (f32, f32) {
    // egui 0.37: styles are per-theme on the Context (ctx.style() is gone)
    let fid = ctx.style_of(ctx.theme()).text_styles[&egui::TextStyle::Monospace].clone();
    let char_w = ctx.fonts_mut(|f| f.glyph_width(&fid, '0'));
    let line_h = ctx.fonts_mut(|f| f.row_height(&fid));
    // measure the ACTUAL rendered width of every text in this grid
    // (data cells AND both axis headers) instead of char-count x '0'
    // glyph width: '-', '.', digits etc. can render wider than '0' in
    // the mono face's metrics, which silently clipped the last glyph
    // of labels like "-12.76" when padding came from character counts.
    let mut char_cache: std::collections::HashMap<char, f32> = Default::default();
    let mut text_w = 6.0f32 * char_w; // never narrower than a bare "0.000"
    for t in gd
        .x_txt
        .iter()
        .chain(gd.y_txt.iter())
        .chain(gd.cell_txt.iter())
    {
        let w: f32 = t
            .chars()
            .map(|c| {
                *char_cache.entry(c).or_insert_with_key(|c| {
                    let c = *c;
                    ctx.fonts_mut(|f| f.glyph_width(&fid, c))
                })
            })
            .sum();
        text_w = text_w.max(w);
    }
    // +16: TextEdit frame margins + caret slot + centered-align slack —
    // 10 was leaving ~1px per side, so the final glyph of the widest
    // label sat exactly on the cell edge and lost its last column of
    // pixels. 16 keeps cells still compact but never clips.
    let cell_w = (text_w + 16.0).clamp(44.0, 150.0);
    let cell_h = (line_h + 4.0).max(18.0);
    (cell_w, cell_h)
}

/// ideal initial size for a pop-out map window (grid extent from the
/// measured cell metrics + estimated chrome; clamped to the monitor).
fn fit_map_window(ctx: &egui::Context, gd: &Grid) -> egui::Vec2 {
    let (cw, ch) = cell_metrics(ctx, gd);
    let grid_w = (gd.sizex + 1) as f32 * cw + gd.sizex as f32 * 2.0;
    let grid_h = (gd.sizey + 1) as f32 * ch + gd.sizey as f32 * 2.0;
    let monitor = crate::window_placement::available_inner(ctx);
    // margins + scrollbar + slack; eframe clamps to the monitor anyway,
    // so cap here and let the chrome math below see the REAL width
    let w = (grid_w + 96.0).max(640.0).min((monitor.x - 30.0).max(1.0));
    let inner_w = (w - 40.0).max(1.0);
    let toolbar_rows = (1150.0 / inner_w).ceil().max(1.0); // natural toolbar width
    let help_rows = (560.0 / inner_w).ceil().max(1.0); // "cells in eng units…" line
    let chrome = 30.0 // heading row
        + 22.0 // axis captions row
        + 16.0 * help_rows
        + 24.0 * toolbar_rows
        + 24.0 // selection/trace status + separators
        + 20.0 // panel margins
        + 12.0; // scrollbar allowance
    egui::vec2(
        w,
        (grid_h + chrome)
            .max(420.0)
            .min((monitor.y - 20.0).max(1.0)),
    )
}

/// tri-color heat: cold blue -> yellow -> hot red at full saturation
/// (min/max are the current view's); pair with heat_text() for contrast
/// bucketed activity overview of a whole log, one score in 0..=1
/// per strip column: the mean of per-parameter normalized |v|
/// across every logged column (each param min-max normalized over
/// the file, so quiet and loud signals both light up). Buckets
/// containing a knock EVENT are pinned to 1.0 so they always read
/// red — that is the point: zero in on pulls/knock at a glance.
/// Knock CORRECTION/ADVANCE params are normal signal, not events
/// (advance is nonzero in normal operation), so they contribute
/// to activity but never force red.
/// activity color ramp: deep blue (quiet) -> teal -> amber (busy).
/// never red -- red belongs to knock alone
fn scrub_tint(s: f32) -> Color32 {
    let (a, b, f) = if s < 0.5 {
        ([0x2cu8, 0x6b, 0xb0], [0x3c, 0xb4, 0xa0], (s * 2.0))
    } else {
        ([0x3cu8, 0xb4, 0xa0], [0xdb, 0xb5, 0x3a], (s - 0.5) * 2.0)
    };
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f) as u8;
    Color32::from_rgb(m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]))
}

/// one scrub-strip column: 0..1 contrast-normalized activity plus the
/// knock-event flag (knock is the ONLY thing that paints red)
#[derive(Clone, Copy, Default, PartialEq)]
pub struct ActivityBucket {
    pub score: f32,
    pub knock: bool,
}

pub fn log_activity_overview(
    ld: &LogData,
    buckets: usize,
    include: Option<&std::collections::HashSet<String>>,
) -> Vec<ActivityBucket> {
    let mut raw = vec![0f64; buckets];
    let mut seen = vec![false; buckets];
    let mut knock_hit = vec![false; buckets];
    let empty = || (0..buckets).map(|_| ActivityBucket::default()).collect();
    if ld.times_ms.is_empty() || buckets == 0 {
        return empty();
    }
    let t_lo = ld.times_ms[0];
    let t_hi = ld.times_ms[ld.times_ms.len() - 1];
    let span = (t_hi - t_lo).max(1.0);
    let bucket_of = |t: f64| -> usize {
        (((t - t_lo) / span) * buckets as f64).clamp(0.0, (buckets - 1) as f64) as usize
    };
    let is_knock_event = |name: &str| -> bool {
        let n = name.to_lowercase();
        n.contains("knock") && !n.contains("correction") && !n.contains("advance")
    };
    // "activity" = how much each parameter MOVED in this bucket, as a
    // fraction of its own full-log swing. Steady signals (cruise RPM,
    // coolant) contribute ~0; pulls, tip-ins, gear snaps and throttle
    // stabs light up. Mean |value| would just report "engine on".
    let mut bmin = vec![0f64; buckets];
    let mut bmax = vec![0f64; buckets];
    for (ci, col) in ld.columns.iter().enumerate() {
        let (vmin, vmax) = col
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |mut a, &v| {
                if v.is_finite() {
                    a.0 = a.0.min(v);
                    a.1 = a.1.max(v);
                }
                a
            });
        if !vmin.is_finite() || vmax - vmin < 1e-12 {
            continue; // constant column carries no signal
        }
        let range = vmax - vmin;
        if let Some(inc) = include {
            match ld.names.get(ci) {
                Some(n) if inc.contains(n) => {}
                _ => continue, // not graphed in the telemetry tab: ignore
            }
        }
        let knock = ld.names.get(ci).map(|n| is_knock_event(n)).unwrap_or(false);
        bmin.fill(f64::INFINITY);
        bmax.fill(f64::NEG_INFINITY);
        for (j, &t) in ld.times_ms.iter().enumerate() {
            let v = match col.get(j).copied() {
                Some(v) if v.is_finite() => v,
                _ => continue,
            };
            let b = bucket_of(t);
            if knock {
                // Subaru knock sensor raw: -1 is the NO-EVENT sentinel
                // and 0 is equally quiescent. Only values past the
                // sentinel (retard magnitude, e.g. -8) are real hits --
                // abs()>0 flagged every sample and painted the strip
                // solid red on any car logging its knock columns.
                if v < -1.0 {
                    knock_hit[b] = true; // knock event: always red
                }
                continue;
            }
            if v < bmin[b] {
                bmin[b] = v;
            }
            if v > bmax[b] {
                bmax[b] = v;
            }
            seen[b] = true;
        }
        for b in 0..buckets {
            if bmin[b].is_finite() {
                raw[b] += (bmax[b] - bmin[b]) / range;
            }
        }
    }
    // contrast normalization against THIS log's own baseline: hundreds
    // of columns all wiggle a little, so absolute scores saturate.
    // p60 -> black, p95 -> brightest. A perfectly uniform log has no
    // standout moments and reads as one quiet neutral band instead of
    // a wall of red.
    let mut sorted: Vec<f64> = raw
        .iter()
        .enumerate()
        .filter(|(b, _)| seen[*b])
        .map(|(_, s)| *s)
        .collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |q: f64| -> f64 {
        if sorted.is_empty() {
            0.0
        } else {
            let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
            sorted[i]
        }
    };
    // p10/p99 (not p60/p95): sparse single-column events still reach
    // full brightness because a handful of hot buckets never move p99
    let (lo, hi) = (pct(0.10), pct(0.99));
    let flat = hi - lo < 1e-9;
    (0..buckets)
        .map(|b| {
            if knock_hit[b] {
                ActivityBucket {
                    score: 1.0,
                    knock: true,
                }
            } else if !seen[b] {
                ActivityBucket::default()
            } else if flat {
                // uniform activity everywhere: nothing stands out
                ActivityBucket {
                    score: 0.4,
                    knock: false,
                }
            } else {
                ActivityBucket {
                    score: (((raw[b] - lo) / (hi - lo)).clamp(0.0, 1.0)) as f32,
                    knock: false,
                }
            }
        })
        .collect()
}

fn heat_tint(t: f64) -> Color32 {
    let (a, b, f) = if t < 0.5 {
        ([0x2cu8, 0x6b, 0xb0], [0xdb, 0xb5, 0x3a], (t * 2.0) as f32)
    } else {
        (
            [0xdbu8, 0xb5, 0x3a],
            [0xd6, 0x53, 0x3f],
            ((t - 0.5) * 2.0) as f32,
        )
    };
    let lerp = |x: u8, y: u8| (x as f32 * (1.0 - f) + y as f32 * f) as u8;
    Color32::from_rgb(lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2]))
}

/// readable text color over a heat fill: dark on bright, light on dark
fn heat_text(fill: Color32) -> Color32 {
    let (r, g, b, _) = fill.to_tuple();
    let lum = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0;
    if lum > 0.55 {
        Color32::from_rgb(0x14, 0x14, 0x14)
    } else {
        Color32::from_rgb(0xF2, 0xF2, 0xF2)
    }
}

// ---- helpers -------------------------------------------------------------

/// epoch seconds -> local "YYYY-MM-DD HH:MM" for store listing rows
fn fmt_time(secs: i64) -> String {
    chrono::DateTime::<chrono::Local>::from(
        chrono::DateTime::from_timestamp_secs(secs).unwrap_or_else(chrono::Utc::now),
    )
    .format("%Y-%m-%d %H:%M")
    .to_string()
}

/// byte count for store rows (ROM/log file sizes)
fn fmt_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / (KB * KB))
    }
}

/// mtime of our own exe, formatted — embedded in window titles so a stale
/// instance (old build left open) is obvious at a glance instead of
/// looking like a rendering bug
pub fn build_stamp() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("build %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "build ?".into())
}

fn fmt(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.2}")
    } else {
        "—".into()
    }
}

fn border(painter: &egui::Painter, rect: Rect) {
    let s = Stroke::new(1.0, Color32::from_rgb(0x3F, 0x3F, 0x46));
    for [a, b] in [
        [rect.left_top(), rect.right_top()],
        [rect.right_top(), rect.right_bottom()],
        [rect.right_bottom(), rect.left_bottom()],
        [rect.left_bottom(), rect.left_top()],
    ] {
        painter.line_segment([a, b], s);
    }
}
