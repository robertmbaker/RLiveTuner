use std::sync::{Arc, mpsc};
use std::time::Duration;

use rt_agent::{hub::Session, registry};
use rt_comms::mock_flash::FlashProfile;
use rt_comms::ssm_can::denso_backup::BackupProfile;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct FlashBackupPanel {
    connection: Option<u64>,
    selected: bool,
    path: String,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,

    // physical DensoCAN kernel read (bench ECU; read-only)
    physical_connection: Option<u64>,
    physical_selected: bool,
    physical_confirmed: bool,
    physical_path: String,
    physical_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    physical_result: Option<Result<Value, String>>,

    // physical DensoCAN kernel WRITE (SPEC §14; bench, always gated)
    write_connection: Option<u64>,
    write_image: String,
    write_sha: Option<String>,
    write_sha_pending: Option<mpsc::Receiver<String>>,
    write_confirmed: bool,
    write_pending: Option<mpsc::Receiver<Result<Value, String>>>,
    write_result: Option<Result<Value, String>>,
}

impl FlashBackupPanel {
    pub(super) fn show(&mut self, ui: &mut egui::Ui, session: &Arc<Session>) {
        let status = session.worker.status.load_full();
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
        ui.heading("Full flash backup (mock only)");
        ui.label("Synthetic image; not vehicle data or usable for recovery.");
        if connection.is_none() {
            ui.label("Physical ECU backup is unsupported. Connect the mock driver.");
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

        self.show_physical(ui, session, &status);
        self.show_write(ui, session, &status);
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
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        let physical =
            (status.connected && status.denso_backup.is_some()).then_some(status.connection_epoch);
        if physical != self.physical_connection {
            self.physical_selected = false;
            self.physical_confirmed = false;
            self.physical_connection = physical;
        }
        if let Some(rx) = &self.physical_pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.physical_pending = None;
                    self.physical_result = Some(result);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.physical_pending = None;
                    self.physical_result =
                        Some(Err("Physical backup worker did not return a result.".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(250))
                }
            }
        }
        ui.separator();
        ui.heading("Full ECU backup (physical, read-only)");
        ui.label(
            "Reads the whole built-in ROM over CAN via the stock DensoCAN kernel \
             (FastECU method). Bench ECU only. This never writes the ECU.",
        );
        if physical.is_none() {
            ui.label(
                "Not available: this connection did not complete the DensoCAN backup handshake.",
            );
        } else {
            ui.add_enabled_ui(self.physical_pending.is_none() && !status.running, |ui| {
                ui.checkbox(
                    &mut self.physical_selected,
                    format!("Select {} (1 MiB)", BackupProfile::NAME_SH7058),
                );
                ui.horizontal(|ui| {
                    if ui.button("Choose destination…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_file_name("ecu.ecu-flash.bin")
                            .save_file()
                    {
                        if let Some(path) = path.to_str() {
                            self.physical_path = path.to_owned();
                        } else {
                            self.physical_result =
                                Some(Err("Choose a backup path representable as text.".into()));
                        }
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut self.physical_path)
                        .desired_width(f32::INFINITY)
                        .hint_text("Absolute path ending in .ecu-flash.bin"),
                );
                ui.checkbox(
                    &mut self.physical_confirmed,
                    "Bench ECU only: logging is stopped, I will power-cycle the ECU \
                         (ignition off, then on) when asked, and the engine app stays down \
                         until that power-cycle.",
                );
                if ui
                    .add_enabled(
                        self.physical_selected
                            && self.physical_confirmed
                            && !self.physical_path.trim().is_empty(),
                        egui::Button::new("Read full ECU flash"),
                    )
                    .clicked()
                {
                    let args = json!({
                        "profile": BackupProfile::NAME_SH7058,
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
            });
            if status.running {
                ui.label("Stop logging before starting a physical ECU backup.");
            }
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
                    egui::RichText::new(
                        "BACKUP COMPLETE — full ECU image read and verified on disk",
                    )
                    .strong(),
                );
                ui.label(format!(
                    "Saved full ECU backup ({} bytes, profile {}).",
                    report["size"].as_u64().unwrap_or(0),
                    report["profile"].as_str().unwrap_or_default()
                ));
                ui.label(report["path"].as_str().unwrap_or_default());
                ui.monospace(format!(
                    "SHA-256: {}",
                    report["sha256"].as_str().unwrap_or_default()
                ));
                ui.label(
                    "Power-cycle the ECU (ignition off, then on) to restore the application, \
                     then reconnect.",
                );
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
        let writable = status.connected
            && status
                .denso_backup
                .and_then(|n| BackupProfile::from_name(n))
                .is_some_and(|p| p.spec().writable);
        let write_connection = writable.then_some(status.connection_epoch);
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
        if let Some(rx) = &self.write_pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.write_pending = None;
                    self.write_result = Some(result);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.write_pending = None;
                    self.write_result =
                        Some(Err("Write worker did not return a result.".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(250))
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
                    if let Some(hash)=report["readback_sha256"].as_str(){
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
            ui.label("Not available: needs the physical DensoCAN profile on this connection.");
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
            self.write_pending.is_none() && !status.running,
            |ui| {
                if ui.button("Choose image…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_file_name("image.ecu-flash.bin")
                        .pick_file()
                {
                    if let Some(path) = path.to_str() {
                        self.write_image = path.to_owned();
                        self.write_sha = None;
                        let (tx, rx) = mpsc::channel();
                        let path = self.write_image.clone();
                        std::thread::spawn(move || {
                            use sha2::{Digest, Sha256};
                            if let Ok(bytes) = std::fs::read(&path) {
                                let mut h = Sha256::new();
                                h.update(&bytes);
                                let sha: String =
                                    h.finalize().iter().map(|b| format!("{b:02x}")).collect();
                                let _ = tx.send(sha);
                            }
                        });
                        self.write_sha_pending = Some(rx);
                    }
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.write_image)
                        .desired_width(f32::INFINITY)
                        .hint_text("Absolute path to a 1 MiB flash image"),
                );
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
                let ready = self.write_sha.is_some() && !self.write_image.trim().is_empty();
                if ui
                    .add_enabled(ready, egui::Button::new("Dry run (flash untouched)"))
                    .clicked()
                {
                    self.start_write(session, status, true);
                }
                if ui
                    .add_enabled(
                        ready && self.write_confirmed,
                        egui::Button::new(
                            egui::RichText::new("WRITE ECU FLASH (real)").strong(),
                        )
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
                if progress.phase.load(Relaxed)==rt_comms::ssm_can::denso_write::W_PHASE_READBACK {
                    let total=progress.bytes_total.load(Relaxed).max(1);
                    ui.label(format!("Resident kernel readback — {bytes_done} / {total} bytes"));
                    ui.add(egui::ProgressBar::new(bytes_done as f32 / total as f32));
                    return;
                }
                ui.label(format!("{phase} — block {blocks_done}/{blocks_total}, {bytes_done} bytes"));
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

    fn start_write(&mut self, session: &Arc<Session>, status: &rt_core::snapshot::WorkerStatus, dry_run: bool) {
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
