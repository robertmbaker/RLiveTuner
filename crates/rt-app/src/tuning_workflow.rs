//! Editor handoff for physical reads, live tables and reviewed flash images.
use super::{EcuRamSync, RtApp, Session, Tab, theme};
use rt_agent::registry;
use rt_comms::ssm_can::denso_backup::BackupProfile;
use rt_core::snapshot::WorkerStatus;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Default, PartialEq, Eq)]
enum Step {
    #[default]
    Edit,
    Read,
    Review,
}

#[derive(Default)]
pub(super) struct Workflow {
    step: Step,
    offered: Option<u64>,
    reconnect: Option<(String, u64)>,
    matched: Option<(u64, PathBuf, bool)>,
    /// vehicle whose Tunes should list the read in progress
    list_under: Option<String>,
    /// the write page was opened from Vehicles and returns there
    from_vehicles: bool,
}

impl Workflow {
    pub(super) fn awaiting_key_cycle(&self) -> bool {
        self.reconnect.is_some()
    }

    pub(super) fn live_matched(&self, session: &Session) -> bool {
        self.mode(session, &session.worker.status.load()) == Some(true)
    }

    pub(super) fn reset_match(&mut self) {
        self.matched = None;
    }

    fn record(&mut self, live: Option<bool>, session: &Session) {
        let st = session.worker.status.load();
        self.matched = live.and_then(|live| {
            let path = session.rom.lock().ok()?.as_ref()?.doc.path.clone()?;
            st.connected.then_some((st.connection_epoch, path, live))
        });
    }

    pub(super) fn observe_open(&mut self, result: &Value, session: &Session) {
        self.record(
            match result["ramtune_status"].as_str() {
                Some("ready") => Some(true),
                Some("unsupported" | "other_revision") => Some(false),
                _ => None,
            },
            session,
        );
    }

    pub(super) fn observe_sync(&mut self, sync: &EcuRamSync, session: &Session) {
        self.record(
            match sync {
                EcuRamSync::Ready { .. } => Some(true),
                EcuRamSync::Unsupported | EcuRamSync::OtherRevision => Some(false),
                _ => None,
            },
            session,
        );
    }

    fn mode(&self, session: &Session, st: &WorkerStatus) -> Option<bool> {
        let (epoch, path, live) = self.matched.as_ref()?;
        if !st.connected || *epoch != st.connection_epoch || self.reconnect.is_some() {
            return None;
        }
        let rom = session.rom.lock().ok()?;
        (rom.as_ref()?.doc.path.as_ref()? == path).then_some(*live)
    }
}

const RAM_WARNING: &str = "Power loss or a key cycle can erase RAM changes. Finish live tuning, capture the tables and write the resulting ROM before ending the session.";

fn live_tables(session: &Session) -> bool {
    let rt = session.worker.ramtune.load();
    rt.for_connection(&session.worker.status.load())
        && rt.supported
        && rt.tables.iter().any(|t| t.allocated || t.pending())
}

/// Ask before RAM values replace edits made only in the ROM.
pub(super) fn ask_replace_rom_edits(tables: &str) -> bool {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Replace your ROM edits?")
        .set_description(format!(
            "These tables have ROM view edits that the ECU RAM copy does not have:\n\n{tables}\n\n\
             Replace them with the RAM values? To keep them, choose No and use Save as first."
        ))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        == rfd::MessageDialogResult::Yes
}

/// Ask before edits that are in no file are lost.
pub(super) fn ask_drop_rom_edits() -> bool {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Discard unsaved ROM edits?")
        .set_description(
            "The open ROM has edits that are not saved to a file.\n\n\
             Discard them? To keep them, choose No and save the ROM first.",
        )
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        == rfd::MessageDialogResult::Yes
}

// Exclusive creation protects the baseline and prior tuning revisions.
fn save_revision(source: &Path, image: &[u8]) -> Result<PathBuf, String> {
    let source = std::path::absolute(source).map_err(|e| e.to_string())?;
    for i in 1..=9999 {
        let path = source.with_extension(format!("tuned-{i}.bin"));
        let mut file = match std::fs::File::create_new(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot create {} ({e})", path.display())),
        };
        let written = file.write_all(image).and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = written {
            // Half an image must not be listed as a tune.
            let left = match std::fs::remove_file(&path) {
                Ok(()) => "",
                Err(_) => ". Delete this incomplete file",
            };
            return Err(format!("Cannot write {} ({e}){left}", path.display()));
        }
        return Ok(path);
    }
    Err("No free revision filename beside this ROM.".into())
}

impl RtApp {
    /// Run a RAM → ROM copy tool; `ask` decides when ROM edits would be lost.
    pub(super) fn copy_ram(
        &self,
        tool: &str,
        mut args: Value,
        ask: impl FnOnce(&str) -> bool,
    ) -> Result<Value, String> {
        let result = registry::call(&self.session, tool, &args, "ui");
        let Some(tables) = result
            .as_ref()
            .err()
            .and_then(|e| registry::rom_edits_at_risk(e))
        else {
            return result;
        };
        if !ask(tables) {
            return Err("Canceled. Your ROM edits were kept and nothing was copied.".into());
        }
        args["replace_rom_edits"] = json!(true);
        registry::call(&self.session, tool, &args, "ui")
    }

    pub(super) fn confirm_end_session(&self) -> bool {
        if self.flash_backup.busy() {
            return false;
        }
        !live_tables(&self.session)
            || rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Warning)
                .set_title("End the live tuning session?")
                .set_description(RAM_WARNING)
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
                == rfd::MessageDialogResult::Yes
    }

    fn accept_read(&mut self, report: &Value) {
        let Some(path) = report["archive_path"]
            .as_str()
            .or_else(|| report["path"].as_str())
        else {
            return;
        };
        if let Some(vid) = self.workflow.list_under.take() {
            let path = Path::new(path);
            let filed = match self.identify_rom_file(path) {
                Ok(rom_id) => self.file_tune(&vid, path, "Read from ECU", "read", &rom_id),
                Err(e) => format!("Cannot identify this ROM: {e}"),
            };
            self.mgr_note = format!("ECU read saved. {filed}");
        }
        self.workflow.step = Step::Edit;
        self.workflow.reset_match();
        let status = self.session.worker.status.load_full();
        let id = report["ecu_id"].as_str().unwrap_or_default();
        let epoch = report["connection_epoch"].as_u64().unwrap_or_default();
        let reconnected =
            status.connected && status.ecu_id == id && status.connection_epoch != epoch;
        self.workflow.reconnect = (!reconnected).then(|| (id.into(), epoch));
        self.tab = Tab::Editor;
        self.rom_path_text = path.into();
        if let Some(error) = report["archive_error"].as_str() {
            self.editor_note = format!("{error} Original: {path}");
        } else if self.rom_loading
            || self
                .session
                .rom
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|rs| rs.doc.unsaved())
        {
            self.editor_note =
                "Read saved. Preserve your open edits, then choose Open ROM to load the backup."
                    .into();
        } else if self.defs_path_text.trim().is_empty() {
            self.editor_note =
                "Read saved. Select matching definitions below and choose Open ROM.".into();
        } else {
            // The ECU application is asleep until the key cycle.
            self.open_editor_rom(reconnected);
        }
    }

    pub(super) fn tuning_status(&mut self, ui: &mut egui::Ui) {
        self.flash_backup.poll_write();
        if let Some(report) = self.flash_backup.poll_read() {
            self.accept_read(&report);
        }
        let st = self.session.worker.status.load_full();
        let connected = st.connected && !st.mock_flash_backup && st.denso_backup.is_some();
        if let Some((id, epoch)) = &self.workflow.reconnect
            && connected
            && st.connection_epoch != *epoch
            && st.ecu_id == *id
        {
            self.workflow.reconnect = None;
            self.workflow.offered = Some(st.connection_epoch);
            if !self.rom_loading && self.session.rom.lock().unwrap().is_some() {
                self.start_ram_sync();
            }
        }
        if ui.ctx().input(|i| i.viewport().close_requested())
            && !(self.confirm_end_session() && self.may_drop_rom_edits())
        {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        let live = live_tables(&self.session);
        let offer = connected
            && self.workflow.offered != Some(st.connection_epoch)
            && self.workflow.step == Step::Edit
            && !self.flash_backup.busy();
        if self.workflow.reconnect.is_some() || offer || live || self.flash_backup.busy() {
            egui::Panel::top("tuning_next_step").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if self.flash_backup.busy() {
                        ui.colored_label(theme::WARN, "ECU operation in progress. Keep power and adapter connected.");
                    } else if let Some((id, _)) = &self.workflow.reconnect {
                        ui.strong(format!("Read complete · {id}"));
                        ui.label("Turn ignition OFF, then ON. Disconnect and reconnect to this ECU before tuning.");
                        if ui.button("Dismiss").clicked() {
                            self.workflow.reconnect = None;
                        }
                    } else if live {
                        ui.colored_label(theme::WARN, RAM_WARNING);
                    } else if offer {
                        ui.strong(format!("ECU {} connected", st.ecu_id));
                        ui.label("Start with a fresh ROM backup.");
                        if ui.add_enabled(!self.rom_loading && self.ram_sync_rx.is_none(),
                            egui::Button::new("Read ECU into Editor")).clicked() {
                            self.start_ecu_read(None);
                        }
                        if ui.add_enabled(!self.rom_loading, egui::Button::new("Open file instead…")).clicked() {
                            self.workflow.offered = Some(st.connection_epoch);
                            self.tab = Tab::Editor;
                            if let Some(path) = rfd::FileDialog::new().add_filter("ROM image", &["bin","hex","smw","sgen"]).pick_file() {
                                self.rom_path_text = path.display().to_string();
                                let edited = self.session.rom.lock().unwrap().as_ref().is_some_and(|rs| rs.doc.unsaved());
                                if !edited && !self.defs_path_text.trim().is_empty() {
                                    self.open_rom_now();
                                } else {
                                    self.editor_note = "Save any open edits, confirm the definitions and choose Open ROM.".into();
                                }
                            }
                        }
                        if ui.button("Later").clicked() {
                            self.workflow.offered = Some(st.connection_epoch);
                        }
                    }
                });
            });
        }
    }

    fn ecu_idle(&self) -> bool {
        !self.rom_loading && self.ram_sync_rx.is_none() && !self.flash_backup.busy()
    }

    pub(super) fn can_read_ecu(&self) -> bool {
        self.ecu_idle()
            && self.workflow.step == Step::Edit
            && !self.workflow.awaiting_key_cycle()
            && !live_tables(&self.session)
    }

    /// Show the Editor's read page. `list_under` also files the finished
    /// backup under that vehicle's Tunes.
    pub(super) fn start_ecu_read(&mut self, list_under: Option<String>) {
        self.flash_backup.begin_editor_read();
        self.workflow.list_under = list_under;
        self.workflow.offered = Some(self.session.worker.status.load().connection_epoch);
        self.workflow.step = Step::Read;
        self.workflow.from_vehicles = false;
        self.tab = Tab::Editor;
    }

    /// Show the write page for a ROM file chosen on the Vehicles tab.
    pub(super) fn start_file_write(&mut self, path: String) {
        self.flash_backup.choose_image(path);
        self.workflow.from_vehicles = true;
        self.workflow.offered = Some(self.session.worker.status.load().connection_epoch);
        self.workflow.step = Step::Review;
        self.tab = Tab::Editor;
    }

    /// Until the read starts, it goes to the vehicle that is open.
    fn follow_open_vehicle(&mut self) {
        if self.workflow.list_under.is_some() && !self.flash_backup.busy() {
            self.workflow.list_under.clone_from(&self.mgr_vehicle);
        }
    }

    pub(super) fn editor_workflow(&mut self, ui: &mut egui::Ui) -> bool {
        self.follow_open_vehicle();
        if self.workflow.step != Step::Edit {
            let reading = self.workflow.step == Step::Read;
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.flash_backup.busy(),
                        egui::Button::new(if self.workflow.from_vehicles {
                            "← Back to Vehicles"
                        } else {
                            "← Back to editor"
                        }),
                    )
                    .clicked()
                {
                    self.workflow.step = Step::Edit;
                    self.workflow.list_under = None;
                    if std::mem::take(&mut self.workflow.from_vehicles) {
                        self.tab = Tab::Manager;
                    }
                }
                ui.heading(if reading {
                    "Read ECU into Editor"
                } else if self.workflow.from_vehicles {
                    "Write ROM file"
                } else {
                    "Review and write ROM"
                });
            });
            egui::ScrollArea::vertical().id_salt("editor_flash").show(ui, |ui| {
                if reading {
                    ui.label("Choose a new backup file. After a successful read, the editor will use that file and your selected definitions.");
                    if live_tables(&self.session) {
                        ui.colored_label(theme::WARN, "Capture your live tune before reading. A read interrupts the ECU application.");
                    } else {
                        self.flash_backup.editor_read(ui, &self.session);
                    }
                } else {
                    if self.workflow.from_vehicles {
                        ui.label("Writes the chosen file as it is, without opening it in the Editor. Make sure that it belongs to this ECU.");
                    } else {
                        ui.label(&self.editor_note);
                    }
                    self.flash_backup.editor_write(ui, &self.session);
                }
            });
            return true;
        }
        false
    }

    pub(super) fn editor_actions(&mut self, ui: &mut egui::Ui, guidance: bool) {
        let st = self.session.worker.status.load_full();
        if st.connected && st.denso_backup.is_some() && self.workflow.reconnect.is_none() {
            let idle = self.ecu_idle();
            if !guidance
                && ui
                    .add_enabled(self.can_read_ecu(), egui::Button::new("Read ECU…"))
                    .clicked()
            {
                self.start_ecu_read(None);
            }
            if let Some(live) = self.workflow.mode(&self.session, &st) {
                if guidance && live {
                    ui.colored_label(crate::theme::WARN, "⚠  Live tuning");
                    ui.label("Power loss erases RAM edits. Finish tuning, capture the tables and write before shutdown.");
                } else if guidance {
                    ui.strong("Standard reflash");
                    ui.label("Edit the ROM, save a revision and review it before writing.");
                }
                if ui
                    .add_enabled(
                        idle && !st.running,
                        crate::theme::primary_button(if live {
                            "Capture RAM & review write…"
                        } else {
                            "Prepare ROM for write…"
                        }),
                    )
                    .clicked()
                {
                    self.prepare_edited_rom(live, true);
                }
                if guidance && st.running {
                    ui.label("Stop logging before preparing a write.");
                }
            } else if guidance && self.session.rom.lock().unwrap().is_some() {
                ui.label("Verify the ROM against the connected ECU before preparing a write.");
            }
        }
    }

    pub(super) fn prepare_edited_rom(&mut self, live: bool, review: bool) {
        let result = self.prepare_revision(live, review);
        match result {
            Ok((path, sha, epoch)) => {
                self.editor_note = format!(
                    "Saved a separate tuning revision at {path}. Review it before writing."
                );
                if review {
                    self.flash_backup.stage_editor_image(path, sha, epoch, live);
                    self.workflow.step = Step::Review;
                    self.workflow.from_vehicles = false;
                }
            }
            Err(err) => self.editor_note = format!("ROM preparation stopped. {err}"),
        }
    }

    fn prepare_revision(&self, live: bool, review: bool) -> Result<(String, String, u64), String> {
        let st = self.session.worker.status.load_full();
        if self.workflow.mode(&self.session, &st) != Some(live) {
            return Err("Open a matching ROM and refresh the ECU connection first.".into());
        }
        // Resolve ownership before committing any staged RAM into the ROM model.
        let vehicle_dir = self.session.vehicle_rom_dir(&st)?;
        if live {
            let rt = self.session.worker.ramtune.load_full();
            if !rt.for_connection(&st)
                || !rt.directory_verified()
                || rt.tables.iter().any(|t| t.pending())
                || !self.ram_loading.is_empty()
            {
                return Err("Finish pending RAM operations and refresh the tables.".into());
            }
            let args = json!({"require_complete":true});
            self.copy_ram("commit_live_tune_to_rom", args, ask_replace_rom_edits)?;
        }
        let now = self.session.worker.status.load_full();
        if now.ecu_id != st.ecu_id || self.workflow.mode(&self.session, &now) != Some(live) {
            return Err("ECU or ROM changed during preparation.".into());
        }
        let (source, image, rom_id) = {
            let guard = self.session.rom.lock().unwrap();
            let rs = guard.as_ref().ok_or("Open a ROM first.")?;
            let doc = &rs.doc;
            let size = st
                .denso_backup
                .and_then(BackupProfile::from_name)
                .map_or(1024 * 1024, |p| p.spec().flash_len as usize);
            if review && (doc.origin != 0 || doc.image.len() != size) {
                return Err(format!(
                    "This ECU needs a complete {} KiB image that starts at address zero.",
                    size / 1024
                ));
            }
            (
                doc.path.clone().ok_or("ROM needs a source path.")?,
                doc.image.clone(),
                rs.confirmed_id(),
            )
        };
        let rom_path = Some(source.clone());
        let source = match vehicle_dir {
            Some(dir) => dir.join(source.file_name().ok_or("Missing ROM filename.")?),
            None => source,
        };
        let path = save_revision(&source, &image)?;
        // The revision is saved either way; Vehicles lists it if this fails.
        let rom_id = rom_id.unwrap_or_default();
        if let Err(e) = self.session.keep_saved_rom(&path, &rom_id) {
            log::warn!("revision not listed under its vehicle: {e}");
        }
        // Unless another ROM was opened meanwhile, its edits are in a file now.
        if let Some(rs) = self.session.rom.lock().unwrap().as_mut()
            && rs.doc.path == rom_path
        {
            rs.doc.mark_saved(image.clone());
        }
        Ok((
            path.display().to_string(),
            rt_core::sha256_hex(&image),
            st.connection_epoch,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rt_comms::worker::WorkerCommand;
    use std::time::{Duration, Instant};

    #[test]
    fn recording_keeps_original_owner_after_switch() {
        use rt_agent::hub::TakeOwner;
        use rt_core::tunestore::Store;
        let dir = std::env::temp_dir().join(format!("rlt-rec-owner-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let s = Session::start(30, None);
        let mut app = RtApp::new(s.clone(), "mock", "", "");
        s.connect("mock").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !s.worker.status.load().connected {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        let st = s.worker.status.load_full();
        let make_vehicle = || {
            let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
            v.ecu_id = st.ecu_id.clone();
            store.update_vehicle(v).unwrap()
        };
        let a = make_vehicle();
        let b = make_vehicle();
        let owner = TakeOwner {
            root: dir.clone(),
            vehicle: a.id.clone(),
            connection_epoch: st.connection_epoch,
        };
        app.mgr_vehicle = Some(b.id.clone());
        let csv = dir.join("take.csv");
        std::fs::write(&csv, "time,rpm\n0,800\n").unwrap();
        app.file_recording(&csv, Some(owner));
        assert_eq!(store.list_logs(&a.id).unwrap().len(), 1, "{}", app.rec_note);
        assert!(store.list_logs(&b.id).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_handoff_protects_backup_and_prepares_separate_revisions() {
        let dir = std::env::temp_dir().join(format!("rlt-workflow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("original.ecu-flash.bin");
        let defs = dir.join("test.xml");
        let mut bytes = vec![0; 1024 * 1024];
        bytes[0x2000..0x2008].copy_from_slice(b"A2TBAM16");
        std::fs::write(&source, &bytes).unwrap();
        std::fs::write(
            &defs,
            r#"<roms><rom><romid><xmlid>A2TBAM16</xmlid>
            <internalidaddress>2000</internalidaddress><internalidstring>A2TBAM16</internalidstring>
            </romid><scaling name="raw" toexpr="x" frexpr="x" storagetype="uint8" endian="big"/>
            <table name="Fuel" category="Fuel" type="3D" address="3000" scaling="raw">
            <table name="X" type="X Axis" elements="2" address="2ffc" scaling="raw"/>
            <table name="Y" type="Y Axis" elements="2" address="2ffe" scaling="raw"/>
            </table></rom></roms>"#,
        )
        .unwrap();
        let s = Session::start(30, None);
        let mut app = RtApp::new(s.clone(), "mock", "", "");
        // Never use the developer's remembered definitions or vehicle archive.
        app.defs_path_text.clear();
        let store = rt_core::tunestore::Store::open(dir.join("manager")).unwrap();
        let vehicle = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
        *s.store_root.lock().unwrap() = store.root().to_owned();
        s.set_dtc_vehicle(Some(&vehicle.id));
        let roms = store.root().join("vehicles").join(&vehicle.id).join("roms");
        let report = json!({"path":source, "ecu_id":"52125A5007", "connection_epoch":15});
        app.accept_read(&report);
        assert!(app.tab == Tab::Editor && app.workflow.awaiting_key_cycle());
        assert!(!app.rom_loading && app.editor_note.contains("definitions"));
        app.defs_path_text = defs.display().to_string();
        app.mgr_store = Some(rt_core::tunestore::Store::open(store.root()).unwrap());
        app.mgr_vehicle = Some(vehicle.id.clone());
        // Another vehicle was open when the read was asked for.
        app.workflow.list_under = Some("another".into());
        app.follow_open_vehicle();
        app.accept_read(&report);
        let tunes = store.list_tunes(&vehicle.id).unwrap();
        assert_eq!(tunes.len(), 1, "{}", app.mgr_note);
        assert_eq!((&*tunes[0].origin, &*tunes[0].rom_id), ("read", "A2TBAM16"));
        assert!(app.workflow.list_under.is_none());
        let open = app
            .rom_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(open["xmlid"], "A2TBAM16");
        assert!(open.get("ramtune_status").is_none());
        app.rom_loading = false;
        s.rom
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .doc
            .set_bytes(0x4000, &[77])
            .unwrap();
        app.accept_read(&report);
        assert!(!app.rom_loading && app.editor_note.contains("Preserve"));
        assert!(registry::call(&s, "save_rom", &json!({}), "ui").is_err());
        s.connect("mock").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !s.worker.status.load().connected {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        app.workflow.observe_sync(&EcuRamSync::Unsupported, &s);
        assert!(app.prepare_revision(false, true).is_err());
        app.workflow.reconnect = None;
        let (standard, sha, _) = app.prepare_revision(false, true).unwrap();
        assert_eq!(Path::new(&standard).parent(), Some(roms.as_path()));
        let edited = std::fs::read(&standard).unwrap();
        assert_eq!(edited[0x4000], 77);
        assert!(rt_core::matches_sha256(&edited, &sha));
        s.command(WorkerCommand::RamTuneRegister {
            name: "Fuel".into(),
            rom_addr: 0x3000,
            rom_bytes: vec![9, 8, 7, 6],
        });
        s.command(WorkerCommand::RamTuneAllocate {
            rom_addr: 0x3000,
            on: true,
        });
        let (reply, recv) = std::sync::mpsc::channel();
        s.command(WorkerCommand::RamTuneBarrier { reply });
        recv.recv_timeout(Duration::from_secs(5)).unwrap();
        let sync = super::super::editor_ui::enumerate_ecu_ramtune(&s).unwrap();
        app.workflow.observe_sync(&sync, &s);
        assert!(live_tables(&s));
        let (live, _, _) = app.prepare_revision(true, true).unwrap();
        assert_ne!(standard, live);
        assert_eq!(Path::new(&live).parent(), Some(roms.as_path()));
        let tuned = std::fs::read(&live).unwrap();
        assert_eq!(&tuned[0x3000..0x3004], &[9, 8, 7, 6]);
        assert_eq!(tuned[0x4000], 77);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        s.command(WorkerCommand::RamTuneRegister {
            name: "Unknown".into(),
            rom_addr: 0x3100,
            rom_bytes: vec![1, 2, 3, 4],
        });
        s.command(WorkerCommand::RamTuneAllocate {
            rom_addr: 0x3100,
            on: true,
        });
        let (reply, recv) = std::sync::mpsc::channel();
        s.command(WorkerCommand::RamTuneBarrier { reply });
        recv.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            app.prepare_revision(true, true)
                .unwrap_err()
                .contains("could not be matched")
        );
        app.workflow.observe_sync(&EcuRamSync::RomMismatch, &s);
        assert!(app.prepare_revision(false, true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
