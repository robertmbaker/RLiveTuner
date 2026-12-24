//! Vehicle store rules: identifying and filing tunes and recordings. The
//! screens are in `vehicle_ui`.

use std::path::{Path, PathBuf};

use serde_json::json;

use rt_agent::hub::TakeOwner;
use rt_agent::registry;
use rt_core::maps::{RomDoc, load_defs_for_rom};
use rt_core::tunestore::{Store, Vehicle};

use super::RtApp;
use super::editor_ui::save_setting;
use super::vehicle_ui::RowEdit;

/// editable draft of a Vehicle's metadata for the manager forms; mods
/// kept as one-per-line text (joined back on save)
#[derive(Default, Clone, PartialEq)]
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

    /// The vehicle changed from `was` to `now`, by an agent for example. Take
    /// that over, except where this draft has edits of its own.
    pub(super) fn follow(&mut self, was: &Self, now: &Self) {
        for (mine, was, now) in [
            (&mut self.make, &was.make, &now.make),
            (&mut self.model, &was.model, &now.model),
            (&mut self.year, &was.year, &now.year),
            (&mut self.owner, &was.owner, &now.owner),
            (&mut self.rom_id, &was.rom_id, &now.rom_id),
            (&mut self.ecu_id, &was.ecu_id, &now.ecu_id),
            (&mut self.vin, &was.vin, &now.vin),
            (&mut self.mileage, &was.mileage, &now.mileage),
            (&mut self.mods, &was.mods, &now.mods),
            (&mut self.notes, &was.notes, &now.notes),
        ] {
            if mine == was {
                mine.clone_from(now);
            }
        }
    }

    /// `v` with these details, tidied the way the store keeps them.
    pub(super) fn onto(self, v: Vehicle) -> Vehicle {
        let id = |s: &str| s.trim().to_ascii_uppercase();
        let mods = self.mods.lines().map(str::trim).filter(|s| !s.is_empty());
        Vehicle {
            make: self.make.trim().to_string(),
            model: self.model.trim().to_string(),
            year: self.year.trim().to_string(),
            owner: self.owner.trim().to_string(),
            rom_id: id(&self.rom_id),
            ecu_id: id(&self.ecu_id),
            vin: id(&self.vin),
            mileage: self.mileage.trim().to_string(),
            mods: mods.map(String::from).collect(),
            notes: self.notes,
            ..v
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

    /// Copy a ROM file into the store (identified + dup-hash guarded).
    pub(super) fn add_tune_rev(&mut self, vid: &str, src: &Path, label: &str, origin: &str) {
        self.mgr_note = match self.identify_rom_file(src) {
            Ok(rom_id) => self.file_tune(vid, src, label, origin, &rom_id),
            Err(e) => format!("Not added to Tunes. Cannot identify this ROM: {e}"),
        };
    }

    /// File an identified ROM and open its name for editing. Returns a note.
    pub(super) fn file_tune(
        &mut self,
        vid: &str,
        src: &Path,
        label: &str,
        origin: &str,
        rom_id: &str,
    ) -> String {
        let Some(store) = &self.mgr_store else {
            return "Choose a storage folder first".into();
        };
        let sha = match Store::hash_file(src) {
            Ok((sha, _)) => sha,
            Err(e) => return format!("Adding the tune failed: {e}"),
        };
        // A file that is already in the vehicle's folder only gets its details.
        if store.rom_name(vid, src).is_none()
            && let Some(same) = store.find_tune_by_sha(vid, &sha)
        {
            return format!(
                "Not added. The same ROM is already here as '{}'",
                same.label
            );
        }
        let filed = self
            .mgr_store
            .as_ref()
            .map(|s| s.add_first_tune(vid, src, label, origin, rom_id));
        self.mgr_list.refresh();
        match filed {
            Some(Ok((rev, adopted))) => {
                let mut note = format!("Added '{}'", rev.label);
                if adopted {
                    note.push_str(&format!(". ROM ID {rom_id} saved for this vehicle"));
                }
                self.mgr_edit = Some(RowEdit {
                    id: rev.id,
                    label: rev.label,
                    notes: rev.notes,
                });
                note
            }
            Some(Err(e)) => format!("Adding the tune failed: {e}"),
            None => String::new(),
        }
    }

    /// write the Editor's open ROM model (edits included) to a staging
    /// file, then file it as a new revision of the open vehicle
    pub(super) fn archive_open_rom(&mut self, vid: &str) {
        let rom_id = self
            .session
            .rom
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|rs| rs.confirmed_id())
            .unwrap_or_default();
        if rom_id.is_empty() {
            self.mgr_note = "Not added. The open ROM matches no known calibration.".into();
            return;
        }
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
        self.mgr_note = match saved {
            Ok(_) => {
                let note = self.file_tune(vid, &path, "Edited ROM", "save", &rom_id);
                // The staging file goes away, so only a filed copy is a save.
                let filed = self
                    .mgr_store
                    .as_ref()
                    .zip(Store::hash_file(&path).ok())
                    .is_some_and(|(s, (sha, _))| s.find_tune_by_sha(vid, &sha).is_some());
                if !filed && let Some(rs) = self.session.rom.lock().unwrap().as_mut() {
                    rs.doc.mark_unsaved();
                }
                note
            }
            Err(e) => format!("Save failed: {e}"),
        };
        std::fs::remove_file(&path).ok();
    }

    /// Filing path for a finished REC take: with a vehicle open the
    /// take is filed under its logs/ through the store (which enforces
    /// the connected-ECU == vehicle-ECU gate, same policy as manual
    /// log imports); otherwise or on gate rejection the file stays in
    /// sessions/ and the note next to REC says why.
    pub(super) fn file_recording(&mut self, tmp: &Path, owner: Option<TakeOwner>) {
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
        let session = std::sync::Arc::clone(&self.session);
        let _filing = session.filing();
        // An agent may have filed the same recording already. The original
        // goes away, so only a complete copy counts. Two files that cannot be
        // read are not the same file.
        let logs = store.list_logs(&vid).unwrap_or_default();
        let whole = Store::hash_file(tmp).ok();
        let filed = self.session.filed_take(tmp).filter(|path| {
            logs.iter().any(|log| store.log_path(&vid, log) == *path)
                && whole.is_some()
                && Store::hash_file(path).ok() == whole
        });
        let dest = match filed {
            Some(path) => Ok(path),
            None => file_take(&store, &vid, tmp, "session recording", &status.ecu_id),
        };
        match dest {
            Ok(dest) => {
                self.session.take_filed(tmp, &dest);
                let _ = std::fs::remove_file(tmp);
                self.rec_shown = Some(dest);
                self.rec_note = "filed to vehicle".into();
                self.mgr_list.refresh();
            }
            Err(e) => {
                self.rec_shown = Some(tmp.to_path_buf());
                self.rec_note = format!("not filed: {e}");
            }
        }
    }

    /// Copy a log file into the vehicle's store.
    pub(super) fn import_log(&mut self, v: &Vehicle, path: &Path) {
        let status = self.session.worker.status.load_full();
        let Some(store) = &self.mgr_store else { return };
        let filed = if status.vin_conflict(&v.vin) {
            Err("VIN mismatch".to_owned())
        } else if self.session.writing_take(path) {
            Err("This recording is not finished. Stop it first".to_owned())
        } else {
            store
                .add_log(&v.id, path, "", &status.ecu_id)
                .map_err(|e| e.to_string())
        };
        self.mgr_list.refresh();
        self.mgr_note = match filed {
            Ok(_) => "Log added".into(),
            Err(e) => format!("Log import failed: {e}"),
        };
    }

    /// Remember the storage folder and open vehicle for the next launch.
    pub(super) fn save_manager_cfg(&self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let vehicle = self.mgr_vehicle.as_ref().map(|id| json!(id));
        let saved = save_setting(path, "manager", "root", Some(json!(self.mgr_root_text)))
            .and_then(|()| save_setting(path, "manager", "last_vehicle", vehicle));
        if let Err(e) = saved {
            log::warn!("manager config not saved: {e}");
        }
    }
}
