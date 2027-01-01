//! Editor tab: opening ROMs and definitions, the table list, and matching the
//! open ROM to the connected ECU.

use std::path::Path;
use std::sync::Arc;

use crossbeam_channel::unbounded;
use egui::{Color32, RichText, Ui};
use serde_json::{Value, json};

use rt_agent::hub::RomState;
use rt_agent::registry::{self, RomCheck};
use rt_core::maps::{RomDoc, TableDef};
use rt_core::snapshot::{RamTableStatus, RamTuneSnapshot};

use super::RtApp;
use crate::session::Session;
use crate::theme;

pub(super) enum EcuRamSync {
    /// Connected ECU's ROM ID does not match the ROM loaded in the editor
    /// (or the loaded ROM has no verifiable internal ID): no RAM-tuning
    /// checks were performed.
    RomMismatch,
    /// The IDs match, but the ECU's checksum is that of another revision: no
    /// RAM tuning. The open ROM can still be written to the ECU.
    OtherRevision,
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
pub(super) fn enumerate_ecu_ramtune(s: &Session) -> Option<EcuRamSync> {
    let value = match registry::call(s, "ramtune_sync", &json!({}), "ui") {
        Ok(value) => value,
        Err(error) => return Some(EcuRamSync::Failed(error)),
    };
    match value["status"].as_str()? {
        "rom_mismatch" => Some(EcuRamSync::RomMismatch),
        "revision_mismatch" => Some(EcuRamSync::OtherRevision),
        "unsupported" => Some(EcuRamSync::Unsupported),
        "ready" => Some(EcuRamSync::Ready {
            in_ram: value["in_ram"].as_u64()? as usize,
            running: value["running"].as_u64()? as usize,
        }),
        _ => None,
    }
}

/// A user-selected path takes priority over the environment default.
pub fn default_defs_path(config: Option<&Value>) -> Option<String> {
    config
        .and_then(|c| c["editor"]["defs_path"].as_str())
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var("RLIVETUNER_DEFS").ok())
}

pub(super) fn save_defs_path(path: &std::path::Path, selection: &str) -> std::io::Result<()> {
    let selection = selection.trim();
    let value = (!selection.is_empty()).then(|| json!(selection));
    save_setting(path, "editor", "defs_path", value)
}

/// Set (or with `None` remove) one `config.json` value, keeping the rest.
pub(super) fn save_setting(
    path: &std::path::Path,
    block: &str,
    key: &str,
    value: Option<Value>,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    let mut cfg: Value = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e),
    };
    let invalid = || Error::new(ErrorKind::InvalidData, "invalid configuration");
    let settings = cfg
        .as_object_mut()
        .ok_or_else(invalid)?
        .entry(block)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid)?;
    match value {
        Some(value) => settings.insert(key.into(), value),
        None => settings.remove(key),
    };
    rt_core::fsutil::write_json_atomic(path, &cfg)
}

impl RtApp {
    /// write the edited ROM model to disk (original path unless one is
    /// given); result lands in editor_note
    pub(super) fn save_rom_now(&mut self, path: Option<String>) {
        let backup = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|rs| rs.doc.path.clone())
            .filter(|p| {
                p.to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".ecu-flash.bin")
            });
        let path = if path.is_none()
            && let Some(source) = backup
        {
            let Some(new_path) = rfd::FileDialog::new()
                .set_directory(source.parent().unwrap_or(Path::new(".")))
                .set_file_name("tuned.bin")
                .set_title("Save a tuned copy and keep the ECU backup")
                .save_file()
            else {
                return;
            };
            Some(new_path.display().to_string())
        } else {
            path
        };
        let args = match path {
            Some(p) => json!({"path": p}),
            None => json!({}),
        };
        match registry::call(&self.session, "save_rom", &args, "ui") {
            Ok(v) => {
                self.editor_note = format!("saved {}", v["saved"].as_str().unwrap_or("?"));
                if v["vehicle_copy"].is_string() {
                    self.editor_note
                        .push_str(". A copy is with the open vehicle, under Tunes");
                    if let Some(id) = v["vehicle_rom_id_set"].as_str() {
                        self.editor_note
                            .push_str(&format!(". ROM ID {id} saved for this vehicle"));
                    }
                } else if let Some(e) = v["vehicle_copy_error"].as_str() {
                    self.editor_note
                        .push_str(&format!(". No copy kept with the open vehicle: {e}"));
                }
            }
            Err(e) => self.editor_note = format!("save failed: {e}"),
        }
    }

    /// Remember the definitions folder for the next launch.
    pub(super) fn save_defs_if_changed(&mut self) {
        if !std::mem::take(&mut self.defs_dirty) {
            return;
        }
        let defs = self.defs_path_text.trim();
        rt_core::flash_method::use_definitions((!defs.is_empty()).then(|| defs.into()));
        if let Some(path) = &self.config_path
            && let Err(e) = save_defs_path(path, &self.defs_path_text)
        {
            self.editor_note = format!("Could not remember definitions: {e}");
            log::warn!("{}", self.editor_note);
        }
    }

    /// kick off the background open_rom call for the current path fields
    pub fn open_rom_now(&mut self) {
        if self.may_drop_rom_edits() {
            self.open_editor_rom(!self.workflow.awaiting_key_cycle());
        }
    }

    /// True when the open ROM can be replaced or closed: every edit is in a
    /// file, or the user agrees to lose them.
    pub(super) fn may_drop_rom_edits(&self) -> bool {
        self.may_drop_rom_edits_if(super::tuning_workflow::ask_drop_rom_edits)
    }

    pub(super) fn may_drop_rom_edits_if(&self, ask: impl FnOnce() -> bool) -> bool {
        let unsaved = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|rs| rs.doc.unsaved());
        !unsaved || ask()
    }

    pub(super) fn open_editor_rom(&mut self, sync: bool) {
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
                &json!({"rom_path": rp, "defs_path": dp, "discard_unsaved": true}),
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
                            EcuRamSync::OtherRevision => {
                                map.insert("ramtune_status".into(), json!("other_revision"));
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

    pub(super) fn poll_ram_loading(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let mut done = Vec::new();
        self.ram_loading
            .retain(|addr, (ti, rx)| match rx.try_recv() {
                Err(TryRecvError::Empty) => true,
                result => {
                    done.push((*addr, *ti, result.ok()));
                    false
                }
            });
        for (addr, ti, rt) in done {
            let Some(rt) = rt else {
                self.editor_note = "load to RAM: the ECU link stopped before it finished".into();
                continue;
            };
            // After a refusal, a slot at this address is not the open ROM's.
            let done = |t: &&RamTableStatus| t.rom_addr == addr && t.allocated;
            let slot = rt.tables.iter().find(done);
            let slot = slot.filter(|_| rt.last_error.is_none());
            self.editor_note = match slot {
                Some(t) => {
                    // show the copy that was just made; drop the selection so a
                    // click meant for the ROM cannot change the ECU
                    self.grid_ram.insert(ti, true);
                    self.sel.remove(&ti);
                    let name = &t.name;
                    format!(
                        "{name}: loaded. Now editing ECU RAM; Run from RAM makes the ECU use it"
                    )
                }
                None => format!(
                    "load to RAM failed: {}",
                    rt.last_error
                        .as_deref()
                        .unwrap_or("the ECU did not allocate the table")
                ),
            };
        }
    }

    #[doc(hidden)]
    pub fn track_ram_loading(
        &mut self,
        ecu_addr: u32,
        table: usize,
        rx: std::sync::mpsc::Receiver<rt_core::snapshot::RamTuneSnapshot>,
    ) {
        self.ram_loading.insert(ecu_addr, (table, rx));
    }

    pub(super) fn start_ram_sync(&mut self) {
        let s = Arc::clone(&self.session);
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            if let Some(sync) = enumerate_ecu_ramtune(&s) {
                let _ = tx.send(sync);
            }
        });
        self.ram_sync_rx = Some(rx);
    }

    pub(super) fn patch_catalog_and_window(&mut self, ui: &mut Ui) {
        let st = self.session.worker.status.load_full();
        let rt = self.session.worker.ramtune.load_full();
        let observed = rt.for_connection(&st);
        let directory_verified = observed && rt.directory_verified();
        let requires_refresh = observed && rt.requires_refresh;
        let has_rom = self.session.rom.lock().unwrap().is_some();
        ui.horizontal(|ui| {
            ui.heading("ECU RAM");
            if directory_verified && self.workflow.live_matched(&self.session) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.colored_label(theme::GOOD, "● Ready");
                });
            }
        });
        ui.add_space(8.);
        ram_window_summary(ui, &rt, st.connected, directory_verified, requires_refresh);
        if (directory_verified || requires_refresh)
            && rt
                .tables
                .iter()
                .any(|t| t.allocated || t.active || t.pending())
        {
            egui::CollapsingHeader::new("RAM table tree")
                .default_open(true)
                .show(ui, |ui| self.ram_table_tree(ui, &rt, directory_verified));
        }
        ui.add_space(8.);
        ui.horizontal_wrapped(|ui| {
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

        if observed && let Some(message) = &rt.last_error {
            ui.colored_label(theme::WARN, message);
        }
        ui.separator();
        patch_evidence(ui, rt_core::patch_catalog::catalog(&st, &rt));
        ui.separator();
        self.rom_check_row(ui);
    }

    /// Whether the ECU holds the open ROM, and what to do if it does not.
    fn rom_check_row(&mut self, ui: &mut Ui) {
        let Some(check) = registry::ecu_rom_check(&self.session) else {
            return;
        };
        let (color, text) = match check {
            RomCheck::Checksum(sum) => (
                theme::GOOD,
                format!("ROM check passed: same calibration ID and checksum ({sum:08X})"),
            ),
            RomCheck::IdOnly => (
                theme::MUTED,
                "ROM check: same calibration ID. No checksum is known for this ROM, so an edited revision cannot be told apart"
                    .into(),
            ),
            RomCheck::Accepted(sum) => (
                theme::WARN,
                format!("The ECU has another revision of this ROM (checksum {sum:08X}). You chose to use this one anyway"),
            ),
            RomCheck::OtherRevision { ecu, rom } => (
                theme::WARN,
                format!(
                    "The ECU has another revision of this ROM: checksum {ecu:08X}, not {rom:08X}. RAM tuning is off. Open the ROM that is in the ECU, or write this one to it"
                ),
            ),
        };
        ui.colored_label(color, text);
        if let RomCheck::OtherRevision { ecu, .. } = check {
            let idle = !self.rom_loading && self.ram_sync_rx.is_none();
            if ui
                .add_enabled(idle, egui::Button::new("Use this ROM anyway"))
                .on_hover_text(
                    "Only if both files are the same firmware build with different map values, for example a tune that you saved but did not write. In another build the tables can be at other addresses",
                )
                .clicked()
            {
                self.accept_ecu_revision(ecu);
            }
        }
    }

    /// Tune the ECU's RAM from the open ROM although their checksums differ,
    /// until that ROM is closed.
    fn accept_ecu_revision(&mut self, checksum: u32) {
        if let Some(rs) = self.session.rom.lock().unwrap().as_mut() {
            log::warn!("user accepted the open ROM for an ECU with checksum {checksum:08X}");
            rs.doc.accept_checksum(checksum);
        }
        self.start_ram_sync();
    }

    /// Every table in the ECU's RAM window, by what the ECU does with it.
    fn ram_table_tree(&mut self, ui: &mut Ui, rt: &RamTuneSnapshot, verified: bool) {
        let groups = ["Active", "Allocated (running from ROM)", "Pending"];
        let listed = |group: usize, table: &RamTableStatus| match group {
            0 => verified && table.active,
            1 => verified && table.allocated && !table.active,
            _ => table.pending(),
        };
        egui::ScrollArea::vertical()
            .id_salt("ram_window_slots")
            .max_height(200.0)
            .show(ui, |ui| {
                for (group, label) in groups.into_iter().enumerate() {
                    if !rt.tables.iter().any(|t| listed(group, t)) {
                        continue;
                    }
                    egui::CollapsingHeader::new(label)
                        .default_open(true)
                        .show(ui, |ui| {
                            for table in rt.tables.iter().filter(|t| listed(group, t)) {
                                self.ram_table_row(ui, table, verified);
                            }
                        });
                }
            });
    }

    fn ram_table_row(&mut self, ui: &mut Ui, table: &RamTableStatus, verified: bool) {
        ui.horizontal_wrapped(|ui| {
            ui.monospace(format!("{:#08X}", table.rom_addr));
            if let Some(index) = self.map_in_ram(table) {
                if ui
                    .link(&table.name)
                    .on_hover_text("Open this map in its own window")
                    .clicked()
                {
                    self.open_map(ui.ctx(), index);
                }
            } else {
                if table.name != format!("{:#08X}", table.rom_addr) {
                    ui.label(&table.name);
                }
                if verified && table.allocated {
                    ui.colored_label(theme::MUTED, "not adopted into open defs");
                }
            }
            if verified && let Some(addr) = table.ram_addr {
                ui.monospace(format!("RAM {:#08X}", addr & 0x00FF_FFFF));
            }
            if table.num_bytes != 0 {
                ui.label(format!("{} bytes", table.num_bytes));
            }
            for (pending, note) in [
                (table.pending_alloc, "slot change pending"),
                (table.pending_activate, "activation change pending"),
                (table.modified, "data change pending"),
            ] {
                if pending {
                    ui.label(note);
                }
            }
        });
    }

    /// The open ROM's editable map that a RAM table is a copy of.
    fn map_in_ram(&self, table: &RamTableStatus) -> Option<usize> {
        if table.live.is_none() || self.rom_loading {
            return None;
        }
        let rom = self.session.rom.lock().unwrap();
        let rs = rom.as_ref()?;
        registry::ram_of_open_rom(&self.session, rs)?;
        rs.store.roms[rs.rom_def_idx]
            .tables
            .iter()
            .position(|t| matches_slot(rs, t, table))
    }

    pub(super) fn close_map_windows(&mut self) {
        self.open_maps.clear();
        self.map_placement.clear();
    }

    /// Forget what the windows and lists show for the ROM that was open.
    fn reset_map_views(&mut self) {
        self.table_sel = None;
        self.editor_category = None;
        self.table_scope = TableScope::All;
        self.close_map_windows();
        self.scale_sel.clear();
        self.edit_step.clear();
        self.trace_cells.clear();
        self.grid_ram.clear();
        self.surfaces.clear();
        self.ram_loading.clear();
    }

    pub(super) fn editor_tab(&mut self, ui: &mut Ui) {
        // background open_rom may have finished — drain before painting
        self.poll_rom_open();
        if self.editor_workflow(ui) {
            return;
        }
        let path = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .map(|rs| rs.doc.path.clone());
        let has_rom = path.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(10., 6.);
            let name = path
                .as_ref()
                .and_then(|p| p.as_ref()?.file_name()?.to_str())
                .unwrap_or("ROM & definitions");
            if ui
                .add(egui::Button::new(RichText::new(format!("▾  {name}")).color(BLUE)).truncate())
                .on_hover_text("Choose ROM and definitions")
                .clicked()
            {
                self.editor_files_open = !self.editor_files_open;
            }
            if matches!(
                registry::ecu_rom_check(&self.session),
                Some(RomCheck::Checksum(_))
            ) {
                ui.colored_label(theme::GOOD, "✓ ROM matched");
            }
            if has_rom {
                if ui.button("Compare ROM…").clicked() {
                    self.open_rom_compare();
                }
                if ui.button("Definitions…").clicked() {
                    self.editor_files_open = !self.editor_files_open;
                }
                ui.separator();
                self.save_row(ui);
            }
            self.editor_actions(ui, false);
        });
        if !has_rom || self.editor_files_open {
            self.rom_path_rows(ui);
            self.open_close_row(ui);
        } else {
            self.save_defs_if_changed();
        }
        if !self.editor_note.is_empty() {
            ui.colored_label(theme::MUTED, &self.editor_note);
        }
        ui.separator();
        ui.add_space(7.);
        let wide = ui.available_width() >= 990.0;
        if !wide {
            egui::CollapsingHeader::new("ECU RAM & patch evidence").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(ui.available_height() * 0.45)
                    .show(ui, |ui| self.ram_sidebar(ui, 0.));
            });
            if self.workflow.live_matched(&self.session) {
                ui.colored_label(
                    theme::WARN,
                    "Power loss erases RAM edits. Capture and write before shutdown.",
                );
            }
        }
        let size = ui.available_size();
        let sidebar = if wide {
            (size.x * 0.245).clamp(295., 350.)
        } else {
            0.
        };
        let mut clicked = None;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.;
            let w = size.x
                - sidebar
                - if wide {
                    2. * ui.spacing().item_spacing.x + 6.
                } else {
                    0.
                };
            column(ui, w, size.y, |ui| clicked = self.table_list(ui));
            if wide {
                ui.separator();
                column(ui, sidebar, size.y, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("ecu_sidebar")
                        .show(ui, |ui| self.ram_sidebar(ui, size.y));
                });
            }
        });
        if let Some(i) = clicked {
            self.open_map(ui.ctx(), i);
        }
    }

    fn ram_sidebar(&mut self, ui: &mut Ui, height: f32) {
        let top = ui.cursor().top();
        self.patch_catalog_and_window(ui);
        let st = self.session.worker.status.load_full();
        if !self.workflow.live_matched(&self.session)
            && (!st.connected || st.denso_backup.is_none() || self.workflow.awaiting_key_cycle())
        {
            return;
        }
        // Leave room for the warning and both capture actions at the foot of the sidebar.
        let remaining = height - (ui.cursor().top() - top);
        ui.add_space((remaining - 153.).max(10.));
        egui::Frame::group(ui.style())
            .inner_margin(12)
            .fill(Color32::from_gray(41))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical(|ui| self.editor_actions(ui, true));
                if self.workflow.live_matched(&self.session)
                    && ui
                        .button("Capture RAM to file…")
                        .on_hover_text("Save a new revision without writing the ECU")
                        .clicked()
                {
                    self.prepare_edited_rom(true, false);
                }
            });
    }

    fn poll_rom_open(&mut self) {
        use crossbeam_channel::TryRecvError;
        if !self.rom_loading {
            return;
        }
        let result = match self.rom_rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the ROM reader stopped unexpectedly".into()),
        };
        self.rom_loading = false;
        match result {
            Ok(v) => self.rom_opened(&v),
            Err(e) => self.editor_note = format!("open failed: {e}"),
        }
    }

    /// Show the ROM that `open_rom` just opened, and match it to the ECU.
    fn rom_opened(&mut self, v: &Value) {
        let st = self.session.worker.status.load_full();
        if st.connected
            && !self.workflow.awaiting_key_cycle()
            && v["sync_epoch"].as_u64() != Some(st.connection_epoch)
        {
            self.start_ram_sync();
        } else {
            self.workflow.observe_open(v, &self.session);
        }
        self.editor_files_open = false;
        self.editor_note = rom_opened_note(v);
        self.reset_map_views();
        let wanted = std::mem::take(&mut self.startup_map);
        if !wanted.is_empty() {
            self.open_startup_map(&wanted);
        }
    }

    /// `--map NAME`: pop the table straight into its own window (layout
    /// verification + convenience).
    fn open_startup_map(&mut self, want: &str) {
        let g = self.session.rom.lock().unwrap();
        let Some(rs) = g.as_ref() else {
            return;
        };
        let tables = &rs.store.roms[rs.rom_def_idx].tables;
        let describe = |t: &TableDef| {
            format!(
                "'{}' {}x{} addr {:?}",
                t.name.trim(),
                t.sizex,
                t.sizey,
                t.addr
            )
        };
        // defs can carry a same-named entry with no address (not in this
        // ROM); only the addressed one is decodable
        let found = tables
            .iter()
            .position(|t| t.addr.is_some() && t.name.trim().eq_ignore_ascii_case(want.trim()));
        if let Some(i) = found {
            self.table_sel = Some(i);
            self.open_maps.push(i);
            self.editor_note = format!("--map: matched {}", describe(&tables[i]));
        } else {
            let cands: Vec<String> = tables
                .iter()
                .filter(|t| t.name.to_lowercase().contains(&want.to_lowercase()))
                .map(describe)
                .collect();
            self.editor_note =
                format!("--map: no table named {want}; cands: {}", cands.join(" | "));
        }
    }

    fn rom_path_rows(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("ROM:");
            let w = (ui.available_width() - 96.0).max(140.0);
            ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.rom_path_text)
                    .hint_text("C:\\path\\rom.hex or rom.bin"),
            );
            if ui.button("Browse…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("ROM image", &["hex", "bin", "smw", "sgen"])
                    .set_title("Open ROM image")
                    .pick_file()
            {
                self.rom_path_text = p.display().to_string();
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
            if ui.button("Browse…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("Definitions XML", &["xml"])
                    .set_title("Open definitions XML")
                    .pick_file()
            {
                self.use_defs(&p);
            }
            if ui.button("Browse folder…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .set_title("Open defs repo folder (eg MerpMod 'subaru standard')")
                    .pick_folder()
            {
                self.use_defs(&p);
            }
        });
    }

    fn use_defs(&mut self, p: &Path) {
        self.defs_path_text = p.display().to_string();
        self.defs_dirty = true;
        self.save_defs_if_changed();
    }

    /// Open + load status on their OWN row: the defs row already carries two
    /// browse buttons, and appending the Open button + spinner to it
    /// overflowed the window (spinner off-page).
    fn open_close_row(&mut self, ui: &mut Ui) {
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
            if self.session.rom.lock().unwrap().is_some()
                && ui.button("Close").clicked()
                && self.may_drop_rom_edits()
            {
                let args = json!({"discard_unsaved": true});
                let _ = registry::call(&self.session, "close_rom", &args, "ui");
                self.reset_map_views();
                self.editor_note = "ROM closed".into();
            }
            if self.session.rom.lock().unwrap().is_none() && ui.button("Compare ROM…").clicked() {
                self.open_rom_compare();
            }
        });
    }

    /// Save buttons and the number of edits, while a ROM is open.
    fn save_row(&mut self, ui: &mut Ui) {
        let edits = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .map(|rs| (rs.doc.edited.len(), rs.doc.unsaved()));
        let Some((edited_n, unsaved)) = edits else {
            return;
        };

        if ui.button("Save ROM").clicked() {
            self.save_rom_now(None);
        }
        if ui.button("Save as…").clicked() {
            let mut dialog = rfd::FileDialog::new();
            if let Ok(Some(dir)) = self
                .session
                .vehicle_rom_dir(&self.session.worker.status.load())
            {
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
        ui.colored_label(
            if unsaved { theme::WARN } else { theme::MUTED },
            format!(
                "{edited_n} edited location(s){}",
                match (unsaved, edited_n) {
                    (true, _) => " — unsaved",
                    (false, 0) => "",
                    (false, _) => " — saved",
                }
            ),
        );
    }

    /// The open ROM's tables, grouped by category. Returns the one clicked.
    fn table_list(&mut self, ui: &mut Ui) -> Option<usize> {
        if self.rom_loading {
            ui.spinner();
            return None;
        }
        let guard = self.session.rom.lock().unwrap();
        let Some(rs) = guard.as_ref() else {
            ui.label("Open a ROM to browse its tables.");
            return None;
        };
        let rt = registry::ram_of_open_rom(&self.session, rs);
        let mut rows = table_rows(rs, self.show_undefined);
        if let Some(rt) = rt.as_deref() {
            for row in &mut rows {
                if let Some(slot) = rt
                    .tables
                    .iter()
                    .find(|slot| matches_slot(rs, row.table, slot))
                {
                    row.in_ram = rt.directory_verified() && slot.allocated;
                    row.active = row.in_ram && slot.active;
                    row.pending = slot.pending();
                }
            }
        }
        // A category may disappear when undefined tables are hidden.
        if self
            .editor_category
            .as_deref()
            .is_some_and(|cat| !rows.iter().any(|r| r.table.category == cat))
        {
            self.editor_category = None;
        }
        let mut clicked = None;
        let size = ui.available_size();
        ui.horizontal_top(|ui| {
            let mut selection = None;
            if size.x >= 660. {
                let width = (size.x * 0.29).clamp(205., 300.);
                column(ui, width, size.y, |ui| {
                    ui.horizontal(|ui| {
                        ui.heading("Categories");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.weak(format!(
                                "{} editable",
                                rows.iter().filter(|r| r.editable).count()
                            ));
                        });
                    });
                    ui.add_space(6.);
                    if ui
                        .selectable_label(self.editor_category.is_none(), "All categories")
                        .clicked()
                    {
                        selection = Some(None);
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("categories")
                        .max_height((ui.available_height() - 34.).max(0.))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for group in rows.chunk_by(same_category) {
                                let category = group[0].table.category.as_str();
                                if category_button(
                                    ui,
                                    category,
                                    group.len(),
                                    self.editor_category.as_deref() == Some(category),
                                ) {
                                    selection = Some(Some(category.to_owned()));
                                }
                            }
                        });
                    ui.checkbox(&mut self.show_undefined, "Show tables not in this ROM");
                });
                ui.separator();
            }
            column(ui, ui.available_width(), size.y, |ui| {
                if size.x < 660. {
                    egui::ComboBox::from_id_salt("category_picker")
                        .selected_text(
                            self.editor_category
                                .as_deref()
                                .map(category_name)
                                .unwrap_or("All categories"),
                        )
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.editor_category.is_none(), "All categories")
                                .clicked()
                            {
                                selection = Some(None);
                            }
                            for group in rows.chunk_by(same_category) {
                                let cat = group[0].table.category.as_str();
                                if ui
                                    .selectable_label(
                                        self.editor_category.as_deref() == Some(cat),
                                        category_name(cat),
                                    )
                                    .clicked()
                                {
                                    selection = Some(Some(cat.to_owned()));
                                }
                            }
                        });
                    ui.checkbox(&mut self.show_undefined, "Show tables not in this ROM");
                }
                let mut reset_scroll = selection.is_some();
                if let Some(category) = selection {
                    self.editor_category = category;
                    self.table_filter.clear();
                    self.table_scope = TableScope::All;
                }
                if let Some(category) = &self.editor_category {
                    rows.retain(|r| &r.table.category == category);
                }
                ui.horizontal(|ui| {
                    reset_scroll |= ui
                        .add_sized(
                            [(ui.available_width() - 97.).max(70.), 27.],
                            egui::TextEdit::singleline(&mut self.table_filter)
                                .hint_text("Filter tables…"),
                        )
                        .changed();
                    if ui.button("Clear filters").clicked() {
                        self.table_filter.clear();
                        self.table_scope = TableScope::All;
                        reset_scroll = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.;
                    for (scope, name, color) in [
                        (TableScope::All, "All tables", BLUE),
                        (TableScope::Ram, "In RAM", theme::GOOD),
                        (TableScope::Pending, "Pending", theme::WARN),
                        (TableScope::Edited, "Edited", LILAC),
                    ] {
                        let count = rows.iter().filter(|r| scope.includes(r)).count();
                        let response = ui.add(
                            egui::Button::new(
                                RichText::new(format!("{name}  {count}")).color(color),
                            )
                            .frame(false),
                        );
                        if self.table_scope == scope {
                            ui.painter().hline(
                                response.rect.x_range(),
                                response.rect.bottom(),
                                egui::Stroke::new(2., color),
                            );
                        }
                        if response.clicked() {
                            self.table_scope = scope;
                            reset_scroll = true;
                        }
                    }
                    if ui.available_width() > 205. {
                        ui.weak("Opens in a separate window");
                    }
                });
                ui.add_space(5.);
                let filter = self.table_filter.trim().to_lowercase();
                rows.retain(|r| {
                    self.table_scope.includes(r)
                        && (filter.is_empty()
                            || r.table.name.to_lowercase().contains(&filter)
                            || r.table.category.to_lowercase().contains(&filter))
                });
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("map_tables")
                    .auto_shrink([false, false]);
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.);
                }
                scroll.show(ui, |ui| {
                    for group in rows.chunk_by(same_category) {
                        let cat = category_name(&group[0].table.category);
                        egui::Frame::new()
                            .fill(Color32::from_gray(48))
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.strong(cat);
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.weak(format!(
                                                "{} {}",
                                                group.len(),
                                                if group.len() == 1 { "table" } else { "tables" }
                                            ));
                                        },
                                    );
                                });
                            });
                        for row in group {
                            if row.show(ui, self.table_sel == Some(row.index)) {
                                clicked = Some(row.index);
                            }
                        }
                        ui.add_space(4.);
                    }
                    if rows.is_empty() {
                        ui.weak("No tables match");
                    }
                });
            });
        });
        clicked
    }
}

fn patch_evidence(ui: &mut Ui, capabilities: [rt_core::patch_catalog::Capability; 6]) {
    use rt_core::patch_catalog::Evidence;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(16.), egui::Sense::hover());
        let center = rect.center();
        let stroke = egui::Stroke::new(1.4, LILAC);
        ui.painter().rect_stroke(rect.shrink(3.), 2., stroke, egui::StrokeKind::Inside);
        for side in [-1., 1.] {
            for offset in [-2., 2.] {
                for dir in [egui::vec2(side,0.),egui::vec2(0.,side)] {
                    let pin = center + dir.rot90() * offset;
                    ui.painter().line_segment([pin+dir*5.,pin+dir*7.],stroke);
                }
            }
        }
        ui.strong("Patch capability evidence")
            .on_hover_text("MerpMod signatures identify installed features, not the selected mode. Reconnect to refresh.");
    });
    for row in capabilities {
        let (icon, color, status) = match row.status {
            Evidence::Verified => ("✓", theme::GOOD, "installed"),
            Evidence::NotDetected => ("×", theme::MUTED, "not found"),
            Evidence::Advertised => ("◇", theme::WARN, "advertised"),
            Evidence::Unknown => ("?", theme::MUTED, "unknown"),
        };
        let name = match row.id {
            "dynamic_ram_tuning" => "RAM live tuning",
            "dynamic_push_v2" => "Push logging",
            "si_drive_maps" => "SI-Drive map selection",
            _ => row.label,
        };
        let response = ui
            .horizontal(|ui| {
                ui.add_sized(
                    [16., 22.],
                    egui::Label::new(RichText::new(icon).color(color).size(16.)),
                );
                ui.label(name);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.colored_label(theme::POLL, status);
                });
            })
            .response;
        response.on_hover_ui(|ui| {
            ui.strong(format!("{} · {}", row.label, row.status.label()));
            ui.label(row.evidence);
        });
    }
}

/// Where the connected ECU's RAM window stands.
fn ram_window_summary(
    ui: &mut Ui,
    rt: &RamTuneSnapshot,
    connected: bool,
    verified: bool,
    requires_refresh: bool,
) {
    let count = |f: fn(&RamTableStatus) -> bool| rt.tables.iter().filter(|t| f(t)).count();
    let pending = count(RamTableStatus::pending);
    if requires_refresh {
        ui.colored_label(
            theme::WARN,
            format!(
                "Directory uncertain after a write · {pending} pending · refresh before editing"
            ),
        );
    } else if verified {
        let allocated = count(|t| t.allocated);
        let active = count(|t| t.active);
        egui::Frame::group(ui.style())
            .inner_margin(12)
            .fill(Color32::from_gray(41))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match (rt.remaining_bytes, rt.window_bytes()) {
                    (Some(free), Some(total)) if total > 0 && free <= total as usize => {
                        ui.horizontal(|ui| {
                            ram_gauge(ui, 1. - free as f32 / total as f32);
                            ui.vertical(|ui| {
                                ui.strong(format!("{free} B free"));
                                ui.weak(format!("{} / {total} B used", total as usize - free));
                                ui.colored_label(theme::GOOD, format!("{active} active"));
                                ui.colored_label(theme::WARN, format!("{pending} pending"));
                            });
                        });
                    }
                    _ => {
                        ui.weak("Remaining capacity unknown");
                        ui.label(format!("{active} active · {pending} pending"));
                    }
                }
                ui.weak(format!("{allocated} allocated"));
            });
    } else {
        ui.colored_label(
            theme::MUTED,
            if connected {
                "RAM window not verified"
            } else {
                "No ECU connected"
            },
        );
    }
}

/// What opening a ROM found: its definition, and the ECU RAM tables if an ECU
/// is connected.
fn rom_opened_note(v: &Value) -> String {
    let mut note = format!(
        "matched {} — {} tables ({} editable)",
        v["xmlid"].as_str().unwrap_or("?"),
        v["total_tables"].as_u64().unwrap_or(0),
        v["editable"].as_u64().unwrap_or(0),
    );
    match v["ramtune_status"].as_str() {
        Some("ready") => {
            let in_ram = v["ramtune_in_ram"].as_u64().unwrap_or(0);
            let running = v["ramtune_running"].as_u64().unwrap_or(0);
            if in_ram > 0 {
                note.push_str(&format!(" · ECU RAM: {in_ram} in RAM ({running} running)"));
            } else {
                note.push_str(" · ECU RAM tuning ready");
            }
        }
        Some("other_revision") => {
            note.push_str(" · the ECU has another revision of this ROM (RAM tuning off)");
        }
        Some("unsupported") => note.push_str(" · ECU RAM-tune profile not verified"),
        Some("mismatch") => {
            note.push_str(" · connected ECU ROM does not match (RAM tuning skipped)");
        }
        _ => {}
    }
    if let Some(error) = v["ramtune_error"].as_str() {
        note.push_str(&format!(" · RAM sync: {error}"));
    }
    note
}

/// One line of the table list.
struct TableRow<'a> {
    index: usize,
    table: &'a TableDef,
    editable: bool,
    modified: bool,
    in_ram: bool,
    active: bool,
    pending: bool,
}

/// The tables to list, sorted by category then name for easy scanning.
fn table_rows(rs: &RomState, show_undefined: bool) -> Vec<TableRow<'_>> {
    let mut rows: Vec<TableRow> = rs.store.roms[rs.rom_def_idx]
        .tables
        .iter()
        .enumerate()
        .filter_map(|(index, table)| {
            let editable = table.complete() && table.fits(&rs.doc);
            if !(editable || show_undefined) {
                return None;
            }
            let modified = RomDoc::table_span(table).iter().any(|(a, len)| {
                rs.doc
                    .edited
                    .iter()
                    .any(|e| *e >= *a && *e < *a + *len as u32)
            });
            Some(TableRow {
                index,
                table,
                editable,
                modified,
                in_ram: false,
                active: false,
                pending: false,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        a.table
            .category
            .cmp(&b.table.category)
            .then_with(|| a.table.name.trim().cmp(b.table.name.trim()))
    });
    rows
}

impl TableRow<'_> {
    /// True when an editable table was clicked.
    fn show(&self, ui: &mut Ui, selected: bool) -> bool {
        let t = self.table;
        let label = format!(
            "{}{}{}",
            t.name.trim(),
            if self.modified { " ★" } else { "" },
            if self.editable { "" } else { " ·" }
        );
        let color = if !self.editable {
            theme::MUTED
        } else if self.modified {
            theme::WARN
        } else {
            theme::FG
        };
        let (rect, re) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 29.), egui::Sense::click());
        if !ui.is_rect_visible(rect) {
            return false;
        }
        let painter = ui.painter();
        if selected || re.hovered() {
            painter.rect_filled(
                rect,
                4.,
                if selected {
                    ui.visuals().selection.bg_fill
                } else {
                    theme::BUTTON
                },
            );
        }
        let right = rect.right_center();
        let font = egui::FontId::proportional(13.);
        let (state, tint) = if self.pending {
            ("Pending", theme::WARN)
        } else if self.active {
            ("Active", theme::GOOD)
        } else if self.in_ram {
            ("In RAM", BLUE)
        } else if self.editable {
            ("ROM", theme::MUTED)
        } else {
            ("Undefined", theme::MUTED)
        };
        if self.editable {
            let tip = right - egui::vec2(9., 4.);
            let stroke = egui::Stroke::new(1.4, BLUE);
            for delta in [egui::vec2(-8., 8.), egui::vec2(-6., 0.), egui::vec2(0., 6.)] {
                painter.line_segment([tip, tip + delta], stroke);
            }
        }
        let mut end = rect.right() - 6.;
        if rect.width() > 235. {
            if self.pending || self.in_ram {
                painter.rect_filled(
                    egui::Rect::from_center_size(right - egui::vec2(57., 0.), egui::vec2(63., 20.)),
                    4.,
                    tint.gamma_multiply(0.14),
                );
            }
            painter.text(
                right - egui::vec2(57., 0.),
                egui::Align2::CENTER_CENTER,
                state,
                font.clone(),
                tint,
            );
            end -= 87.;
        }
        if rect.width() > 355. {
            painter.text(
                right - egui::vec2(125., 0.),
                egui::Align2::CENTER_CENTER,
                format!("{} × {}", t.sizex, t.sizey),
                font.clone(),
                theme::MUTED,
            );
            end -= 67.;
        }
        let mut clip = rect;
        clip.max.x = end.min(rect.right() - 24.);
        painter.with_clip_rect(clip).text(
            rect.left_center() + egui::vec2(5., 0.),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            color,
        );
        let re = re.on_hover_text(format!(
            "{}{}\naddr {:?} {}x{} {}",
            t.category,
            t.desc,
            t.addr,
            t.sizex,
            t.sizey,
            if self.editable {
                "editable"
            } else {
                "no address yet"
            }
        ));
        re.clicked() && self.editable
    }
}

const BLUE: Color32 = Color32::from_rgb(119, 199, 255);
const LILAC: Color32 = Color32::from_rgb(196, 165, 255);

#[derive(Default, PartialEq, Copy, Clone)]
pub(super) enum TableScope {
    #[default]
    All,
    Ram,
    Pending,
    Edited,
}
impl TableScope {
    fn includes(self, r: &TableRow<'_>) -> bool {
        match self {
            Self::All => true,
            Self::Ram => r.in_ram,
            Self::Pending => r.pending,
            Self::Edited => r.modified,
        }
    }
}

fn matches_slot(rs: &RomState, t: &TableDef, slot: &RamTableStatus) -> bool {
    t.name.trim() == slot.name
        && t.supports_ram()
        && t.fits(&rs.doc)
        && t.addr.map(|a| (rs.doc.origin + a) & 0x00FF_FFFF) == Some(slot.rom_addr)
        && t.sizex * t.sizey * t.st.size() == slot.num_bytes
}

fn column(ui: &mut Ui, width: f32, height: f32, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(width.max(1.), height.max(1.));
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_width(size.x);
        ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
        add(ui);
    });
}

fn same_category(a: &TableRow<'_>, b: &TableRow<'_>) -> bool {
    a.table.category == b.table.category
}
fn category_name(cat: &str) -> &str {
    if cat.trim().is_empty() {
        "uncategorized"
    } else {
        cat
    }
}

fn category_button(ui: &mut Ui, cat: &str, count: usize, selected: bool) -> bool {
    let name = category_name(cat);
    let (symbol, color) = if name.contains("Fuel") {
        ("◆", theme::GOOD)
    } else if name.contains("Ignition") || name.contains("Timing") {
        ("⚡", theme::WARN)
    } else if name.contains("Diagnostic") {
        ("⚠", theme::BAD)
    } else if name.contains("Boost") {
        ("◉", BLUE)
    } else {
        ("◇", LILAC)
    };
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if selected || response.hovered() {
            p.rect_filled(
                rect,
                4.,
                if selected {
                    ui.visuals().selection.bg_fill
                } else {
                    theme::BUTTON
                },
            );
        }
        let font = egui::FontId::proportional(13.);
        let center = rect.left_center() + egui::vec2(9., 0.);
        let stroke = egui::Stroke::new(1.4, color);
        if name.contains("Boost") {
            let arc = (0..=20)
                .map(|n| {
                    center
                        + egui::Vec2::angled(std::f32::consts::PI * (0.85 + n as f32 * 0.065)) * 6.
                })
                .collect();
            p.add(egui::Shape::line(arc, stroke));
            p.line_segment([center, center + egui::vec2(3., -3.)], stroke);
        } else if name.contains("Fuel") {
            p.circle_stroke(center + egui::vec2(0., 2.), 4., stroke);
            p.line_segment(
                [center + egui::vec2(-3., -1.), center - egui::vec2(0., 6.)],
                stroke,
            );
            p.line_segment(
                [center + egui::vec2(3., -1.), center - egui::vec2(0., 6.)],
                stroke,
            );
        } else {
            p.text(
                center,
                egui::Align2::CENTER_CENTER,
                symbol,
                font.clone(),
                color,
            );
        }
        p.text(
            rect.right_center() - egui::vec2(5., 0.),
            egui::Align2::RIGHT_CENTER,
            count,
            font.clone(),
            theme::MUTED,
        );
        let mut clip = rect;
        clip.max.x -= 34.;
        p.with_clip_rect(clip).text(
            rect.left_center() + egui::vec2(24., 0.),
            egui::Align2::LEFT_CENTER,
            name,
            font,
            theme::FG,
        );
    }
    response.on_hover_text(name).clicked()
}

fn ram_gauge(ui: &mut Ui, used: f32) {
    use std::f32::consts::PI;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(100., 90.), egui::Sense::hover());
    let center = rect.center() + egui::vec2(0., 4.);
    for (fraction, color) in [
        (1., theme::BUTTON),
        (
            used,
            if used >= 0.9 {
                theme::WARN
            } else {
                theme::GOOD
            },
        ),
    ] {
        if fraction <= 0. {
            continue;
        }
        let points = (0..=64)
            .map(|i| {
                center + egui::Vec2::angled(PI * (0.75 + 1.5 * fraction * i as f32 / 64.)) * 41.
            })
            .collect();
        ui.painter()
            .add(egui::Shape::line(points, egui::Stroke::new(7., color)));
    }
    ui.painter().text(
        center,
        egui::Align2::CENTER_CENTER,
        format!("{:.0}%", used * 100.),
        egui::FontId::proportional(21.),
        theme::FG,
    );
    ui.painter().text(
        center + egui::vec2(0., 19.),
        egui::Align2::CENTER_CENTER,
        "used",
        egui::FontId::proportional(12.),
        theme::MUTED,
    );
}
