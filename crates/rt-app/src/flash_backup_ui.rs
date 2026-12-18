use std::sync::{Arc, mpsc};
use std::time::Duration;

use rt_agent::{hub::Session, registry};
use rt_comms::mock_flash::FlashProfile;
use rt_comms::ssm_can::denso_backup::BackupProfile;
use serde_json::{Value, json};

use rt_comms::kernels::CATALOG;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Bundled(usize),
    External,
}

impl Choice {
    fn bundled_read(status: &rt_core::snapshot::WorkerStatus) -> Option<Self> {
        if !status.connected || status.mock_flash_backup {
            return None;
        }
        let mut compatible = CATALOG.iter().enumerate().filter_map(|(i, kernel)| {
            let profile = kernel.profile?;
            (!profile.spec().writable
                && profile.matches_target(status.denso_backup, &status.ecu_id))
            .then_some(Self::Bundled(i))
        });
        let first = compatible.next()?;
        compatible.next().is_none().then_some(first)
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
    connection: Option<u64>,
    selected: bool,
    path: String,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,

    // physical DensoCAN kernel read (bench ECU; read-only)
    read_for_editor: bool,
    open_saved_read: bool,
    staged_epoch: Option<u64>,
    staged_live: bool,
    physical_connection: Option<(u64, u64)>,
    destination_error: Option<String>,
    choice: Option<Choice>,
    kernel_filter: String,
    selection_target: Option<(u64, String, Option<&'static str>)>,
    selection_error: Option<String>,
    physical_confirmed: bool,
    physical_path: String,
    physical_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    physical_result: Option<Result<Value, String>>,

    // physical DensoCAN kernel WRITE (SPEC §14; bench, always gated)
    write_connection: Option<(u64, u64)>,
    write_image: String,
    write_sha: Option<String>,
    write_sha_pending: Option<mpsc::Receiver<String>>,
    write_confirmed: bool,
    write_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    write_result: Option<Result<Value, String>>,
}

impl FlashBackupPanel {
    pub(super) fn show(&mut self, ui: &mut egui::Ui, session: &Arc<Session>) {
        self.show_status(ui, session, &session.worker.status.load_full());
    }

    pub(super) fn show_status(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
    ) {
        let connection =
            (status.connected && status.mock_flash_backup).then_some(status.connection_epoch);
        if connection != self.connection {
            self.selected = false;
            self.connection = connection;
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.result = Some(result);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.result = Some(Err("Mock backup worker did not return a result.".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(50))
                }
            }
        }
        self.kernel_menu(ui, status);
        if status.connected && !status.mock_flash_backup {
            self.show_physical(ui, session, status, false);
            self.show_write(ui, session, status);
            return;
        }
        ui.separator();
        ui.heading("Full flash backup (mock only)");
        ui.label("Synthetic image; not vehicle data or usable for recovery.");
        if connection.is_none() {
            ui.label("Connect the mock driver to save a simulated backup.");
        } else {
            ui.add_enabled_ui(self.pending.is_none() && !status.running, |ui| {
                ui.checkbox(&mut self.selected, format!("Select {} (1 MiB)", FlashProfile::NAME));
                ui.horizontal(|ui| {
                    if ui.button("Choose destination…").clicked()
                        && let Some(path) = rfd::FileDialog::new().set_file_name("ecu.mock-flash.bin").save_file()
                    {
                        if let Some(path) = path.to_str() {
                            self.path = path.to_owned();
                        } else {
                            self.result = Some(Err("Choose a backup path representable as text.".into()));
                        }
                    }
                });
                ui.add(egui::TextEdit::singleline(&mut self.path)
                    .desired_width(f32::INFINITY).hint_text("Absolute path ending in .mock-flash.bin"));
                if ui.add_enabled(self.selected && !self.path.trim().is_empty(), egui::Button::new("Save mock backup")).clicked() {
                    let args = json!({"profile":FlashProfile::NAME,"path":self.path,
                        "expected_ecu_id":status.ecu_id,"connection_epoch":status.connection_epoch});
                    let (tx, rx) = mpsc::channel();
                    let session = session.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(registry::call(&session, "backup_mock_ecu_flash", &args, "ui"));
                    });
                    self.result = None;
                    self.pending = Some(rx);
                    ui.ctx().request_repaint();
                }
            });
            if status.running {
                ui.label("Stop logging before saving a mock backup.");
            }
        }
        if self.pending.is_some() {
            ui.label("Reading and verifying mock CAN backup…");
        }
        match &self.result {
            Some(Ok(report)) => {
                ui.label(format!("Saved mock CAN backup ({} bytes).", report["size"]));
                ui.label(report["path"].as_str().unwrap_or_default());
                ui.monospace(format!(
                    "SHA-256: {}",
                    report["sha256"].as_str().unwrap_or_default()
                ));
            }
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            None => {}
        }

        self.show_physical(ui, session, status, false);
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
            && profile.matches_target(status.denso_backup, &status.ecu_id))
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
            let local = BackupProfile::Sh7058DensoCan1MiB;
            if status.connected
                && !status.mock_flash_backup
                && local.matches_target(status.denso_backup, &status.ecu_id)
            {
                self.select_kernel(Some(Choice::External));
                if self.selection_error.is_none() {
                    return;
                }
            }
            self.select_kernel(Choice::bundled_read(status));
        }
    }

    fn kernel_menu(&mut self, ui: &mut egui::Ui, status: &rt_core::snapshot::WorkerStatus) {
        self.sync_target(status);
        ui.heading("Subaru ECU flash kernel");
        if status.connected && !status.ecu_id.is_empty() {
            ui.label(format!("Connected ECU · {}", status.ecu_id));
        }
        let matched = Choice::bundled_read(status);
        if matched.is_some() {
            ui.label("2008 Legacy 2.5 GT Limited bench profile · SH7058 · ISO 15765 · 1 MiB");
        } else {
            ui.label("Browse only. Connect a recognized physical ECU and adapter to enable an operation.");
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
                        if matched.is_none() {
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
                        if matched.is_none()
                            && ui
                                .selectable_value(&mut choice, None, "No selection")
                                .clicked()
                        {
                            ui.close();
                        }
                        for (i, k) in CATALOG.iter().enumerate() {
                            if matched.is_some_and(|m| m != Choice::Bundled(i)) {
                                continue;
                            }
                            if !matches(k.label, k.examples) {
                                continue;
                            }
                            let mode = if k.profile.is_some() {
                                "Bundled read"
                            } else {
                                "Reference"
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
                        if matches(
                            Choice::External.label(),
                            "2008 Legacy 2.5 GT Limited 52125A5007",
                        ) {
                            if ui
                                .selectable_value(
                                    &mut choice,
                                    Some(Choice::External),
                                    Choice::External.label(),
                                )
                                .clicked()
                            {
                                ui.close();
                            }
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
                if matched.is_none() {
                    ui.label(format!("Vehicle examples only · {}", k.examples));
                } else {
                    ui.label(
                        "Bundled read kernel selected for this ECU. No external file required.",
                    );
                }
                let message = if k.profile.is_none() {
                    "Reference only. No validated RLiveTuner transport and ECU profile for this kernel."
                } else {
                    "Experimental bench read. This build is untested on hardware. Its output cannot be used for automatic restore."
                };
                ui.colored_label(ui.visuals().warn_fg_color, message);
            }
            Some(Choice::External) => {
                if self.selection_error.is_none() {
                    ui.label("Bench-tested local kernel verified. Read and write available on the matching ECU.");
                }
            }
            None => {
                ui.label(
                    "Match the processor and transport. Model year alone cannot identify a kernel.",
                );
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
        if std::mem::take(&mut self.open_saved_read) {
            return self.physical_result.as_ref()?.as_ref().ok().cloned();
        }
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
                    if self.read_for_editor {
                        self.read_for_editor = false;
                        return opened;
                    }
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
        self.show_physical(ui, session, &status, true);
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
            std::fs::create_dir_all(&dir).and_then(|_| std::path::absolute(dir))
                .map_err(|e| format!("Cannot prepare unfiled ROM folder: {e}"))
        });
        match dir {
            Ok(dir) => {
                let time = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
                self.physical_path = dir.join(format!("{id}-{time}.ecu-flash.bin"))
                    .display().to_string();
            }
            Err(e) => self.destination_error = Some(e),
        }
    }

    pub(super) fn editor_write(&mut self, ui: &mut egui::Ui, session: &Arc<Session>) {
        let status = session.worker.status.load_full();
        self.kernel_menu(ui, &status);
        self.show_write(ui, session, &status);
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

    /// Full-ECU read over the Subaru DensoCAN kernel path (the FastECU
    /// method): read-only, bench only. The ECU must be power-cycled into
    /// its bootloader, and its application stays down until an ignition
    /// power-cycle afterwards.
    fn show_physical(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<Session>,
        status: &rt_core::snapshot::WorkerStatus,
        for_editor: bool,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        let physical =
            (status.connected && status.denso_backup.is_some()).then_some(status.connection_epoch);
        self.refresh_destination(session, status);
        ui.separator();
        ui.heading("Full ECU backup (physical, read-only)");
        ui.label(
            "Reads the whole built-in ROM over CAN via the selected DensoCAN kernel \
             (FastECU method). Bench ECU only. Loads code into ECU RAM without programming flash.",
        );
        if physical.is_none() {
            ui.label(
                "Not available: this connection did not complete the DensoCAN backup handshake.",
            );
        } else if let Some(error) = &self.destination_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.button("Refresh vehicle folder").clicked() {
                self.physical_connection = None;
            }
        } else if let Some(profile) = self.selected_profile(status) {
            ui.add_enabled_ui(
                self.physical_pending.is_none() && self.write_pending.is_none() && !status.running,
                |ui| {
                    ui.horizontal(|ui| {
                        let current = std::path::Path::new(&self.physical_path);
                        if ui.button("Choose destination…").clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .set_directory(current.parent().unwrap_or(std::path::Path::new(".")))
                                .set_file_name(current.file_name()
                                    .and_then(|name| name.to_str()).unwrap_or("ecu.ecu-flash.bin"))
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
                    if ui.add(
                        egui::TextEdit::singleline(&mut self.physical_path)
                            .desired_width(f32::INFINITY)
                            .hint_text("Absolute path ending in .ecu-flash.bin"),
                    ).changed() {
                        self.physical_confirmed = false;
                    }
                    ui.checkbox(
                        &mut self.physical_confirmed,
                        "Bench ECU only. Logging is stopped. I will keep power connected until the read finishes, then cycle the ignition and reconnect.",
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
                            let _ =
                                tx.send(registry::call(&session, "backup_ecu_flash", &args, "ui"));
                        });
                        self.physical_result = None;
                        self.read_for_editor = for_editor;
                        self.physical_pending = Some(rx);
                        ui.ctx().request_repaint();
                    }
                },
            );
            if status.running {
                ui.label("Stop logging before starting a physical ECU backup.");
            }
        }
        if physical.is_some() && self.selected_profile(status).is_none() {
            ui.label("Select a compatible kernel above to enable reading.");
        }
        if self.physical_pending.is_some() {
            let progress = session
                .denso_backup_progress
                .lock()
                .ok()
                .and_then(|g| g.clone());
            if let Some(progress) = progress {
                let phase =
                    rt_comms::ssm_can::denso_backup::phase_name(progress.phase.load(Relaxed));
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
        match &self.physical_result {
            Some(Ok(report)) => {
                // Latched across the kernel-resident dropout window like the
                // write verdict: green bold = the read itself succeeded.
                ui.colored_label(
                    egui::Color32::from_rgb(70, 200, 120),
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
                if !for_editor
                    && ui
                        .add_enabled(!self.busy(), egui::Button::new("Open backup in Editor"))
                        .clicked()
                {
                    self.open_saved_read = true;
                }
            }
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            None => {}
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
        use std::sync::atomic::Ordering::Relaxed;
        let writable = self
            .selected_profile(status)
            .is_some_and(|p| p.spec().writable);
        let write_connection = writable.then(|| (status.connection_epoch, session.vehicle_epoch()));
        if write_connection != self.write_connection {
            self.write_confirmed = false;
            self.write_connection = write_connection;
        }
        // background SHA-256 of the selected image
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
                    ui.ctx().request_repaint_after(Duration::from_millis(50))
                }
            }
        }
        ui.separator();
        ui.heading("ECU flash write (physical, gated)");
        ui.label(
            "Writes the whole image over CAN via the DensoCAN kernel (SPEC §14). \
             A backup is recommended for recovery. Real writes include full readback before restart.",
        );
        // The latched verdict renders BEFORE the connection gate: every
        // kernel phase suspends the app ECU, so right after a backup or
        // write the link briefly looks dead and the section used to
        // short-circuit to "Not available" — the operator never got to
        // see whether the operation succeeded (bench 2026-12-04). The
        // verdict stays up until dismissed or replaced by the next run.
        let mut dismiss = false;
        if let Some(result) = &self.write_result {
            ui.separator();
            match result {
                Ok(report) => {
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
                    ui.colored_label(
                        egui::Color32::from_rgb(70, 200, 120),
                        egui::RichText::new(verdict).strong(),
                    );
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
                    if let Some(repair) = report.get("checksum_repair") {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            format!(
                                "quad checksum auto-corrected in memory: {} -> {} (source file unchanged)",
                                repair["stored"].as_str().unwrap_or_default(),
                                repair["required"].as_str().unwrap_or_default(),
                            ),
                        );
                    }
                    ui.label(report["ecu_power_cycle"].as_str().unwrap_or_default());
                }
                Err(error) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        egui::RichText::new(error).strong(),
                    );
                    ui.label(
                        "If the kernel is still resident, do NOT power-cycle: retry or \
                         restore the fresh backup over the bus first.",
                    );
                }
            }
            dismiss = ui.button("Dismiss").clicked();
        }
        if dismiss {
            self.write_result = None;
        }
        ui.separator();
        if write_connection.is_none() {
            ui.label("Writing requires the matching ECU and verified local read/write kernel. Select it above to check the FastECU installation or set RLIVETUNER_KERNEL.");
            return;
        }
        // The backup record survives reconnects ON PURPOSE: the
        // backup's kernel upload suspends the app, so disconnect +
        // reconnect is the required bench flow before a write.
        let backup = status.denso_last_backup.as_ref();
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
                 source (restore needs a backup). Recommended: \"Read full ECU flash\" first.",
            ),
        };
        ui.add_enabled_ui(
            self.write_pending.is_none() && self.physical_pending.is_none() && !status.running,
            |ui| {
                if ui.button("Choose image…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_file_name("image.ecu-flash.bin")
                        .pick_file()
                {
                    if let Some(path) = path.to_str() {
                        self.staged_epoch = None;
                        self.write_confirmed = false;
                        self.write_image = path.to_owned();
                        self.hash_selected_image();
                    }
                }
                if self.staged_epoch.is_some() {
                    ui.label("Prepared from the editor. If you make further edits, prepare a new image.");
                    ui.monospace(&self.write_image);
                } else {
                    let path = ui.add(egui::TextEdit::singleline(&mut self.write_image)
                        .desired_width(f32::INFINITY)
                        .hint_text("Absolute path to a 1 MiB flash image"));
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
                    "Bench ECU on stable supply; a prior backup is NOT required to write \
                     (without one there is no on-bus recovery source), and I will \
                     wait for verification before power-cycling to start the image.",
                );
                let current = self.staged_epoch.is_none_or(|e| e == status.connection_epoch);
                if !current {
                    ui.label("Connection changed. Prepare the ROM again or explicitly choose the saved image.");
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
            },
        );
        if status.running {
            ui.label("Stop logging before any flash write.");
        }
        if self.write_pending.is_some() {
            let progress = session
                .denso_write_progress
                .lock()
                .ok()
                .and_then(|g| g.clone());
            if let Some(progress) = progress {
                let phase =
                    rt_comms::ssm_can::denso_write::write_phase_name(progress.phase.load(Relaxed));
                let blocks_done = progress.blocks_done.load(Relaxed);
                let blocks_total = progress.blocks_total.load(Relaxed);
                let bytes_done = progress.bytes_done.load(Relaxed);
                if progress.phase.load(Relaxed) == rt_comms::ssm_can::denso_write::W_PHASE_READBACK
                {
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
        if let Some(epoch) = self.staged_epoch {
            let ram = session.worker.ramtune.load_full();
            let current = epoch == status.connection_epoch
                && (!self.staged_live || (ram.for_connection(status) && ram.directory_verified()))
                && session.rom.lock().unwrap().as_ref().is_some_and(|rs| {
                    self.write_sha
                        .as_ref()
                        .is_some_and(|sha| rt_core::matches_sha256(&rs.doc.image, sha))
                        && (!ram.for_connection(status)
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
                self.write_result = Some(Err(
                    "Editor, ECU or live tables changed. Prepare a new revision before writing."
                        .into(),
                ));
                return;
            }
        }
        let args = serde_json::json!({
            "profile": BackupProfile::NAME_SH7058,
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

#[cfg(test)]
mod kernel_tests {
    use super::*;

    #[test]
    fn read_destination_tracks_vehicle_store_and_identity() {
        use rt_core::{snapshot::{VehicleInfo, WorkerStatus}, tunestore::Store};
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
        let a = store.create_vehicle("Subaru", "Legacy", "2008");
        let mut b = store.create_vehicle("Subaru", "Legacy", "2008");
        b.ecu_id = status.ecu_id.clone();
        b.vin = "12345678901234567".into();
        let b = store.update_vehicle(b).unwrap();
        for id in [&a.id, &b.id] {
            session.set_dtc_vehicle(Some(id));
            panel.refresh_destination(&session, &status);
            let dir = root.join("vehicles").join(id).join("roms");
            assert_eq!(Path::new(&panel.physical_path).parent(), Some(dir.as_path()));
            assert!(panel.physical_path.ends_with(".ecu-flash.bin"));
            assert!(!panel.physical_confirmed);
            panel.physical_confirmed = true;
            panel.physical_path = "custom".into();
            panel.refresh_destination(&session, &status);
            assert_eq!(panel.physical_path, "custom");
        }
        status.vehicle_info = Some(VehicleInfo {
            vin: Ok("12345678901234568".into()),
            calibration_ids: vec![], cvns: vec![],
        });
        status.connection_epoch += 1;
        panel.refresh_destination(&session, &status);
        assert!(panel.destination_error.as_ref().unwrap().contains("VIN"));
        assert!(panel.physical_path.is_empty());
        status.vehicle_info = None;
        status.ecu_id = "52125A5008".into();
        assert!(session.vehicle_rom_dir(&status).unwrap_err().contains("ECU ID"));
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
        panel.sync_target(&status);
        assert!(panel.choice.is_none());
        panel.select_kernel(Some(Choice::Bundled(0)));
        assert!(panel.selected_profile(&status).is_none());
    }
}
