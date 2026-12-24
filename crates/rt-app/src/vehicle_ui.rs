//! Vehicles tab: the vehicle list, and Tunes, Logs and Details for the open
//! one. Filing rules are in `manager_ui`.

use std::path::Path;
use std::time::{Duration, Instant};

use egui::{Align, Button, Color32, Layout, RichText, Ui};

use rt_core::snapshot::WorkerStatus;
use rt_core::tunestore::{LogEntry, Store, TuneRev, Vehicle};

use super::manager_ui::{VehicleDraft, fmt_size, fmt_time};
use super::{RtApp, Tab};
use crate::theme;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum VehicleView {
    #[default]
    Tunes,
    Logs,
    Details,
}

/// A tune or log whose text is being edited in its row.
pub(super) struct RowEdit {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) notes: String,
}

/// The vehicle list with its counts, re-read from disk once a second.
#[derive(Default)]
pub(super) struct VehicleList {
    read: Option<Instant>,
    rows: Vec<(Vehicle, usize, usize)>,
}

impl VehicleList {
    pub(super) fn refresh(&mut self) {
        self.read = None;
    }

    fn rows(&mut self, store: &Store) -> &[(Vehicle, usize, usize)] {
        if self
            .read
            .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
        {
            self.read = Some(Instant::now());
            self.rows = store
                .list_vehicles()
                .into_iter()
                .map(|v| {
                    // Backups, tuned images and files copied in by hand
                    if let Err(e) = store.index_tunes(&v.id) {
                        log::debug!("tunes of {} not indexed: {e}", v.id);
                    }
                    let tunes = store.list_tunes(&v.id).map_or(0, |t| t.len());
                    let logs = store.list_logs(&v.id).map_or(0, |l| l.len());
                    (v, tunes, logs)
                })
                .collect();
        }
        &self.rows
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EcuMatch {
    /// The ECU reports this vehicle's VIN.
    Vin,
    /// Same ECU ID. Other cars with the same calibration share it.
    EcuId,
    None,
}

fn ecu_match(status: &WorkerStatus, v: &Vehicle) -> EcuMatch {
    let vin = v.vin.trim();
    if !status.connected || status.vin_conflict(vin) {
        EcuMatch::None
    } else if !vin.is_empty() && status.reported_vin().is_some() {
        EcuMatch::Vin
    } else if !v.ecu_id.is_empty() && v.ecu_id == status.ecu_id {
        EcuMatch::EcuId
    } else {
        EcuMatch::None
    }
}

pub(super) fn vehicle_name(v: &Vehicle) -> String {
    format!("{} {} {}", v.year, v.make, v.model)
        .trim()
        .to_string()
}

/// Notes can have several lines; a row has room for one.
fn one_line(notes: &str) -> String {
    notes.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Open Explorer with this file selected.
fn show_file(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer wants the quotes around the path, not the whole switch.
        let select = format!("/select,\"{}\"", path.display());
        let _ = std::process::Command::new("explorer")
            .raw_arg(select)
            .spawn();
    }
    #[cfg(not(windows))]
    if let Some(dir) = path.parent() {
        open_folder(dir);
    }
}

/// The same file, whichever way its folder is written.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || a.file_name() == b.file_name()
            && matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn open_folder(dir: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(dir).spawn();
}

/// One tune or log: title and details on the left, buttons on the right.
fn item_row(
    ui: &mut Ui,
    title: &str,
    tag: Option<&str>,
    details: &str,
    hover: &str,
    buttons: impl FnOnce(&mut Ui),
) {
    let size = egui::vec2(ui.available_width(), 42.0);
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
        buttons(ui);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(title).strong()).truncate())
                    .on_hover_text(hover);
                if let Some(tag) = tag {
                    ui.colored_label(theme::GOOD, tag);
                }
            });
            ui.add(egui::Label::new(RichText::new(details).color(theme::MUTED)).truncate())
                .on_hover_text(details);
        });
    });
    ui.separator();
}

fn field(ui: &mut Ui, label: &str, text: &mut String) {
    ui.vertical(|ui| {
        ui.weak(label);
        let edit = egui::TextEdit::singleline(text).desired_width(f32::INFINITY);
        theme::text_field(ui, edit);
    });
}

/// Lay fields out in as many equal columns as fit.
fn field_grid(ui: &mut Ui, fields: Vec<(&str, &mut String)>) {
    let columns = ((ui.available_width() / 190.0) as usize).clamp(1, 4);
    let mut fields = fields.into_iter().peekable();
    while fields.peek().is_some() {
        ui.columns(columns, |cells| {
            for cell in cells {
                if let Some((label, text)) = fields.next() {
                    field(cell, label, text);
                }
            }
        });
        ui.add_space(4.0);
    }
}

impl RtApp {
    pub(super) fn manager_tab(&mut self, ui: &mut Ui) {
        egui::Panel::bottom("vehicle_store")
            .resizable(false)
            .show(ui, |ui| self.store_bar(ui));
        if self.mgr_store.is_none() {
            ui.add_space(12.0);
            ui.colored_label(
                theme::WARN,
                "Choose a storage folder below with Change… to keep vehicles, tunes and logs.",
            );
            return;
        }
        egui::Panel::left("vehicle_list")
            .resizable(true)
            .default_size(240.0)
            .size_range(170.0..=420.0)
            .show(ui, |ui| self.vehicle_list(ui));
        theme::main_area(ui, |ui| self.vehicle_main(ui));
    }

    fn vehicle_main(&mut self, ui: &mut Ui) {
        if self.mgr_new_open {
            self.new_vehicle(ui);
            return;
        }
        // None also when the vehicle was removed on disk
        match self.follow_saved() {
            Some(v) => self.vehicle_page(ui, v),
            None => {
                self.mgr_vehicle = None;
                self.mgr_vehicle_name.clear();
                self.vehicle_note(ui);
                self.vin_offers(ui);
                ui.label("Choose a vehicle on the left, or add a new one.");
                ui.weak("Tunes and recordings are kept with the vehicle you choose.");
            }
        }
    }

    fn store_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.weak("Stored in");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let change =
                    ui.add_enabled(!self.flash_backup.busy(), egui::Button::new("Change…"));
                if change.clicked()
                    && self.no_unsaved_details("changing the storage folder")
                    && let Some(p) = rfd::FileDialog::new()
                        .set_title("Folder for vehicles, tunes and logs")
                        .pick_folder()
                {
                    self.change_store(&p);
                }
                if let Some(store) = &self.mgr_store
                    && ui.button("Open folder").clicked()
                {
                    open_folder(store.root());
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(&self.mgr_root_text).truncate());
                });
            });
        });
    }

    fn change_store(&mut self, root: &Path) {
        match Store::open(root) {
            Ok(s) => {
                *self.session.store_root.lock().unwrap() = s.root().to_path_buf();
                self.mgr_root_text = root.display().to_string();
                self.mgr_store = Some(s);
                self.mgr_vehicle = None;
                self.mgr_vehicle_name.clear();
                self.mgr_edit = None;
                self.mgr_list.refresh();
                self.mgr_note = "Storage folder changed. Existing files were not moved.".into();
                self.save_manager_cfg();
            }
            Err(e) => self.mgr_note = format!("Cannot open that folder: {e}"),
        }
    }

    // ---------------- vehicle list ----------------

    fn vehicle_list(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        let width = ui.available_width();
        if ui
            .add_sized([width, 26.0], theme::primary_button("+ New vehicle"))
            .clicked()
        {
            self.mgr_new_open = true;
        }
        theme::text_field(
            ui,
            egui::TextEdit::singleline(&mut self.mgr_filter)
                .desired_width(f32::INFINITY)
                .margin(egui::Margin::symmetric(6, 4))
                .hint_text("Find a vehicle"),
        )
        .on_hover_text("Search by make, model, year, owner or VIN");
        ui.add_space(4.0);
        let status = self.session.worker.status.load_full();
        let filter = self.mgr_filter.to_lowercase();
        let mut open = None;
        let Some(store) = self.mgr_store.as_ref() else {
            return;
        };
        let rows = self.mgr_list.rows(store);
        egui::ScrollArea::vertical()
            .id_salt("vehicle_rows")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if rows.is_empty() {
                    ui.weak("No vehicles yet.");
                }
                for (v, tunes, logs) in rows {
                    let name = vehicle_name(v);
                    let text = format!("{name} {} {}", v.owner, v.vin).to_lowercase();
                    if !text.contains(&filter) {
                        continue;
                    }
                    let selected = !self.mgr_new_open && self.mgr_vehicle.as_ref() == Some(&v.id);
                    let (sub, color) = match ecu_match(&status, v) {
                        EcuMatch::Vin => ("● Connected now".to_owned(), theme::GOOD),
                        EcuMatch::EcuId => ("● Same ECU ID".to_owned(), theme::GOOD),
                        EcuMatch::None => (
                            format!("{}, {}", count(*tunes, "tune"), count(*logs, "log")),
                            theme::MUTED,
                        ),
                    };
                    if vehicle_row(ui, selected, &name, &sub, color)
                        .on_hover_text(if v.owner.is_empty() { &name } else { &v.owner })
                        .clicked()
                    {
                        open = Some(v.id.clone());
                    }
                }
            });
        if let Some(id) = open {
            self.open_vehicle(&id);
        }
    }

    /// Make this the open vehicle: tunes and recordings are filed under it.
    pub(super) fn open_vehicle(&mut self, vid: &str) {
        if self.mgr_vehicle.as_deref() == Some(vid) {
            self.mgr_new_open = false;
            return;
        }
        if !self.no_unsaved_details("switching vehicles") {
            return;
        }
        let Some(v) = self.mgr_store.as_ref().and_then(|s| s.get_vehicle(vid)) else {
            return;
        };
        self.mgr_vehicle = Some(vid.to_string());
        self.mgr_vehicle_name = vehicle_name(&v);
        self.mgr_saved_vin = v.vin.clone();
        self.mgr_draft = VehicleDraft::from_v(&v);
        self.mgr_draft_base = self.mgr_draft.clone();
        self.mgr_new_open = false;
        self.mgr_confirm = None;
        self.mgr_edit = None;
        self.mgr_note.clear();
        self.save_manager_cfg();
    }

    /// The open vehicle as it is saved now, with the draft brought up to date.
    fn follow_saved(&mut self) -> Option<Vehicle> {
        let id = self.mgr_vehicle.as_ref()?;
        let v = self.mgr_store.as_ref()?.get_vehicle(id)?;
        let now = VehicleDraft::from_v(&v);
        self.mgr_draft.follow(&self.mgr_draft_base, &now);
        self.mgr_draft_base = now;
        self.mgr_vehicle_name = vehicle_name(&v);
        Some(v)
    }

    /// Show the details and say so if they have edits that would be lost.
    pub(super) fn no_unsaved_details(&mut self, before: &str) -> bool {
        let saved = self.follow_saved();
        if saved.is_none_or(|v| VehicleDraft::from_v(&v) == self.mgr_draft) {
            return true;
        }
        self.mgr_new_open = false;
        self.mgr_view = VehicleView::Details;
        self.mgr_note = format!("Save or discard these changes before {before}.");
        false
    }

    fn new_vehicle(&mut self, ui: &mut Ui) {
        ui.heading("New vehicle");
        self.vehicle_note(ui);
        let reported = self
            .session
            .worker
            .status
            .load()
            .reported_vin()
            .map(str::to_owned);
        let d = &mut self.mgr_new;
        field_grid(
            ui,
            vec![
                ("Make", &mut d.make),
                ("Model", &mut d.model),
                ("Year", &mut d.year),
                ("Owner", &mut d.owner),
                ("VIN", &mut d.vin),
                ("Mileage", &mut d.mileage),
            ],
        );
        if let Some(vin) = reported.filter(|vin| *vin != d.vin)
            && ui.button(format!("Use VIN from ECU ({vin})")).clicked()
        {
            d.vin = vin;
        }
        let named = !format!("{}{}{}", d.make, d.model, d.year).trim().is_empty();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(named, theme::primary_button("Create"))
                .on_disabled_hover_text("Enter a make, model or year first")
                .clicked()
            {
                self.create_vehicle();
            }
            if ui.button("Cancel").clicked() {
                self.mgr_new_open = false;
                self.mgr_new = VehicleDraft::default();
            }
        });
    }

    fn create_vehicle(&mut self) {
        // The new vehicle opens. What was typed for it stays in the form.
        if !self.no_unsaved_details("adding a vehicle") {
            return;
        }
        let Some(store) = &self.mgr_store else { return };
        let d = &self.mgr_new;
        let created = match store.create_vehicle(&d.make, &d.model, &d.year) {
            Ok(v) => v,
            Err(e) => {
                // The form stays open, so nothing has to be typed again.
                self.mgr_note = format!("Vehicle not saved: {e}");
                return;
            }
        };
        let d = std::mem::take(&mut self.mgr_new);
        let id = created.id.clone();
        let saved = store.update_vehicle(d.onto(created));
        self.mgr_list.refresh();
        self.open_vehicle(&id);
        self.mgr_note = match saved {
            Ok(_) => "Vehicle added".into(),
            Err(e) => format!("Vehicle added, but its details were not saved: {e}"),
        };
    }

    /// Offer the saved vehicles that carry the VIN the ECU reports.
    fn vin_offers(&mut self, ui: &mut Ui) {
        let status = self.session.worker.status.load_full();
        let Some(vin) = status.reported_vin() else {
            return;
        };
        let Some(store) = &self.mgr_store else { return };
        let vehicles: Vec<_> = self
            .mgr_list
            .rows(store)
            .iter()
            .map(|(v, ..)| v.clone())
            .collect();
        let matches = status.matching_vehicles(&vehicles);
        let mut open = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("The connected ECU reports VIN {vin}."));
            for v in &matches {
                let owner = if matches.len() > 1 {
                    format!(" ({})", v.owner)
                } else {
                    String::new()
                };
                let text = format!("Open {}{owner}", vehicle_name(v));
                if ui.button(text).on_hover_text(&v.id).clicked() {
                    open = Some(v.id.clone());
                }
            }
            if matches.is_empty() && ui.button("New vehicle with this VIN").clicked() {
                self.mgr_new_open = true;
                self.mgr_new.vin = vin.to_owned();
            }
        });
        if let Some(id) = open {
            self.open_vehicle(&id);
        }
    }

    fn vehicle_note(&self, ui: &mut Ui) {
        if self.mgr_note.is_empty() {
            return;
        }
        let bad = ["refused", "failed", "Cannot", "not saved"]
            .iter()
            .any(|word| self.mgr_note.contains(word));
        ui.colored_label(if bad { theme::BAD } else { theme::MUTED }, &self.mgr_note);
    }

    // ---------------- the open vehicle ----------------

    fn vehicle_page(&mut self, ui: &mut Ui, mut v: Vehicle) {
        let status = self.session.worker.status.load_full();
        self.mgr_saved_vin.clone_from(&v.vin);
        let conflict = status.vin_conflict(&v.vin);
        // workflow rule (SPEC.md §8.1): the identified ECU is added to the
        // vehicle definition on first contact
        if status.connected && !conflict && !status.ecu_id.is_empty() && v.ecu_id.is_empty() {
            let adopted = Vehicle {
                ecu_id: status.ecu_id.clone(),
                ..v.clone()
            };
            if let Some(Ok(saved)) = self.mgr_store.as_ref().map(|s| s.update_vehicle(adopted)) {
                v = saved;
                self.mgr_draft.ecu_id.clone_from(&v.ecu_id);
                self.mgr_note = format!("ECU ID {} added to this vehicle", v.ecu_id);
            }
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&self.mgr_vehicle_name)
                    .size(19.0)
                    .color(Color32::WHITE),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button("Open vehicle folder")
                    .on_hover_text(
                        "Tunes, logs, notes, reports and settings of this vehicle. \
                         Copy this folder to back it up or share it.",
                    )
                    .clicked()
                    && let Some(store) = &self.mgr_store
                {
                    open_folder(&store.root().join("vehicles").join(&v.id));
                }
            });
        });
        let matched = ecu_match(&status, &v);
        match matched {
            _ if conflict => {
                ui.colored_label(
                    theme::BAD,
                    "VIN mismatch. The connected ECU reports a different VIN, so logs and \
                     DTC scans are not saved here. Check for a donor ECU.",
                );
                self.vin_offers(ui);
            }
            EcuMatch::Vin => {
                ui.colored_label(theme::GOOD, "● The connected ECU belongs to this vehicle");
            }
            EcuMatch::EcuId => {
                ui.colored_label(
                    theme::GOOD,
                    "● The connected ECU matches this vehicle's ECU ID",
                );
            }
            EcuMatch::None if status.connected && !status.ecu_id.is_empty() => {
                ui.colored_label(
                    theme::BAD,
                    format!(
                        "Connected ECU {} is not this vehicle's ({}). Logs are not saved here.",
                        status.ecu_id, v.ecu_id
                    ),
                );
            }
            EcuMatch::None => {
                ui.weak("Not connected");
            }
        }
        ui.add_space(4.0);
        let mut damaged = Vec::new();
        let (tunes, logs) = self.mgr_store.as_ref().map_or_else(Default::default, |s| {
            let mut tunes = s.list_tunes(&v.id).unwrap_or_else(|e| {
                damaged.push(format!("Tunes cannot be read: {e}"));
                Vec::new()
            });
            tunes.reverse(); // newest first, even within one second
            tunes.sort_by_key(|t| std::cmp::Reverse(t.created));
            let mut logs = s.list_logs(&v.id).unwrap_or_else(|e| {
                damaged.push(format!("Logs cannot be read: {e}"));
                Vec::new()
            });
            logs.sort_by_key(|l| std::cmp::Reverse(l.created));
            (tunes, logs)
        });
        ui.horizontal(|ui| {
            for (view, label) in [
                (VehicleView::Tunes, format!("Tunes ({})", tunes.len())),
                (VehicleView::Logs, format!("Logs ({})", logs.len())),
                (VehicleView::Details, "Details".to_owned()),
            ] {
                if theme::view_tab(ui, self.mgr_view == view, &label) {
                    self.mgr_view = view;
                    self.mgr_confirm = None;
                }
            }
        });
        ui.separator();
        self.vehicle_note(ui);
        for problem in damaged {
            ui.colored_label(theme::BAD, problem);
        }
        match self.mgr_view {
            VehicleView::Tunes => self.tunes_view(ui, &v, &tunes, matched != EcuMatch::None),
            VehicleView::Logs => self.logs_view(ui, &v, &logs),
            VehicleView::Details => self.details_view(ui, &v),
        }
    }

    fn tunes_view(&mut self, ui: &mut Ui, v: &Vehicle, tunes: &[TuneRev], matched: bool) {
        ui.horizontal_wrapped(|ui| {
            if matched && self.session.worker.status.load().denso_backup.is_some() {
                let read = theme::primary_button("Read ECU and save");
                if ui
                    .add_enabled(self.can_read_ecu(), read)
                    .on_hover_text("Back up the whole ECU ROM, open it and list it here")
                    .on_disabled_hover_text(
                        "Finish live tuning and any ROM load or ECU operation first",
                    )
                    .clicked()
                {
                    self.start_ecu_read(Some(v.id.clone()));
                }
                let logging = self.session.worker.status.load().running;
                if ui
                    .add_enabled(
                        self.can_read_ecu() && !logging,
                        Button::new("Write ROM file…"),
                    )
                    .on_hover_text("Choose a ROM file, then review it before writing it to the ECU")
                    .on_disabled_hover_text(
                        "Stop logging and finish live tuning and any ROM load or ECU operation first",
                    )
                    .clicked()
                {
                    let mut dialog = rfd::FileDialog::new()
                        .add_filter("Full ROM image", &["bin"])
                        .set_title("Write a ROM file to the ECU");
                    if let Some(store) = &self.mgr_store {
                        let vehicle = store.root().join("vehicles").join(&v.id);
                        dialog = dialog.set_directory(vehicle.join("roms"));
                    }
                    if let Some(path) = dialog.pick_file() {
                        match path.to_str() {
                            Some(path) => self.start_file_write(path.to_owned()),
                            None => self.mgr_note = "Cannot use a file with this name.".into(),
                        }
                    }
                }
            }
            let open = self.session.rom.lock().unwrap().is_some();
            if ui
                .add_enabled(open, Button::new("Save open ROM here"))
                .on_hover_text("Keep a copy of the Editor's ROM, edits included")
                .on_disabled_hover_text("Open a ROM in the Editor first")
                .clicked()
            {
                self.archive_open_rom(&v.id);
            }
            if ui.button("Import file…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("ROM image", &["hex", "bin", "smw", "sgen"])
                    .set_title("Keep a ROM with this vehicle")
                    .pick_file()
            {
                let name = p.file_stem().unwrap_or_default().to_string_lossy();
                self.add_tune_rev(&v.id, &p, &name, "import");
            }
            self.folder_button(ui, &v.id, "roms");
        });
        ui.add_space(6.0);
        let open_path = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|rs| rs.doc.path.clone());
        egui::ScrollArea::vertical()
            .id_salt(("tunes", &v.id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if tunes.is_empty() {
                    ui.weak("No tunes yet. Read the ECU or import a ROM file.");
                }
                for (i, t) in tunes.iter().enumerate() {
                    if self.editing(&t.id) {
                        self.tune_editor(ui, &v.id, t);
                    } else {
                        let is_open = self
                            .mgr_store
                            .as_ref()
                            .zip(open_path.as_ref())
                            .is_some_and(|(s, open)| same_file(open, &s.tune_path(&v.id, t)));
                        self.tune_row(ui, &v.id, t, tunes.get(i + 1), is_open);
                    }
                }
            });
    }

    fn tune_row(
        &mut self,
        ui: &mut Ui,
        vid: &str,
        t: &TuneRev,
        prior: Option<&TuneRev>,
        is_open: bool,
    ) {
        let origin = match t.origin.as_str() {
            "import" => "Imported",
            "save" => "Edited",
            "read" => "Read from ECU",
            "flash" => "Written to ECU",
            "file" => "Found in folder",
            other => other,
        };
        let mut details = format!("{} · {origin} · {}", fmt_time(t.created), fmt_size(t.size));
        if !t.notes.is_empty() {
            details.push_str(&format!(" · {}", one_line(&t.notes)));
        }
        let hover = format!(
            "From {}\nROM ID {}\nSHA-256 {}",
            t.source_path,
            if t.rom_id.is_empty() { "?" } else { &t.rom_id },
            t.sha256
        );
        let tag = is_open.then_some("Open in Editor");
        ui.push_id(&t.id, |ui| {
            item_row(ui, &t.label, tag, &details, &hover, |ui| {
                let Some(path) = self.mgr_store.as_ref().map(|s| s.tune_path(vid, t)) else {
                    return;
                };
                theme::sticky_menu(ui, "…", |ui| {
                    if ui.button("Show file").clicked() {
                        show_file(&path);
                        ui.close();
                    }
                    ui.separator();
                    if theme::confirm_delete(ui, &mut self.mgr_confirm, &t.id, "Delete")
                        && let Some(s) = &self.mgr_store
                    {
                        self.mgr_note = match s.delete_tune(vid, &t.id) {
                            Ok(()) => format!("Deleted '{}'", t.label),
                            Err(e) => format!("Delete failed: {e}"),
                        };
                        self.mgr_list.refresh();
                        ui.close();
                    }
                });
                if ui
                    .button("Notes")
                    .on_hover_text("Name this tune and write notes about it")
                    .clicked()
                {
                    self.mgr_edit = Some(RowEdit {
                        id: t.id.clone(),
                        label: t.label.clone(),
                        notes: t.notes.clone(),
                    });
                }
                if ui
                    .add_enabled(prior.is_some(), Button::new("Compare"))
                    .on_hover_text("Show what changed since the tune before this one")
                    .on_disabled_hover_text("This is the oldest tune")
                    .clicked()
                    && let Some(prior) = prior
                {
                    self.rom_compare.open_archived(vid, prior, t);
                    self.tab = Tab::Editor;
                }
                if !is_open && ui.button("Open").clicked() && self.may_drop_rom_edits() {
                    self.rom_path_text = path.display().to_string();
                    self.open_editor_rom(!self.workflow.awaiting_key_cycle());
                    self.tab = Tab::Editor;
                }
            });
        });
    }

    fn editing(&self, id: &str) -> bool {
        self.mgr_edit.as_ref().is_some_and(|e| e.id == id)
    }

    /// Text fields in place of a row. True when Save was pressed.
    fn row_editor(&mut self, ui: &mut Ui, with_label: bool) -> bool {
        let mut save = false;
        let mut cancel = false;
        if let Some(edit) = &mut self.mgr_edit {
            if with_label {
                let label = egui::TextEdit::singleline(&mut edit.label).hint_text("Name");
                theme::text_field(ui, label.desired_width(f32::INFINITY));
            }
            let notes = egui::TextEdit::multiline(&mut edit.notes).hint_text("Notes");
            theme::text_field(ui, notes.desired_rows(3).desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                save = ui.add(theme::primary_button("Save")).clicked();
                cancel = ui.button("Cancel").clicked();
            });
            ui.separator();
        }
        if cancel {
            self.mgr_edit = None;
        }
        save
    }

    fn tune_editor(&mut self, ui: &mut Ui, vid: &str, t: &TuneRev) {
        if !self.row_editor(ui, true) {
            return;
        }
        let (Some(edit), Some(store)) = (self.mgr_edit.take(), &self.mgr_store) else {
            return;
        };
        let label = edit.label.trim();
        let changed = TuneRev {
            label: if label.is_empty() { &t.label } else { label }.to_owned(),
            notes: edit.notes.trim().to_owned(),
            ..t.clone()
        };
        self.mgr_note = match store.update_tune(vid, changed) {
            Ok(()) => "Tune updated".into(),
            Err(e) => format!("Update failed: {e}"),
        };
    }

    fn logs_view(&mut self, ui: &mut Ui, v: &Vehicle, logs: &[LogEntry]) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Import log…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("Log files", &["csv", "log", "rlt"])
                    .set_title("Keep a log with this vehicle")
                    .pick_file()
            {
                self.import_log(v, &p);
            }
            self.folder_button(ui, &v.id, "logs");
        });
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt(("logs", &v.id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if logs.is_empty() {
                    ui.weak("No logs yet. Recordings made with this vehicle open appear here.");
                }
                for l in logs {
                    if self.editing(&l.id) {
                        self.log_editor(ui, &v.id, l);
                    } else {
                        self.log_row(ui, &v.id, l);
                    }
                }
            });
    }

    fn log_row(&mut self, ui: &mut Ui, vid: &str, l: &LogEntry) {
        let name = Path::new(&l.source_path)
            .file_name()
            .map_or_else(|| l.file.clone(), |s| s.to_string_lossy().to_string());
        let mut details = format!("{} · {}", fmt_time(l.created), fmt_size(l.size));
        if !l.note.is_empty() {
            details.push_str(&format!(" · {}", one_line(&l.note)));
        }
        let hover = format!(
            "From {}\nFiled under ECU {}",
            l.source_path,
            if l.ecu_id.is_empty() { "?" } else { &l.ecu_id }
        );
        ui.push_id(&l.id, |ui| {
            item_row(ui, &name, None, &details, &hover, |ui| {
                let Some(path) = self.mgr_store.as_ref().map(|s| s.log_path(vid, l)) else {
                    return;
                };
                theme::sticky_menu(ui, "…", |ui| {
                    if ui.button("Edit note").clicked() {
                        self.mgr_edit = Some(RowEdit {
                            id: l.id.clone(),
                            label: String::new(),
                            notes: l.note.clone(),
                        });
                        ui.close();
                    }
                    if ui.button("Show file").clicked() {
                        show_file(&path);
                        ui.close();
                    }
                    ui.separator();
                    if theme::confirm_delete(ui, &mut self.mgr_confirm, &l.id, "Delete")
                        && let Some(s) = &self.mgr_store
                    {
                        self.mgr_note = match s.delete_log(vid, &l.id) {
                            Ok(()) => format!("Deleted {name}"),
                            Err(e) => format!("Delete failed: {e}"),
                        };
                        self.mgr_list.refresh();
                        ui.close();
                    }
                });
                if ui.button("Compare").clicked() {
                    self.start_log_overlay(vec![path.clone()]);
                }
                if ui
                    .button("View")
                    .on_hover_text("Open in Telemetry")
                    .clicked()
                {
                    self.tab = Tab::Telemetry;
                    self.start_log_load(path);
                }
            });
        });
    }

    fn log_editor(&mut self, ui: &mut Ui, vid: &str, l: &LogEntry) {
        if !self.row_editor(ui, false) {
            return;
        }
        let (Some(edit), Some(store)) = (self.mgr_edit.take(), &self.mgr_store) else {
            return;
        };
        let changed = LogEntry {
            note: edit.notes.trim().to_owned(),
            ..l.clone()
        };
        self.mgr_note = match store.update_log(vid, changed) {
            Ok(()) => "Note updated".into(),
            Err(e) => format!("Update failed: {e}"),
        };
    }

    fn folder_button(&self, ui: &mut Ui, vid: &str, folder: &str) {
        if ui.button("Open folder").clicked()
            && let Some(store) = &self.mgr_store
        {
            open_folder(&store.root().join("vehicles").join(vid).join(folder));
        }
    }

    fn details_view(&mut self, ui: &mut Ui, v: &Vehicle) {
        egui::ScrollArea::vertical()
            .id_salt(("details", &v.id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.ecu_report(ui, v);
                let d = &mut self.mgr_draft;
                field_grid(
                    ui,
                    vec![
                        ("Make", &mut d.make),
                        ("Model", &mut d.model),
                        ("Year", &mut d.year),
                        ("Owner", &mut d.owner),
                        ("Mileage", &mut d.mileage),
                        ("VIN", &mut d.vin),
                        ("ROM ID", &mut d.rom_id),
                        ("ECU ID", &mut d.ecu_id),
                    ],
                );
                self.open_rom_id_button(ui, v);
                for (label, text) in [
                    ("Modifications, one per line", &mut self.mgr_draft.mods),
                    ("Notes", &mut self.mgr_draft.notes),
                ] {
                    ui.weak(label);
                    theme::text_field(
                        ui,
                        egui::TextEdit::multiline(text)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                }
                let changed = VehicleDraft::from_v(v) != self.mgr_draft;
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(changed, theme::primary_button("Save"))
                        .clicked()
                    {
                        self.save_details(v);
                    }
                    if changed && ui.button("Discard changes").clicked() {
                        self.mgr_draft = VehicleDraft::from_v(v);
                        self.mgr_note.clear();
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::confirm_delete(
                            ui,
                            &mut self.mgr_confirm,
                            &v.id,
                            "Delete vehicle…",
                        ) {
                            self.delete_vehicle(&v.id);
                        }
                        if self.mgr_confirm.as_ref() == Some(&v.id) {
                            ui.colored_label(theme::BAD, "This removes all its tunes and logs.");
                        }
                    });
                });
            });
    }

    /// What the connected ECU says about itself, ready to copy in.
    fn ecu_report(&mut self, ui: &mut Ui, v: &Vehicle) {
        let status = self.session.worker.status.load_full();
        if !status.connected || status.vin_conflict(&v.vin) {
            return;
        }
        let mut lines = Vec::new();
        if !status.ecu_id.is_empty() {
            lines.push(format!("ECU ID {}", status.ecu_id));
        }
        if let Some(info) = &status.vehicle_info {
            lines.push(match &info.vin {
                Ok(vin) => format!("VIN {vin}"),
                Err(reason) => format!("VIN not available ({reason})"),
            });
            if !info.calibration_ids.is_empty() {
                let ids = info.calibration_ids.join(", ");
                lines.push(format!("Calibration IDs {ids}"));
            }
            if !info.cvns.is_empty() {
                lines.push(format!("CVNs {}", info.cvns.join(", ")));
            }
        }
        if lines.is_empty() {
            return;
        }
        egui::Frame::new()
            .fill(theme::SIDE)
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("The connected ECU reports");
                    ui.label(lines.join(" · "));
                    let d = &mut self.mgr_draft;
                    let vin = status.reported_vin().unwrap_or(&d.vin).to_owned();
                    let news = vin != d.vin || status.ecu_id != d.ecu_id;
                    if ui
                        .add_enabled(news, Button::new("Fill in from ECU"))
                        .on_hover_text("Check the values, then press Save")
                        .clicked()
                    {
                        d.vin = vin;
                        d.ecu_id.clone_from(&status.ecu_id);
                    }
                });
            });
        ui.add_space(6.0);
    }

    /// One click takes the ID of an identified ROM that is open in the Editor.
    fn open_rom_id_button(&mut self, ui: &mut Ui, v: &Vehicle) {
        let id = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|rs| rs.confirmed_id())
            .unwrap_or_default();
        if id.is_empty() || id.eq_ignore_ascii_case(&self.mgr_draft.rom_id) {
            return;
        }
        if ui.button(format!("Use open ROM's ID ({id})")).clicked() {
            // Saved at once, also over another ID. Other edits stay a draft.
            let Some(store) = &self.mgr_store else { return };
            let id = id.to_ascii_uppercase();
            let saved = store.saved_vehicle(&v.id).and_then(|mut now| {
                now.rom_id.clone_from(&id);
                store.update_vehicle(now)
            });
            self.mgr_note = match saved {
                Ok(_) => format!("ROM ID {id} saved"),
                Err(e) => format!("ROM ID not saved: {e}"),
            };
            self.mgr_draft.rom_id = id;
        }
    }

    fn save_details(&mut self, v: &Vehicle) {
        let v = self.follow_saved().unwrap_or_else(|| v.clone());
        let Some(store) = &self.mgr_store else { return };
        match store.update_vehicle(self.mgr_draft.clone().onto(v)) {
            Ok(saved) => {
                self.mgr_saved_vin.clone_from(&saved.vin);
                self.mgr_vehicle_name = vehicle_name(&saved);
                self.mgr_draft = VehicleDraft::from_v(&saved);
                self.mgr_draft_base = self.mgr_draft.clone();
                self.mgr_list.refresh();
                self.mgr_note = "Details saved".into();
            }
            Err(e) => self.mgr_note = format!("Save failed: {e}"),
        }
    }

    fn delete_vehicle(&mut self, vid: &str) {
        let Some(store) = &self.mgr_store else { return };
        self.mgr_list.refresh();
        match store.delete_vehicle(vid) {
            Ok(()) => {
                self.mgr_vehicle = None;
                self.mgr_vehicle_name.clear();
                self.mgr_saved_vin.clear();
                self.mgr_draft = VehicleDraft::default();
                self.mgr_note = "Vehicle deleted".into();
                self.save_manager_cfg();
            }
            Err(e) => self.mgr_note = format!("Delete failed: {e}"),
        }
    }
}

/// Name over a status line, filling the width of the list.
fn vehicle_row(
    ui: &mut Ui,
    selected: bool,
    name: &str,
    sub: &str,
    sub_color: Color32,
) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 42.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    if selected {
        ui.painter()
            .rect_filled(rect, 3.0, ui.visuals().selection.bg_fill);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 3.0, theme::BUTTON);
    }
    let inner = egui::UiBuilder::new()
        .max_rect(rect.shrink2(egui::vec2(8.0, 3.0)))
        .layout(Layout::top_down(Align::Min));
    let ui = &mut ui.new_child(inner);
    ui.spacing_mut().item_spacing.y = 1.0;
    // Not selectable text: the whole row is one button.
    let line = |text: RichText| egui::Label::new(text).truncate().selectable(false);
    ui.add(line(RichText::new(name).color(Color32::WHITE)));
    ui.add(line(RichText::new(sub).size(12.0).color(sub_color)));
    response
}
