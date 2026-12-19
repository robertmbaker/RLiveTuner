//! Editor tab: opening ROMs and definitions, the table list, and matching the
//! open ROM to the connected ECU.

use std::path::Path;
use std::sync::Arc;

use crossbeam_channel::unbounded;
use egui::Ui;
use serde_json::{Value, json};

use rt_agent::registry;
use rt_core::maps::RomDoc;

use super::RtApp;
use crate::session::Session;
use crate::theme;

pub(super) enum EcuRamSync {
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
pub(super) fn enumerate_ecu_ramtune(s: &Session) -> Option<EcuRamSync> {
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
            Ok(v) => self.editor_note = format!("saved {}", v["saved"].as_str().unwrap_or("?")),
            Err(e) => self.editor_note = format!("save failed: {e}"),
        }
    }

    /// Remember the definitions folder for the next launch.
    pub(super) fn save_defs_if_changed(&mut self) {
        if std::mem::take(&mut self.defs_dirty)
            && let Some(path) = &self.config_path
        {
            if let Err(e) = save_defs_path(path, &self.defs_path_text) {
                self.editor_note = format!("Could not remember definitions: {e}");
                log::warn!("{}", self.editor_note);
            }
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
            let slot = rt.tables.iter().find(|t| t.rom_addr == addr && t.allocated);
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

    pub(super) fn close_map_windows(&mut self) {
        self.open_maps.clear();
        self.map_placement.clear();
    }

    pub(super) fn editor_tab(&mut self, ui: &mut Ui) {
        self.draw_rom_compare(ui.ctx());
        // background open_rom may have finished — drain before painting
        if self.rom_loading {
            let result = match self.rom_rx.try_recv() {
                Ok(r) => Some(r),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Some(Err("the ROM reader stopped unexpectedly".into()))
                }
            };
            if let Some(r) = result {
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
                        if st.connected
                            && !self.workflow.awaiting_key_cycle()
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
                        self.edit_step.clear();
                        self.trace_cells.clear();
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
                if ui.button("Close").clicked() && self.may_drop_rom_edits() {
                    let args = json!({"discard_unsaved": true});
                    let _ = registry::call(&self.session, "close_rom", &args, "ui");
                    self.table_sel = None;
                    self.close_map_windows();
                    self.scale_sel.clear();
                    self.edit_step.clear();
                    self.trace_cells.clear();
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
            let (edited_n, unsaved) = self
                .session
                .rom
                .lock()
                .unwrap()
                .as_ref()
                .map_or((0, false), |rs| (rs.doc.edited.len(), rs.doc.unsaved()));
            ui.horizontal(|ui| {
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
                if self.workflow.live_matched(&self.session)
                    && ui
                        .button("Capture RAM to file…")
                        .on_hover_text("Save a new revision without writing the ECU")
                        .clicked()
                {
                    self.prepare_edited_rom(true, false);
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
}
