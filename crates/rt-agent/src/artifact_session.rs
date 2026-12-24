//! Resolve ownership once, before a read or write can disconnect the ECU.
use super::Session;
use rt_core::snapshot::WorkerStatus;
use rt_core::tunestore::{Store, Vehicle};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// The copy of a saved ROM in the open vehicle's folder.
pub struct KeptRom {
    pub path: PathBuf,
    /// the vehicle had no ROM ID and now has this ROM's
    pub adopted_id: bool,
}

impl Session {
    pub fn vehicle_epoch(&self) -> u64 {
        self.dtc_scope.lock().unwrap().epoch.load(Ordering::Acquire)
    }

    /// The open vehicle and its store. No selection is distinct from a stale
    /// or mismatched selection.
    pub fn open_vehicle(&self, status: &WorkerStatus) -> Result<Option<(Store, Vehicle)>, String> {
        let selected = self.dtc_scope.lock().unwrap().selected.clone();
        let Some((root, id)) = selected else {
            return Ok(None);
        };
        if root != *self.store_root.lock().unwrap() {
            return Err("Vehicle store changed. Reopen the vehicle.".into());
        }
        let (store, vehicle) = Store::open_existing(&root)
            .and_then(|store| store.saved_vehicle(&id).map(|v| (store, v)))
            .map_err(|e| format!("Cannot open the selected vehicle: {e}"))?;
        if status.connected {
            if status.vin_conflict(&vehicle.vin) {
                return Err("VIN mismatch. Check the open vehicle before saving.".into());
            }
            if !vehicle.ecu_id.trim().is_empty()
                && !vehicle
                    .ecu_id
                    .trim()
                    .eq_ignore_ascii_case(status.ecu_id.trim())
            {
                return Err("ECU ID mismatch. Check the open vehicle before saving.".into());
            }
        }
        Ok(Some((store, vehicle)))
    }

    /// The folder that holds everything about the open vehicle.
    pub fn vehicle_artifact_root(&self, status: &WorkerStatus) -> Result<Option<PathBuf>, String> {
        self.open_vehicle(status)?
            .map(|(store, v)| std::path::absolute(store.root().join("vehicles").join(v.id)))
            .transpose()
            .map_err(|e| e.to_string())
    }

    /// A ROM file was just written. List it if it is in a vehicle's folder,
    /// otherwise keep a copy with the open vehicle.
    pub fn keep_saved_rom(&self, path: &Path, rom_id: &str) -> Result<Option<KeptRom>, String> {
        let root = self.store_root.lock().unwrap().clone();
        if let Ok(store) = Store::open_existing(&root)
            && (store
                .rom_written(path, "save", rom_id)
                .map_err(|e| e.to_string())?
                || store.holds(path))
        {
            return Ok(None);
        }
        let Some((store, vehicle)) = self.open_vehicle(&self.worker.status.load())? else {
            return Ok(None);
        };
        store.index_tunes(&vehicle.id).map_err(|e| e.to_string())?;
        let (sha, _) = Store::hash_file(path).map_err(|e| e.to_string())?;
        if store.find_tune_by_sha(&vehicle.id, &sha).is_some() {
            return Ok(None);
        }
        let label = path.file_stem().unwrap_or_default().to_string_lossy();
        store
            .add_first_tune(&vehicle.id, path, &label, "save", rom_id)
            .map(|(rev, adopted_id)| {
                Some(KeptRom {
                    path: store.tune_path(&vehicle.id, &rev),
                    adopted_id,
                })
            })
            .map_err(|e| e.to_string())
    }

    /// Write an SD card logging setup and keep a copy with the open vehicle.
    /// Returns what became of the copy, or nothing without an open vehicle.
    pub fn save_logcfg(&self, path: &Path, text: &str) -> Result<String, String> {
        std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))?;
        let copy = self
            .vehicle_artifact_root(&self.worker.status.load())
            .and_then(|root| {
                let Some(root) = root else { return Ok(false) };
                std::fs::write(root.join("logcfg.txt"), text).map_err(|e| e.to_string())?;
                Ok(true)
            });
        Ok(match copy {
            Ok(true) => "A copy is with the open vehicle".into(),
            Ok(false) => String::new(),
            Err(e) => format!("No copy kept with the vehicle: {e}"),
        })
    }

    pub fn vehicle_rom_dir(&self, status: &WorkerStatus) -> Result<Option<PathBuf>, String> {
        self.vehicle_artifact_root(status)?
            .map(|root| {
                let dir = root.join("roms");
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("Cannot prepare {}: {e}", dir.display()))?;
                Ok(dir)
            })
            .transpose()
    }
}
