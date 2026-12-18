//! Manager tab: vehicles, ROM revisions and filed logs.

use std::path::{Path, PathBuf};

use egui::Ui;
use serde_json::json;

use rt_agent::registry;
use rt_core::maps::{RomDoc, load_defs_for_rom};
use rt_core::tunestore::{Store, TuneRev, Vehicle};

use super::{RecordingOwner, RtApp, Tab};
use crate::theme;

/// editable draft of a Vehicle's metadata for the manager forms; mods
/// kept as one-per-line text (joined back on save)
#[derive(Default, Clone)]
pub(super) struct VehicleDraft {
    pub(super) make: String,
    pub(super) model: String,
    pub(super) year: String,
    pub(super) owner: String,
    pub(super) rom_id: String,
    pub(super) ecu_id: String,
    pub(super) vin: String,
    pub(super) mileage: String,
    pub(super) mods: String,
    pub(super) notes: String,
}

impl VehicleDraft {
    pub(super) fn from_v(v: &Vehicle) -> Self {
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

/// epoch seconds -> local "YYYY-MM-DD HH:MM" for store listing rows
pub(super) fn fmt_time(secs: i64) -> String {
    chrono::DateTime::<chrono::Local>::from(
        chrono::DateTime::from_timestamp_secs(secs).unwrap_or_else(chrono::Utc::now),
    )
    .format("%Y-%m-%d %H:%M")
    .to_string()
}

/// byte count for store rows (ROM/log file sizes)
pub(super) fn fmt_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / (KB * KB))
    }
}

impl RtApp {
    pub(super) fn manager_tab(&mut self, ui: &mut Ui) {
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
    pub(super) fn vehicle_picker(&mut self, ui: &mut Ui) {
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

    pub(super) fn open_vehicle(&mut self, vid: &str) {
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

    pub(super) fn vehicle_detail(&mut self, ui: &mut Ui, vid: &str) {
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

    pub(super) fn tunes_section(&mut self, ui: &mut Ui, vid: &str) {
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
    pub(super) fn identify_rom_file(&self, path: &std::path::Path) -> Result<String, String> {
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
    pub(super) fn adopt_rom_id(&mut self, vid: &str, rom_id: &str) -> bool {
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
    pub(super) fn add_tune_rev(&mut self, vid: &str, src: &std::path::Path) {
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
    pub(super) fn archive_open_rom(&mut self, vid: &str) {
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
    pub(super) fn file_recording(&mut self, tmp: &Path, owner: Option<RecordingOwner>) {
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

    pub(super) fn logs_section(&mut self, ui: &mut Ui, vid: &str) {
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

    pub(super) fn save_manager_cfg(&self) {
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
}
