use std::sync::{Arc, mpsc};
use std::time::Duration;

use rt_agent::{hub::Session, registry};
use rt_comms::{phy::Transport, ssm_can::denso_backup::BackupProfile};
use serde_json::{Value, json};

use rt_comms::kernels::CATALOG;

/// A finished read or write.
const SUCCESS: egui::Color32 = egui::Color32::from_rgb(70, 200, 120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Bundled(usize),
    External,
}

impl Choice {
    fn of(profile: BackupProfile) -> Self {
        CATALOG
            .iter()
            .position(|k| k.profile == Some(profile))
            .map_or(Self::External, Self::Bundled)
    }

    /// Every kernel that fits the connected ECU, the proven one first.
    fn compatible(status: &rt_core::snapshot::WorkerStatus) -> Vec<Self> {
        if !status.connected || status.mock_flash_backup {
            return Vec::new();
        }
        BackupProfile::ALL
            .into_iter()
            .filter(|p| p.matches_target(status.denso_backup))
            .map(Self::of)
            .collect()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bundled(i) => CATALOG[i].label,
            Self::External => "SH7058 · ISO 15765 · Verified local read/write",
        }
    }

    fn profile(self) -> Option<BackupProfile> {
        match self {
            Self::Bundled(i) => CATALOG[i].profile,
            Self::External => Some(BackupProfile::Sh7058DensoCan1MiB),
        }
    }
}

#[derive(Default)]
pub(super) struct FlashBackupPanel {
    // read over a flash kernel
    staged_epoch: Option<u64>,
    staged_live: bool,
    physical_connection: Option<(u64, u64)>,
    destination_error: Option<String>,
    choice: Option<Choice>,
    kernel_filter: String,
    selection_target: Option<(u64, String, Option<&'static str>)>,
    selection_error: Option<String>,
    /// why the detected kernel can read this ECU but not write it
    write_blocked: Option<String>,
    physical_confirmed: bool,
    physical_path: String,
    physical_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    physical_result: Option<Result<Value, String>>,

    // write over a flash kernel (SPEC §14, always gated)
    write_connection: Option<(u64, u64)>,
    write_image: String,
    write_sha: Option<String>,
    /// SHA-256 of the image of the last dry run or write
    write_tried: Option<String>,
    write_sha_pending: Option<mpsc::Receiver<String>>,
    write_confirmed: bool,
    write_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    write_result: Option<Result<Value, String>>,
}

impl FlashBackupPanel {
    /// Reading and writing on one page, for tests.
    #[cfg(test)]
    pub(super) fn show_status(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
    ) {
        self.kernel_menu(ui, status);
        self.show_physical(ui, session, status);
        self.show_write(ui, session, status);
    }

    fn select_kernel(&mut self, choice: Option<Choice>) {
        self.choice = choice;
        self.physical_confirmed = false;
        self.write_confirmed = false;
        self.selection_error = choice
            .and_then(Choice::profile)
            .and_then(|p| p.check_kernel().err())
            .map(|e| e.to_string());
    }

    fn selected_profile(&self, status: &rt_core::snapshot::WorkerStatus) -> Option<BackupProfile> {
        let profile = self.choice?.profile()?;
        (self.selection_error.is_none()
            && status.connected
            && !status.mock_flash_backup
            && profile.matches_target(status.denso_backup))
        .then_some(profile)
    }

    fn sync_target(&mut self, status: &rt_core::snapshot::WorkerStatus) {
        let target = status.connected.then(|| {
            (
                status.connection_epoch,
                status.ecu_id.clone(),
                status.denso_backup.filter(|_| !status.mock_flash_backup),
            )
        });
        if target != self.selection_target {
            self.selection_target = target;
            self.kernel_filter.clear();
            let detected = BackupProfile::detect_kernel(
                status
                    .denso_backup
                    .filter(|_| status.connected && !status.mock_flash_backup),
            );
            self.select_kernel(detected.as_ref().map(|k| Choice::of(k.profile)));
            self.write_blocked = detected.and_then(|k| k.write_blocked);
        }
    }

    fn kernel_menu(&mut self, ui: &mut egui::Ui, status: &rt_core::snapshot::WorkerStatus) {
        self.sync_target(status);
        ui.heading("Flash kernel");
        let fitting = Choice::compatible(status);
        if status.connected && !status.ecu_id.is_empty() {
            ui.label(format!("Connected ECU · {}", status.ecu_id));
            if fitting.is_empty() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "This ECU cannot be read or written. {}",
                        status.flash_method
                    ),
                );
            } else {
                ui.label(format!(
                    "Detected {}. RLiveTuner chose the kernel for it.",
                    status.flash_method
                ));
            }
        } else {
            ui.label("Connect the ECU and RLiveTuner detects the kernel it needs. The list below is for reference.");
        }
        let mut choice = self.choice;
        ui.add_enabled_ui(
            self.physical_pending.is_none() && self.write_pending.is_none(),
            |ui| {
                egui::ComboBox::from_id_salt("ecu_kernel")
                    .selected_text(choice.map_or("Choose a kernel…", Choice::label))
                    .width(ui.available_width().min(430.0))
                    .height(350.0)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show_ui(ui, |ui| {
                        if fitting.is_empty() {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.kernel_filter)
                                    .hint_text("Filter by vehicle example, processor or transport")
                                    .desired_width(ui.available_width()),
                            );
                        }
                        let query = self.kernel_filter.trim().to_ascii_lowercase();
                        let matches = |label: &str, examples: &str| {
                            let text = format!("{label} {examples}").to_ascii_lowercase();
                            query.split_whitespace().all(|term| text.contains(term))
                        };
                        if fitting.is_empty()
                            && ui
                                .selectable_value(&mut choice, None, "No selection")
                                .clicked()
                        {
                            ui.close();
                        }
                        for (i, k) in CATALOG.iter().enumerate() {
                            if !fitting.is_empty() && !fitting.contains(&Choice::Bundled(i)) {
                                continue;
                            }
                            if !matches(k.label, k.examples) {
                                continue;
                            }
                            let mode = match k.profile {
                                Some(p) if p.spec().writable => "Read and write",
                                Some(_) => "Bundled read",
                                None => "Reference",
                            };
                            if ui
                                .selectable_value(
                                    &mut choice,
                                    Some(Choice::Bundled(i)),
                                    format!("{} · {mode}", k.label),
                                )
                                .on_hover_text(k.examples)
                                .clicked()
                            {
                                ui.close();
                            }
                        }
                        if (fitting.is_empty() || fitting.contains(&Choice::External))
                            && matches(
                                Choice::External.label(),
                                "Legacy Liberty Forester Impreza WRX STI A2TB000N 52125A5007",
                            )
                            && ui
                                .selectable_value(
                                    &mut choice,
                                    Some(Choice::External),
                                    Choice::External.label(),
                                )
                                .clicked()
                        {
                            ui.close();
                        }
                    });
            },
        );
        if choice != self.choice {
            self.kernel_filter.clear();
            self.select_kernel(choice);
        }
        match choice {
            Some(Choice::Bundled(i)) => {
                let k = &CATALOG[i];
                ui.monospace(format!("{} · {} bytes", k.filename, k.size()))
                    .on_hover_text(k.sha256);
                if fitting.is_empty() {
                    ui.label(format!("Vehicle examples only · {}", k.examples));
                }
                let message = match k.profile {
                    None => "Reference only. RLiveTuner has no protocol for this kernel yet.",
                    Some(p) if p.spec().transport == Transport::KLine => {
                        "Flashing over K-Line has only been tested with a simulated ECU. Read the ECU first, then do a dry run, and have another way to recover it."
                    }
                    Some(_) => {
                        "This build has not been tested on hardware, so it can only read. Its output cannot be used for automatic restore."
                    }
                };
                ui.colored_label(ui.visuals().warn_fg_color, message);
                if let Some(why) = self.write_blocked.as_ref().filter(|_| !fitting.is_empty()) {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("Writing is not available. {why}"),
                    );
                }
            }
            Some(Choice::External) => {
                if self.selection_error.is_none() {
                    ui.label("Kernel file verified. It can read and write.");
                    if !fitting.is_empty() && !rt_core::flash_method::write_tested(&status.ecu_id) {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "Writing has not been tested on this ECU ID with RLiveTuner. Read the ECU first, then do a dry run, and have another way to recover it.",
                        );
                    }
                }
            }
            None => {
                if fitting.is_empty() && !status.connected {
                    ui.label("Model year alone cannot identify a kernel.");
                }
            }
        }
        if let Some(error) = &self.selection_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    pub(super) fn poll_write(&mut self) {
        if let Some(rx) = &self.write_pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.write_pending = None;
                    self.write_result = Some(result);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.write_pending = None;
                    self.write_result = Some(Err("Write worker did not return a result.".into()));
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
    }

    pub(super) fn poll_read(&mut self) -> Option<Value> {
        if let Some(rx) = &self.physical_pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.physical_pending = None;
                    let opened = result.as_ref().ok().cloned();
                    self.physical_result = Some(result);
                    self.physical_confirmed = false;
                    if opened.is_some() {
                        self.physical_path.clear();
                    }
                    return opened;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.physical_pending = None;
                    self.physical_result =
                        Some(Err("Physical backup worker did not return a result.".into()));
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        None
    }

    pub(super) fn busy(&self) -> bool {
        self.physical_pending.is_some() || self.write_pending.is_some()
    }

    pub(super) fn editor_read(&mut self, ui: &mut egui::Ui, session: &Arc<Session>) {
        let status = session.worker.status.load_full();
        self.kernel_menu(ui, &status);
        self.show_physical(ui, session, &status);
    }

    pub(super) fn begin_editor_read(&mut self) {
        self.physical_confirmed = false;
        self.physical_result = None;
        self.physical_connection = None;
        self.physical_path.clear();
    }

    fn refresh_destination(&mut self, session: &Session, status: &rt_core::snapshot::WorkerStatus) {
        let target = (status.connected && status.denso_backup.is_some())
            .then(|| (status.connection_epoch, session.vehicle_epoch()));
        if self.physical_connection == target {
            return;
        }
        self.physical_connection = target;
        self.physical_confirmed = false;
        self.physical_path.clear();
        self.destination_error = None;
        if target.is_none() {
            return;
        }
        let id = &status.ecu_id;
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return;
        }
        let dir = session.vehicle_rom_dir(status).and_then(|dir| {
            if let Some(dir) = dir {
                return Ok(dir);
            }
            let root = session.store_root.lock().unwrap().clone();
            let dir = root.join("unfiled").join("roms");
            std::fs::create_dir_all(&dir)
                .and_then(|_| std::path::absolute(dir))
                .map_err(|e| format!("Cannot prepare unfiled ROM folder: {e}"))
        });
        match dir {
            Ok(dir) => {
                let time = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
                self.physical_path = dir
                    .join(format!("{id}-{time}.ecu-flash.bin"))
                    .display()
                    .to_string();
            }
            Err(e) => self.destination_error = Some(e),
        }
    }

    pub(super) fn editor_write(&mut self, ui: &mut egui::Ui, session: &Arc<Session>) {
        let status = session.worker.status.load_full();
        self.kernel_menu(ui, &status);
        self.show_write(ui, session, &status);
    }

    /// Select a ROM file to write as it is.
    pub(super) fn choose_image(&mut self, path: String) {
        self.staged_epoch = None;
        self.write_confirmed = false;
        self.write_result = None;
        self.write_image = path;
        self.hash_selected_image();
    }

    pub(super) fn stage_editor_image(&mut self, path: String, sha: String, epoch: u64, live: bool) {
        self.write_sha_pending = None;
        self.write_image = path;
        self.write_sha = Some(sha);
        self.staged_epoch = Some(epoch);
        self.staged_live = live;
        self.write_result = None;
        self.write_confirmed = false;
    }

    /// Full-ECU read with a kernel in ECU RAM (the FastECU method). It never
    /// programs the flash. The application stays down until the ignition is
    /// cycled afterwards.
    fn show_physical(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
    ) {
        let physical = status.connected && status.denso_backup.is_some();
        self.refresh_destination(session, status);
        ui.separator();
        ui.heading("Full ECU backup (physical, read-only)");
        ui.label(
            "Reads the whole ROM. This loads the kernel into the ECU's RAM and does not program its flash. \
             The engine cannot run until you cycle the ignition afterwards.",
        );
        let profile = self.selected_profile(status);
        if !physical {
            ui.label("Not available for this connection.");
        } else if let Some(error) = &self.destination_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.button("Refresh vehicle folder").clicked() {
                self.physical_connection = None;
            }
        } else if let Some(profile) = profile {
            ui.add_enabled_ui(!self.busy() && !status.running, |ui| {
                self.backup_form(ui, session, status, profile)
            });
            if status.running {
                ui.label("Stop logging before starting a physical ECU backup.");
            }
        }
        if physical && profile.is_none() {
            ui.label("Select a compatible kernel above to enable reading.");
        }
        if self.physical_pending.is_some() {
            backup_progress(ui, session);
        }
        match &self.physical_result {
            Some(Ok(report)) => backup_report(ui, report),
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            None => {}
        }
    }

    /// Where the backup goes, the confirmation, and the Read button.
    fn backup_form(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
        profile: BackupProfile,
    ) {
        ui.horizontal(|ui| {
            let current = std::path::Path::new(&self.physical_path);
            if ui.button("Choose destination…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_directory(current.parent().unwrap_or(std::path::Path::new(".")))
                    .set_file_name(
                        current
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("ecu.ecu-flash.bin"),
                    )
                    .save_file()
            {
                if let Some(path) = path.to_str() {
                    self.physical_path = path.to_owned();
                    self.physical_confirmed = false;
                } else {
                    self.physical_result =
                        Some(Err("Choose a backup path representable as text.".into()));
                }
            }
        });
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.physical_path)
                    .desired_width(f32::INFINITY)
                    .hint_text("Absolute path ending in .ecu-flash.bin"),
            )
            .changed()
        {
            self.physical_confirmed = false;
        }
        ui.checkbox(
            &mut self.physical_confirmed,
            "The car is parked with the ignition on and the engine off, and logging is stopped. I will leave the ignition on until the read finishes, then cycle it and reconnect.",
        );
        if ui
            .add_enabled(
                self.physical_confirmed && !self.physical_path.trim().is_empty(),
                egui::Button::new("Read full ECU flash"),
            )
            .clicked()
        {
            let args = json!({
                "profile": profile.spec().name,
                "path": self.physical_path,
                "expected_ecu_id": status.ecu_id,
                "connection_epoch": status.connection_epoch,
            });
            let (tx, rx) = mpsc::channel();
            let session = session.clone();
            std::thread::spawn(move || {
                let _ = tx.send(registry::call(&session, "backup_ecu_flash", &args, "ui"));
            });
            self.physical_result = None;
            self.physical_pending = Some(rx);
            ui.ctx().request_repaint();
        }
    }

    /// Full-ECU WRITE over the DensoCAN kernel path (SPEC §14). The
    /// registry/worker re-apply every gate; this panel only assembles
    /// the request and surfaces the same gates as visible state.
    fn show_write(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
    ) {
        let writable = self
            .selected_profile(status)
            .is_some_and(|p| p.spec().writable);
        let write_connection = writable.then(|| (status.connection_epoch, session.vehicle_epoch()));
        if write_connection != self.write_connection {
            self.write_confirmed = false;
            self.write_connection = write_connection;
        }
        self.poll_image_hash(ui.ctx());
        ui.separator();
        ui.heading("Write ECU flash");
        ui.label(
            "Writes the blocks that differ, then reads the whole flash back to verify it. \
             Save a backup first: it is what you restore if a write fails.",
        );
        self.write_verdict(ui, status.write_unfinished);
        ui.separator();
        if write_connection.is_none() {
            ui.label("Writing needs a connected ECU and a kernel that can write. See the kernel notes above.");
            return;
        }
        backup_record(ui, status.denso_last_backup.as_ref());
        if let Some(why) = session.backup_mismatch(status) {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("This backup cannot be restored if a write fails. {why}"),
            );
        }
        ui.add_enabled_ui(!self.busy() && !status.running, |ui| {
            self.write_form(ui, session, status)
        });
        if status.running {
            ui.label("Stop logging before any flash write.");
        }
        if self.write_pending.is_some() {
            write_progress(ui, session);
        }
    }

    /// Pick up the selected image's SHA-256 from its background thread.
    fn poll_image_hash(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.write_sha_pending {
            match rx.try_recv() {
                Ok(sha) => {
                    self.write_sha_pending = None;
                    self.write_sha = Some(sha);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.write_sha_pending = None;
                    self.write_sha = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(50))
                }
            }
        }
    }

    /// The latched verdict renders BEFORE the connection gate: every
    /// kernel phase suspends the app ECU, so right after a backup or
    /// write the link briefly looks dead and the section used to
    /// short-circuit to "Not available" — the operator never got to
    /// see whether the operation succeeded (bench 2026-12-04). The
    /// verdict stays up until dismissed or replaced by the next run.
    fn write_verdict(&mut self, ui: &mut egui::Ui, unfinished: bool) {
        let Some(result) = &self.write_result else {
            return;
        };
        ui.separator();
        match result {
            Ok(report) => write_report(ui, report),
            Err(error) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    egui::RichText::new(error).strong(),
                );
                if unfinished {
                    ui.label(
                        "If the kernel is still resident, do NOT power-cycle: retry or \
                         restore the fresh backup over the bus first.",
                    );
                }
            }
        }
        if ui.button("Dismiss").clicked() {
            self.write_result = None;
        }
    }

    /// The image to write, the confirmation, and the dry-run and write buttons.
    fn write_form(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
    ) {
        if ui.button("Choose image…").clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_file_name("image.ecu-flash.bin")
                .pick_file()
            && let Some(path) = path.to_str()
        {
            self.choose_image(path.to_owned());
        }
        if self.staged_epoch.is_some() {
            ui.label("Prepared from the editor. If you make further edits, prepare a new image.");
            ui.monospace(&self.write_image);
        } else {
            let path = ui.add(
                egui::TextEdit::singleline(&mut self.write_image)
                    .desired_width(f32::INFINITY)
                    .hint_text("Absolute path to a full flash image"),
            );
            if path.changed() {
                self.write_confirmed = false;
                self.write_sha = None;
                self.write_sha_pending = None;
            }
            if path.lost_focus() && self.write_sha.is_none() && !self.write_image.is_empty() {
                self.hash_selected_image();
            }
        }
        match &self.write_sha {
            Some(sha) => ui.monospace(format!("Image SHA-256: {sha}")),
            None if self.write_sha_pending.is_some() => ui.label("Hashing image…"),
            None => ui.label(""),
        };
        ui.checkbox(
            &mut self.write_confirmed,
            "The car is parked with the ignition on and the engine off, and a battery charger or \
             maintainer is connected. I will leave the ignition on, the cable in and the computer \
             awake until the write is verified. Without a backup I cannot restore the old ROM.",
        );
        let current = self
            .staged_epoch
            .is_none_or(|e| e == status.connection_epoch);
        if !current {
            ui.label(
                "Connection changed. Prepare the ROM again or explicitly choose the saved image.",
            );
        }
        let ready = current && self.write_sha.is_some() && !self.write_image.trim().is_empty();
        if ui
            .add_enabled(ready, egui::Button::new("Dry run (flash untouched)"))
            .clicked()
        {
            self.start_write(session, status, true);
        }
        if ui
            .add_enabled(
                ready && self.write_confirmed,
                egui::Button::new(egui::RichText::new("WRITE ECU FLASH (real)").strong())
                    .fill(ui.visuals().error_fg_color.linear_multiply(0.35)),
            )
            .clicked()
        {
            self.start_write(session, status, false);
        }
    }

    fn hash_selected_image(&mut self) {
        let (tx, rx) = mpsc::channel();
        let path = self.write_image.clone();
        self.write_sha = None;
        self.write_sha_pending = Some(rx);
        std::thread::spawn(move || {
            if let Ok(bytes) = std::fs::read(path) {
                let _ = tx.send(rt_core::sha256_hex(&bytes));
            }
        });
    }

    fn start_write(
        &mut self,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
        dry_run: bool,
    ) {
        // The RAM tables cannot be read again while the flash kernel runs. The
        // image was checked against them before the attempt that failed.
        let retry = status.write_unfinished
            && self.write_sha.is_some()
            && self.write_sha == self.write_tried
            && self.staged_epoch == Some(status.connection_epoch);
        if let Some(epoch) = self.staged_epoch {
            let ram = session.worker.ramtune.load_full();
            let current = epoch == status.connection_epoch
                && (retry
                    || !self.staged_live
                    || (ram.for_connection(status) && ram.directory_verified()))
                && session.rom.lock().unwrap().as_ref().is_some_and(|rs| {
                    self.write_sha
                        .as_ref()
                        .is_some_and(|sha| rt_core::matches_sha256(&rs.doc.image, sha))
                        && (retry
                            || !ram.for_connection(status)
                            || !ram.supported
                            || (ram.directory_verified()
                                && ram.tables.iter().all(|t| {
                                    !t.pending()
                                        && (!t.allocated
                                            || t.live.as_ref().is_some_and(|bytes| {
                                                let start = t.rom_addr as usize;
                                                rs.doc.image.get(start..start + bytes.len())
                                                    == Some(bytes.as_slice())
                                            }))
                                })))
                });
            if !current {
                self.write_confirmed = false;
                self.write_sha = None;
                self.write_result = Some(Err(if retry {
                    "The ROM in the Editor changed after this image was prepared. To write the prepared image anyway, choose its file again."
                } else {
                    "Editor, ECU or live tables changed. Prepare a new revision before writing."
                }
                .into()));
                return;
            }
        }
        // Also for a dry run: if it finds the flash changed, this image is
        // what repairs it.
        self.write_tried.clone_from(&self.write_sha);
        let args = serde_json::json!({
            "profile": status.denso_backup,
            "path": self.write_image,
            "expected_image_sha256": self.write_sha,
            "expected_ecu_id": status.ecu_id,
            "connection_epoch": status.connection_epoch,
            "dry_run": dry_run,
        });
        let (tx, rx) = mpsc::channel();
        let session = session.clone();
        std::thread::spawn(move || {
            let _ = tx.send(registry::call(&session, "flash_ecu_image", &args, "ui"));
        });
        self.write_result = None;
        self.write_pending = Some(rx);
        self.write_confirmed = false;
    }
}

/// Page count of the read in progress.
fn backup_progress(ui: &mut egui::Ui, session: &Session) {
    use std::sync::atomic::Ordering::Relaxed;
    let progress = session
        .denso_backup_progress
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(progress) = progress {
        let phase = rt_comms::ssm_can::denso_backup::phase_name(progress.phase.load(Relaxed));
        let done = progress.pages_done.load(Relaxed);
        let total = progress.pages_total.load(Relaxed);
        ui.label(format!(
            "{phase} — {done}/{} pages",
            if total == 0 { "?" } else { "" },
        ));
        if total > 0 {
            let bar = egui::ProgressBar::new(done as f32 / total as f32)
                .text(format!("{done} / {total} pages"));
            ui.add(bar);
        }
    } else {
        ui.label("Starting physical ECU backup…");
    }
}

fn backup_report(ui: &mut egui::Ui, report: &Value) {
    // Latched across the kernel-resident dropout window like the
    // write verdict: green bold = the read itself succeeded.
    ui.colored_label(
        SUCCESS,
        egui::RichText::new(if report["profile"] == BackupProfile::BUNDLED_READ {
            "Experimental read saved. Ineligible for automatic restore."
        } else {
            "BACKUP COMPLETE — full ECU image read and verified on disk"
        })
        .strong(),
    );
    ui.label(format!(
        "Saved full ECU backup ({} bytes, profile {}).",
        report["size"].as_u64().unwrap_or(0),
        report["profile"].as_str().unwrap_or_default()
    ));
    ui.label(report["path"].as_str().unwrap_or_default());
    if let Some(path) = report["archive_path"].as_str() {
        ui.label(format!("Vehicle copy: {path}"));
    }
    if let Some(error) = report["archive_error"].as_str() {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    ui.monospace(format!(
        "SHA-256: {}",
        report["sha256"].as_str().unwrap_or_default()
    ));
    ui.label(
        "Power-cycle the ECU (ignition off, then on) to restore the application, \
         then reconnect.",
    );
}

/// A finished dry run or write.
fn write_report(ui: &mut egui::Ui, report: &Value) {
    let dry = report["dry_run"].as_bool().unwrap_or(true);
    let changed = report["changed_before"].as_u64().unwrap_or(0);
    // run() only returns Ok when the post-run re-diff
    // invariant held, so this branch IS the success signal.
    let verdict = if dry {
        format!(
            "DRY RUN PASSED — full pipeline incl. erase ran in kernel DISABLE \
             mode; flash untouched ({changed} block(s) would change)"
        )
    } else {
        format!(
            "WRITE COMPLETE — block CRCs and full byte readback matched \
             ({changed} block(s) were written)"
        )
    };
    ui.colored_label(SUCCESS, egui::RichText::new(verdict).strong());
    ui.label(format!(
        "{} complete: {} block(s) changed before, {} after; VBATT {:.2} V; consistent={}",
        if dry { "Dry run" } else { "WRITE" },
        report["changed_before"].as_u64().unwrap_or(0),
        report["changed_after"].as_u64().unwrap_or(0),
        report["vbat_volts"].as_f64().unwrap_or(0.0),
        report["consistent"].as_bool().unwrap_or(false),
    ));
    ui.monospace(format!(
        "image SHA-256: {}",
        report["image_sha256"].as_str().unwrap_or_default()
    ));
    if let Some(hash) = report["readback_sha256"].as_str() {
        ui.monospace(format!("Readback SHA-256: {hash}"));
    }
    if let Some(repair) = report["checksum_repair"].as_object() {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            format!(
                "{} checksums corrected in memory, the first from {} to {} (source file unchanged)",
                repair["count"],
                repair["stored"].as_str().unwrap_or_default(),
                repair["required"].as_str().unwrap_or_default(),
            ),
        );
    }
    if let Some(error) = report["vehicle_copy_error"].as_str() {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            format!("The image was not kept with the vehicle: {error}"),
        );
    }
    ui.label(report["ecu_power_cycle"].as_str().unwrap_or_default());
}

/// The backup record survives reconnects ON PURPOSE: the
/// backup's kernel upload suspends the app, so disconnect +
/// reconnect is the required flow before a write.
fn backup_record(ui: &mut egui::Ui, backup: Option<&rt_core::snapshot::BackupRecord>) {
    match backup {
        Some(b) => {
            let age_min = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
                .saturating_sub(b.unix_ms))
                / 60_000;
            ui.label(format!(
                "Recorded backup (survives reconnect): {} bytes, {} min ago, SHA-256 {}",
                b.size, age_min, b.sha256
            ))
        }
        None => ui.colored_label(
            ui.visuals().warn_fg_color,
            "No full backup recorded — writing is allowed, but leaves NO on-bus recovery \
             source (restore needs a backup). Recommended: read the ECU first.",
        ),
    };
}

/// Blocks written, or bytes read back, by the write in progress.
fn write_progress(ui: &mut egui::Ui, session: &Session) {
    use std::sync::atomic::Ordering::Relaxed;
    let progress = session
        .denso_write_progress
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(progress) = progress {
        let phase = rt_comms::ssm_can::denso_write::write_phase_name(progress.phase.load(Relaxed));
        let blocks_done = progress.blocks_done.load(Relaxed);
        let blocks_total = progress.blocks_total.load(Relaxed);
        let bytes_done = progress.bytes_done.load(Relaxed);
        if progress.phase.load(Relaxed) == rt_comms::ssm_can::denso_write::W_PHASE_READBACK {
            let total = progress.bytes_total.load(Relaxed).max(1);
            ui.label(format!(
                "Resident kernel readback — {bytes_done} / {total} bytes"
            ));
            ui.add(egui::ProgressBar::new(bytes_done as f32 / total as f32));
            return;
        }
        ui.label(format!(
            "{phase} — block {blocks_done}/{blocks_total}, {bytes_done} bytes"
        ));
        if blocks_total > 0 {
            let bar = egui::ProgressBar::new(blocks_done as f32 / blocks_total as f32)
                .text(format!("{blocks_done} / {blocks_total} blocks"));
            ui.add(bar);
        }
    } else {
        ui.label("Starting flash write…");
    }
}

#[cfg(test)]
mod kernel_tests {
    use super::*;

    #[test]
    fn read_destination_tracks_vehicle_store_and_identity() {
        use rt_core::{
            snapshot::{VehicleInfo, WorkerStatus},
            tunestore::Store,
        };
        use std::path::Path;
        let root = std::env::temp_dir().join(format!("rt-read-dir-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let session = Session::start(30, None);
        *session.store_root.lock().unwrap() = root.clone();
        let mut panel = FlashBackupPanel::default();
        let mut status = WorkerStatus {
            connected: true,
            ecu_id: "52125A5007".into(),
            denso_backup: Some(BackupProfile::NAME_SH7058),
            ..Default::default()
        };
        let a = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
        let mut b = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
        b.ecu_id = status.ecu_id.clone();
        b.vin = "12345678901234567".into();
        let b = store.update_vehicle(b).unwrap();
        for id in [&a.id, &b.id] {
            session.set_dtc_vehicle(Some(id));
            panel.refresh_destination(&session, &status);
            let dir = root.join("vehicles").join(id).join("roms");
            assert_eq!(
                Path::new(&panel.physical_path).parent(),
                Some(dir.as_path())
            );
            assert!(panel.physical_path.ends_with(".ecu-flash.bin"));
            assert!(!panel.physical_confirmed);
            panel.physical_confirmed = true;
            panel.physical_path = "custom".into();
            panel.refresh_destination(&session, &status);
            assert_eq!(panel.physical_path, "custom");
        }
        status.vehicle_info = Some(VehicleInfo {
            vin: Ok("12345678901234568".into()),
            calibration_ids: vec![],
            cvns: vec![],
        });
        status.connection_epoch += 1;
        panel.refresh_destination(&session, &status);
        assert!(panel.destination_error.as_ref().unwrap().contains("VIN"));
        assert!(panel.physical_path.is_empty());
        status.vehicle_info = None;
        status.ecu_id = "52125A5008".into();
        assert!(
            session
                .vehicle_rom_dir(&status)
                .unwrap_err()
                .contains("ECU ID")
        );
        session.set_dtc_vehicle(None);
        panel.refresh_destination(&session, &status);
        assert!(Path::new(&panel.physical_path).starts_with(root.join("unfiled/roms")));
        session.set_dtc_vehicle(Some("../other"));
        assert!(session.vehicle_rom_dir(&status).is_err());
        session.set_dtc_vehicle(Some(&a.id));
        *session.store_root.lock().unwrap() = root.join("other");
        assert!(session.vehicle_rom_dir(&status).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_write_of_a_captured_tune_can_be_retried() {
        let dir = std::env::temp_dir().join(format!("rlt-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (rom, defs) = (dir.join("tune.bin"), dir.join("tune.xml"));
        std::fs::write(&rom, b"TEST0001\x01").unwrap();
        std::fs::write(&defs, r#"<rom><romid><xmlid>T</xmlid><internalidaddress>0</internalidaddress><internalidstring>TEST0001</internalidstring></romid></rom>"#).unwrap();
        let session = Session::start(30, None);
        let args = serde_json::json!({"rom_path": rom, "defs_path": defs});
        rt_agent::registry::call(&session, "open_rom", &args, "ui").unwrap();
        let sha = rt_core::sha256_hex(b"TEST0001\x01");
        let mut status = rt_core::snapshot::WorkerStatus {
            write_unfinished: true,
            ..Default::default()
        };
        // Whether the image is sent, after an attempt with the same one or not.
        let sent = |status: &rt_core::snapshot::WorkerStatus, tried: bool| {
            let mut panel = FlashBackupPanel::default();
            panel.stage_editor_image("tune.bin".into(), sha.clone(), 0, true);
            panel.write_tried = tried.then(|| sha.clone());
            panel.start_write(&session, status, true);
            let sent = panel.write_pending.is_some();
            assert_eq!(panel.write_result.is_none(), sent);
            // A dry run counts as an attempt too.
            assert!(!sent || panel.write_tried == Some(sha.clone()));
            sent
        };
        // The RAM tables are out of reach while the kernel runs.
        assert!(!sent(&status, false));
        assert!(sent(&status, true));
        // A new connection is not a retry, and an edited ROM is another image.
        status.connection_epoch = 1;
        assert!(!sent(&status, true));
        status.connection_epoch = 0;
        let edit = |byte: u8| {
            let mut rom = session.rom.lock().unwrap();
            rom.as_mut().unwrap().doc.set_bytes(8, &[byte]).unwrap();
        };
        edit(2);
        assert!(!sent(&status, true));
        edit(1);
        assert!(sent(&status, true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn selection_requires_current_target_and_fresh_confirmations() {
        let mut panel = FlashBackupPanel::default();
        let mut status = rt_core::snapshot::WorkerStatus::default();
        panel.select_kernel(Some(Choice::Bundled(0)));
        assert!(panel.selected_profile(&status).is_none());
        status.connected = true;
        status.ecu_id = "52125A5007".into();
        status.denso_backup = Some(BackupProfile::NAME_SH7058);
        let local = BackupProfile::Sh7058DensoCan1MiB;
        let preferred = if local.check_kernel().is_ok() {
            local
        } else {
            BackupProfile::BundledSh7058Read
        };
        panel.sync_target(&status);
        assert_eq!(panel.selected_profile(&status), Some(preferred));
        assert_eq!(panel.write_blocked.is_some(), preferred != local);
        for i in 1..CATALOG.len() {
            panel.select_kernel(Some(Choice::Bundled(i)));
            assert!(panel.selected_profile(&status).is_none());
        }
        panel.physical_confirmed = true;
        panel.write_confirmed = true;
        panel.select_kernel(Some(Choice::Bundled(0)));
        assert!(!panel.physical_confirmed && !panel.write_confirmed);
        assert_eq!(
            panel.selected_profile(&status),
            Some(BackupProfile::BundledSh7058Read)
        );
        panel.physical_confirmed = true;
        panel.write_confirmed = true;
        status.connection_epoch += 1;
        panel.sync_target(&status);
        assert_eq!(panel.selected_profile(&status), Some(preferred));
        assert!(!panel.physical_confirmed && !panel.write_confirmed);
        panel.select_kernel(Some(Choice::Bundled(0)));
        status.ecu_id = "52125A5008".into();
        status.denso_backup = None;
        panel.sync_target(&status);
        assert!(panel.choice.is_none());
        panel.select_kernel(Some(Choice::Bundled(0)));
        assert!(panel.selected_profile(&status).is_none());
        // A K-Line ECU has one kernel, which is found without a choice.
        for profile in [BackupProfile::KLineSh7055, BackupProfile::KLineSh7058] {
            status.denso_backup = Some(profile.spec().name);
            panel.sync_target(&status);
            assert_eq!(panel.selected_profile(&status), Some(profile));
            assert_eq!(Choice::compatible(&status), [Choice::of(profile)]);
        }
    }
}
