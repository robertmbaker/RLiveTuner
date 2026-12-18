//! Resolve ownership once, before a read or write can disconnect the ECU.
use super::Session;
use rt_core::{snapshot::WorkerStatus, tunestore::Store};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

impl Session {
    pub fn vehicle_epoch(&self) -> u64 {
        self.dtc_scope.lock().unwrap().epoch.load(Ordering::Acquire)
    }

    /// No selection is distinct from a stale or mismatched selection.
    pub fn vehicle_artifact_root(&self, status: &WorkerStatus) -> Result<Option<PathBuf>, String> {
        let selected = self.dtc_scope.lock().unwrap().selected.clone();
        let Some((root, id)) = selected else {
            return Ok(None);
        };
        if root != *self.store_root.lock().unwrap() {
            return Err("Vehicle store changed. Reopen the vehicle.".into());
        }
        let vehicle = Store::open_existing(&root)
            .and_then(|store| store.saved_vehicle(&id))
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
        std::path::absolute(root.join("vehicles").join(id))
            .map(Some)
            .map_err(|e| e.to_string())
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
