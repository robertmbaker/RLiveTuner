//! eframe application: VSCode-style dark single window with an
//! activity rail, param sidebar, tabbed central area and a status
//! bar (SPEC.md §8). The UI thread only ever reads ArcSwap snapshots
//! and drains bounded history — it can never slow the bus.

use std::path::PathBuf;
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{RichText, Sense, Ui};
use serde_json::{Value, json};

use rt_agent::provider::Provider;
use rt_agent::registry;
use rt_comms::worker::{LogData, WorkerCommand};
use rt_core::tunestore::{LogProfile, Store};

use self::editor_ui::EcuRamSync;
use self::logcfg_ui::LogCfgState;
use self::manager_ui::VehicleDraft;
use self::map_grid_ui::fit_map_window;
use crate::session::Session;
use crate::theme;

pub use self::editor_ui::default_defs_path;
pub use self::manager_ui::file_take;
pub use self::telemetry_ui::{ActivityBucket, log_activity_overview};

#[path = "active_dtc_ui.rs"]
mod active_dtc_ui;
#[path = "agent_ui.rs"]
mod agent_ui;
#[path = "diagnostics_ui.rs"]
mod diagnostics_ui;
#[cfg(test)]
#[path = "diagnostics_ui_e2e.rs"]
mod diagnostics_ui_e2e;
#[path = "editor_ui.rs"]
mod editor_ui;
#[path = "flash_backup_ui.rs"]
mod flash_backup_ui;
#[path = "logcfg_ui.rs"]
mod logcfg_ui;
#[path = "logger_ui.rs"]
mod logger_ui;
#[path = "manager_ui.rs"]
mod manager_ui;
#[cfg(test)]
#[path = "map_edit_e2e.rs"]
mod map_edit_e2e;
#[path = "map_grid_ui.rs"]
mod map_grid_ui;
#[path = "map_surface.rs"]
mod map_surface;
#[path = "marker_ui.rs"]
mod marker_ui;
#[cfg(test)]
#[path = "marker_ui_e2e.rs"]
mod marker_ui_e2e;
#[path = "patching_ui.rs"]
mod patching_ui;
#[path = "profile_ui.rs"]
mod profile_ui;
#[path = "rom_compare_ui.rs"]
mod rom_compare_ui;
#[path = "telemetry_ui.rs"]
pub(crate) mod telemetry_ui;
#[path = "tune_assist_ui.rs"]
mod tune_assist_ui;
#[path = "tuning_workflow.rs"]
mod tuning_workflow;
#[path = "vehicle_ui.rs"]
mod vehicle_ui;
#[cfg(test)]
#[path = "vehicle_ui_e2e.rs"]
mod vehicle_ui_e2e;
#[path = "wideband_ui.rs"]
mod wideband_ui;
#[cfg(test)]
#[path = "wideband_ui_e2e.rs"]
mod wideband_ui_e2e;

#[derive(PartialEq, Clone, Copy)]
pub enum Tab {
    Manager,
    Logger,
    Telemetry,
    Editor,
    Patching,
    Diagnostics,
    LogCfg,
}

pub struct RtApp {
    session: Arc<Session>,
    tab: Tab,
    gauges: crate::gauge_ui::GaugeUi,
    pub(crate) telem: telemetry_ui::Telemetry,
    pub(crate) log_data: Option<LogData>,
    log_comparison: crate::log_compare_ui::LogComparison,
    log_loading: bool,
    log_note: String,
    log_tx: Sender<Result<LogData, String>>,
    log_rx: Receiver<Result<LogData, String>>,
    // named logging profiles (Logger tab)
    profiles: Vec<LogProfile>,
    /// name of the picked profile
    prof_pick: Option<String>,
    /// profile load running in the background
    prof_rx: Option<Receiver<Result<Value, String>>>,
    prof_name: String,
    prof_note: String,
    ai_task: String,
    prof_msg: String,
    /// local mirror of the worker's logging selection, and the worker state
    /// it was last copied from
    enabled: Vec<bool>,
    enabled_seen: Vec<bool>,
    push_draft: crate::dynamic_push_v2_ui::PushDraft,
    parameter_filter: String,
    show_all_channels: bool,
    /// Logger shows its Setup view instead of the gauges
    logger_setup: bool,
    assist: tune_assist_ui::AssistUi,
    // editor tab
    pub rom_path_text: String,
    pub defs_path_text: String,
    defs_dirty: bool,
    editor_note: String,
    rom_compare: rom_compare_ui::ComparePanel,
    patching: patching_ui::PatchingPanel,
    diagnostics: diagnostics_ui::DiagnosticsPanel,
    flash_backup: flash_backup_ui::FlashBackupPanel,
    workflow: tuning_workflow::Workflow,
    active_dtcs: active_dtc_ui::ActiveDtcPanel,
    table_filter: String,
    table_scope: editor_ui::TableScope,
    editor_category: Option<String>,
    editor_files_open: bool,
    pub table_sel: Option<usize>,
    /// Scale selection per table window.
    scale_sel: std::collections::HashMap<usize, usize>,
    /// per-table grid data source: false = ROM image, true = live ECU RAM
    grid_ram: std::collections::HashMap<usize, bool>,
    surfaces: std::collections::HashMap<usize, map_surface::View>,
    /// tables currently loading into ECU RAM (keyed by 24-bit ECU table addr,
    /// with the table index to switch to RAM view when it arrives):
    /// holds the FIFO barrier receiver queued right after RamTuneAllocate so
    /// the spinner clears as soon as the worker finishes (success or error)
    ram_loading: std::collections::HashMap<
        u32,
        (
            usize,
            std::sync::mpsc::Receiver<rt_core::snapshot::RamTuneSnapshot>,
        ),
    >,
    /// Detect reconnects and adapter swaps even if no disconnected frame is drawn.
    ram_connection_epoch: Option<u64>,
    /// background ECU ROM-match + RAM-tune enumeration triggered on reconnect
    ram_sync_rx: Option<Receiver<EcuRamSync>>,
    /// cell selection per table: (y0, x0, y1, x1) inclusive, normalized
    sel: std::collections::HashMap<usize, (usize, usize, usize, usize)>,
    /// anchor for shift-extend selection
    sel_anchor: std::collections::HashMap<usize, (usize, usize)>,
    /// toolbar operation (set / add / multiply) and its operand
    op: &'static str,
    op_value: String,
    /// map tracing: follow the live cell under the current RPM/load cursor
    tracing: bool,
    /// -/+ and trace step per (table, scale): engineering units or "Finest"
    edit_step: std::collections::HashMap<(usize, usize), String>,
    /// live map-tracing cursor (row, column) per table; no entry while its
    /// axes have no current reading
    trace_cells: std::collections::HashMap<usize, (usize, usize)>,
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
    mgr_list: vehicle_ui::VehicleList,
    mgr_view: vehicle_ui::VehicleView,
    /// open row editor for a tune or log
    mgr_edit: Option<vehicle_ui::RowEdit>,
    mgr_vehicle: Option<String>,
    mgr_vehicle_name: String,
    mgr_saved_vin: String,
    mgr_draft: VehicleDraft,
    /// the saved details that the draft was last brought up to date with
    mgr_draft_base: VehicleDraft,
    mgr_new_open: bool,
    mgr_new: VehicleDraft,
    /// the file being recorded, whoever started it
    live_rec: Option<PathBuf>,
    marker: marker_ui::MarkerUi,
    wideband: wideband_ui::Panel,
    /// where the last recording is now, once it ended; see `rec_file`
    rec_shown: Option<PathBuf>,
    /// short feedback next to REC after filing ("filed…" / "not filed: …")
    rec_note: String,
    /// id awaiting a second click to confirm deletion
    mgr_confirm: Option<String>,
    // AI chat
    ai_open: bool,
    /// settings file; `None` in tests, which must not change the user's
    config_path: Option<PathBuf>,
    chat_input: String,
    chat_msgs: Vec<Value>,
    chat_busy: bool,
    chat_rx: Receiver<Result<String, String>>,
    provider: Option<Provider>,
    // OpenPort 2.0 standalone SD logcfg.txt generator tab
    logcfg: LogCfgState,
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
        // Unit tests must never open the developer's own vehicle archive,
        let cfg = if cfg!(test) {
            // and each of them gets an archive of its own.
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = format!("rlt-test-archive-{}-{n}", std::process::id());
            Some(json!({"manager": {"root": std::env::temp_dir().join(root)}}))
        } else {
            rt_agent::hub::config()
        };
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
            .map(|v| vehicle_ui::vehicle_name(&v))
            .unwrap_or_default();
        let tab = match start_tab {
            "manager" | "vehicles" | "vehicle" => Tab::Manager,
            "editor" => Tab::Editor,
            "logger" => Tab::Logger,
            "telemetry" => Tab::Telemetry,
            "patching" => Tab::Patching,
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
            telem: Default::default(),
            log_data: None,
            log_comparison: Default::default(),
            log_loading: false,
            log_note: String::new(),
            log_tx,
            log_rx,
            profiles: Vec::new(),
            prof_pick: None,
            prof_rx: None,
            prof_name: String::new(),
            prof_note: String::new(),
            ai_task: String::new(),
            prof_msg: String::new(),
            enabled: vec![false; ncols],
            enabled_seen: Vec::new(),
            push_draft: Default::default(),
            parameter_filter: String::new(),
            show_all_channels: true,
            logger_setup: false,
            assist: Default::default(),
            rom_path_text: String::new(),
            defs_path_text: {
                let path = default_defs_path(cfg.as_ref());
                rt_core::flash_method::use_definitions(path.as_ref().map(Into::into));
                path.unwrap_or_default()
            },
            defs_dirty: false,
            editor_note: "open a ROM image (.hex/.bin) and its MeRp/RomRaider defs (a defs repo folder or a single XML)".into(),
            rom_compare: Default::default(),
            patching: Default::default(),
            diagnostics: Default::default(),
            flash_backup: Default::default(),
            workflow: Default::default(),
            active_dtcs: Default::default(),
            table_filter: String::new(),
            table_scope: Default::default(),
            editor_category: None,
            editor_files_open: false,
            table_sel: None,
            scale_sel: Default::default(),
            grid_ram: Default::default(),
            surfaces: Default::default(),
            ram_loading: Default::default(),
            ram_connection_epoch,
            ram_sync_rx: None,
            sel: Default::default(),
            sel_anchor: Default::default(),
            op: "set",
            op_value: String::new(),
            tracing: false,
            edit_step: Default::default(),
            trace_cells: Default::default(),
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
            mgr_list: Default::default(),
            mgr_view: Default::default(),
            mgr_edit: None,
            mgr_vehicle,
            mgr_vehicle_name,
            mgr_saved_vin: mgr_draft.vin.clone(),
            mgr_draft_base: mgr_draft.clone(),
            mgr_draft,
            mgr_new_open: false,
            mgr_new: VehicleDraft::default(),
            live_rec: None,
            marker: Default::default(),
            wideband: Default::default(),
            rec_shown: None,
            rec_note: String::new(),
            mgr_confirm: None,
            ai_open: true,
            config_path: None,
            chat_input: String::new(),
            chat_msgs: Vec::new(),
            chat_busy: false,
            chat_rx: unbounded().1,
            provider,
            logcfg,
        }
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            self.ai_toggle(ui);
            ui.separator();
            for (t, label) in [
                (Tab::Manager, "Vehicles"),
                (Tab::Logger, "Logger"),
                (Tab::Telemetry, "Telemetry"),
                (Tab::Editor, "Editor"),
                (Tab::Diagnostics, "Diagnostics"),
                (Tab::LogCfg, "SD LogCfg"),
                (Tab::Patching, "Patching"),
            ] {
                let hover = match t {
                    Tab::Manager => "ROM / tune manager: vehicles, revisions, logs".to_string(),
                    Tab::Patching => "Apply or remove MerpMod patches".to_string(),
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

    fn status_bar(&mut self, ui: &mut Ui) {
        // The buttons take their room first, so nothing can cover them.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            self.status_controls(ui);
            ui.separator();
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt("status_info")
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| ui.horizontal(|ui| self.status_info(ui)));
            });
        });
    }

    fn status_info(&mut self, ui: &mut Ui) {
        let st = self.session.worker.status.load_full();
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
        let adapter_shown = if st.interface.is_empty() {
            "no adapter"
        } else {
            &st.interface
        };
        ui.label(format!("{} · {}", adapter_shown, st.protocol));
        ui.label(format!("[{}]", st.state));
        if !st.ecu_id.is_empty() {
            ui.label(format!("ECU {}", st.ecu_id));
        }
        if let Some(rs) = self.session.rom.lock().unwrap().as_ref() {
            let edits = match (rs.doc.edited.len(), rs.doc.unsaved()) {
                (0, false) => String::new(),
                (n, false) => format!(" ({n} edited)"),
                (n, true) => format!(" ({n} edited, unsaved)"),
            };
            ui.label(format!(
                "ROM {}{edits}",
                rs.store.roms[rs.rom_def_idx].xmlid
            ));
        }
        // open vehicle context (manager tab) — every tune/log filed
        // from here belongs to this vehicle (SPEC.md §8.1)
        if self.mgr_vehicle.is_some() && st.vin_conflict(&self.mgr_saved_vin) {
            if ui
                .button(egui::RichText::new("VIN mismatch - check Vehicles").color(theme::BAD))
                .clicked()
            {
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
            ui.label(format!(
                "{:.1}/{} Hz",
                st.actual_sample_hz, st.target_sample_hz
            ));
        }
        if crate::dynamic_push_v2_ui::available(&st)
            && st.running
            && st.dynamic_push_v2.active
            && st.push_hz > 0.0
        {
            ui.colored_label(theme::GOOD, format!("Push v2 {:.0} Hz", st.push_hz))
                .on_hover_text("Decoded v2 sample frames per second, not per-channel sample rate");
        }
        ui.label(format!("samples {}", st.total_samples));
        if st.dropped_samples > 0 {
            ui.colored_label(theme::WARN, format!("drops {}", st.dropped_samples));
        }
        if let Some(error) = &st.last_poll_error {
            ui.colored_label(
                theme::BAD,
                format!(
                    "A8 poll: {} errors · {} timeouts",
                    st.write_errors, st.poll_timeouts
                ),
            )
            .on_hover_text(format!(
                "Last failure: {error}\nCurrent A8 plan: {} addresses",
                st.poll_addresses
            ));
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
        let mcp = self
            .session
            .mcp_port
            .load(std::sync::atomic::Ordering::Relaxed);
        ui.colored_label(theme::MUTED, format!("MCP:{mcp}"));
    }

    /// Laid out from the right edge inward.
    fn status_controls(&mut self, ui: &mut Ui) {
        let st = self.session.worker.status.load_full();
        let was_unlocked = st.security_unlocked;
        let rec = self.session.recording();
        let csv = self.rec_file();
        self.record_button(ui);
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
                && let Some(dir) = csv.parent()
            {
                #[cfg(windows)]
                std::process::Command::new("explorer").arg(dir).spawn().ok();
                #[cfg(not(windows))]
                std::process::Command::new("xdg-open").arg(dir).spawn().ok();
            }
            ui.separator();
        }
        ui.separator();
        self.run_button(ui);
        if ui
            .selectable_label(
                st.security_unlocked,
                if st.security_unlocked {
                    "🔓 27"
                } else {
                    "🔒 27"
                },
            )
            .on_hover_text("request security access (service 0x27)")
            .clicked()
            && !was_unlocked
        {
            self.session.command(WorkerCommand::Unlock);
        }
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
                "attach the selected adapter and open the ECU link \
                     (only one adapter can be connected at a time; \
                     connecting while one is live swaps it out)"
                    .to_string()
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
                Ok(_) => {
                    if attached {
                        self.ram_loading.clear();
                        self.grid_ram.clear();
                        self.surfaces.clear();
                        self.ram_sync_rx = None;
                        self.adapter_note = "disconnected".to_string();
                    } else {
                        // The status bar already names the adapter.
                        self.adapter_note.clear();
                    }
                }
                Err(e) => self.adapter_note = format!("{tool} failed: {e}"),
            }
        }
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
    }

    fn run_button(&self, ui: &mut Ui) {
        let status = self.session.worker.status.load();
        let running = status.running;
        let (button, command) = if running {
            (egui::Button::new("Stop"), WorkerCommand::Stop)
        } else {
            (theme::primary_button("Start"), WorkerCommand::Start)
        };
        // polling would lose the link that a retry or a restore needs
        let can_start = running || !status.write_unfinished;
        let button = ui.add_enabled(can_start, button).on_disabled_hover_text(
            "A flash write did not finish. Retry it or restore the backup first. Do not power-cycle the ECU.",
        );
        if button.clicked() {
            self.session.command(command);
        }
    }

    /// The file shown next to the record button and opened by the folder
    /// button: the one being recorded, or where the last one went.
    fn rec_file(&self) -> PathBuf {
        let ended = self.rec_shown.clone().filter(|_| !self.session.recording());
        ended.unwrap_or_else(|| self.session.csv_path())
    }

    fn record_button(&mut self, ui: &mut Ui) {
        let rec = self.session.recording();
        let (text, color) = if rec {
            ("● Stop recording", theme::BAD)
        } else {
            ("● Record", theme::FG)
        };
        let csv = self.rec_file();
        if !ui
            .button(RichText::new(text).color(color))
            .on_hover_text(if csv.as_os_str().is_empty() {
                "Record the running log to a CSV file".to_string()
            } else {
                // the file is easy to lose track of otherwise
                format!("CSV log:\n{}", csv.display())
            })
            .clicked()
        {
            return;
        }
        if let Err(e) = self.session.set_recording(!rec) {
            self.rec_note = format!("not recording: {e}");
        }
        // poll_files follows a recording that starts or ends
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

        self.poll_ram_connection();
        self.poll_files();

        self.poll_assist();
        self.tuning_status(ui);
        egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        self.trial_banner(ui);
        // AI chat lives in the left pane, reachable from every tab. The
        // toggle in the tab bar hides it and shows waiting requests.
        self.poll_chat();
        if self.ai_open {
            egui::Panel::left("ai")
                .resizable(true)
                .default_size(380.0)
                .show(ui, |ui| self.ai_tab(ui));
        }
        if self.tab != Tab::Diagnostics {
            self.diagnostics.cancel_confirmation();
            self.active_dtcs.cancel_prompt();
        }
        let mut frame = egui::Frame::central_panel(ui.style());
        if !matches!(self.tab, Tab::Editor | Tab::Patching | Tab::LogCfg) {
            // These tabs are made of panels with margins of their own.
            frame = frame.inner_margin(0.0);
        }
        egui::CentralPanel::default()
            .frame(frame)
            .show(ui, |ui| match self.tab {
                Tab::Manager => {
                    self.manager_tab(ui);
                    self.session.set_dtc_vehicle(self.mgr_vehicle.as_deref());
                }
                Tab::Logger => self.logger_tab(ui),
                Tab::Telemetry => self.telemetry_tab(ui),
                Tab::Editor => self.editor_tab(ui),
                Tab::Patching => self.patching_tab(ui),
                Tab::Diagnostics => {
                    let epoch = self.session.set_dtc_vehicle(self.mgr_vehicle.as_deref());
                    self.active_dtcs
                        .show(ui, &self.session, epoch, &mut self.diagnostics);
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

        self.map_windows(ui);
        self.draw_rom_compare(ui.ctx());
    }

    /// Follow the link: re-match the open ROM whenever a new ECU connects.
    fn poll_ram_connection(&mut self) {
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
            if epoch.is_some()
                && !self.workflow.awaiting_key_cycle()
                && !self.rom_loading
                && self.session.rom.lock().unwrap().is_some()
            {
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
                        EcuRamSync::OtherRevision => {
                            "ECU connected · the ECU has another revision of this ROM (RAM tuning off)"
                                .into()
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
    }

    /// Collect finished recordings and background log parses.
    fn poll_files(&mut self) {
        let live = self.session.recording().then(|| self.session.csv_path());
        if live.is_some() && live != self.live_rec {
            self.rec_shown = None;
            self.rec_note.clear();
        }
        self.live_rec = live;
        // Recordings that ended, here or by an agent. Their files are complete,
        // including markers after the last sample.
        while let Some(take) = self.session.next_ended_take() {
            match take.result {
                Ok(done) => {
                    self.file_recording(&take.path, take.owner);
                    if done.dropped > 0 {
                        let lost = format!("{} samples lost, disk too slow", done.dropped);
                        self.rec_note = if self.rec_note.is_empty() {
                            lost
                        } else {
                            format!("{} \u{b7} {lost}", self.rec_note)
                        };
                    }
                }
                Err(err) => {
                    self.rec_note = format!("recording stopped, CSV write failed: {err}");
                }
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
                    self.telem.open_file(&ld);
                    self.log_data = Some(ld);
                }
                Err(e) => self.log_note = format!("log load failed: {e}"),
            }
        }
    }

    fn map_windows(&mut self, ui: &egui::Ui) {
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
        // Pending approvals and trials must settle even if a chat or MCP
        // task still owns the session after the last window closes.
        self.session.worker.trial_control.set_read_only(true);
        if self.session.worker.trial.load().busy() {
            let (reply, rx) = std::sync::mpsc::channel();
            self.session.command(WorkerCommand::Stop);
            self.session
                .command(WorkerCommand::RamTuneBarrier { reply });
            let _ = rx.recv_timeout(std::time::Duration::from_secs(15));
        }
        self.save_defs_if_changed();
        // Background work may still hold the session, so do not rely on its drop.
        self.session.finish_recording();
        // The file is complete now, so it can go to its vehicle.
        self.poll_files();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.main_placement.on_open(ui.ctx());
        self.draw_frame(ui);
    }
}

// ---- helpers -------------------------------------------------------------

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

pub(crate) fn fmt(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.2}")
    } else {
        "—".into()
    }
}
