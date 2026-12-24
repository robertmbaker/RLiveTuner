use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use rt_comms::worker::WorkerCommand;
use rt_core::tunestore::{DtcReport, DtcSource, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Session;

#[derive(Default)]
pub(super) struct VehicleScope {
    pub(super) analysis: Option<rt_comms::wideband_analysis::Setup>,
    pub(super) wideband: Option<rt_comms::wideband::Config>,
    pub(super) wideband_error: Option<String>,
    pub(super) selected: Option<(PathBuf, String)>,
    pub(super) epoch: Arc<AtomicU64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtcTarget {
    pub vehicle_id: String,
    pub vehicle_epoch: u64,
    pub expected_ecu_id: String,
    pub connection_epoch: u64,
}

#[derive(Debug, Serialize)]
pub struct DtcHistory {
    pub vehicle_id: String,
    pub vehicle_epoch: u64,
    pub vehicle_name: String,
    pub capture_target: Option<DtcTarget>,
    pub capture_unavailable: Option<&'static str>,
    pub reports: Vec<DtcReport>,
    /// Report files that cannot be read. They are left as they are.
    pub damaged_files: Vec<String>,
}

impl Session {
    /// The operator's open vehicle, not the Vehicles tab's uncommitted draft.
    pub fn set_dtc_vehicle(&self, vehicle_id: Option<&str>) -> u64 {
        let selected =
            vehicle_id.map(|id| (self.store_root.lock().unwrap().clone(), id.to_owned()));
        let mut scope = self.dtc_scope.lock().unwrap();
        if scope.selected != selected {
            self.worker.analysis.active.store(None);
            scope.analysis = None;
            self.worker.wideband.stop();
            scope.wideband = None;
            scope.wideband_error = None;
            if let Some((root, id)) = &selected {
                match super::wideband::load_analysis(root, id) {
                    Ok(settings) => scope.analysis = settings,
                    Err(e) => scope.wideband_error = Some(e),
                }
                match super::wideband::load(root, id) {
                    Ok(config) => scope.wideband = config,
                    Err(e) => scope.wideband_error = Some(e),
                }
            }
            scope.selected = selected;
            scope.epoch.fetch_add(1, Ordering::Release);
        }
        scope.epoch.load(Ordering::Acquire)
    }

    /// The open vehicle's store and id.
    pub(crate) fn selected_vehicle(&self) -> Option<(PathBuf, String)> {
        self.dtc_scope.lock().unwrap().selected.clone()
    }

    pub(crate) fn dtc_descriptions(
        &self,
        ecu: &str,
        source: DtcSource,
        codes: &[String],
    ) -> BTreeMap<String, String> {
        let mut names = BTreeMap::new();
        if codes.is_empty() {
            return names;
        }
        if source == DtcSource::Mock {
            for (d, _) in rt_core::defs::builtin_param_set().dtcs {
                if codes.contains(&d.identifier) {
                    names.insert(d.identifier, d.name);
                }
            }
        } else if let Some(def) = self.logger_def.as_ref().filter(|def| def.matches_ecu(ecu)) {
            for d in &def.dtcs {
                if codes.contains(&d.code) {
                    let text = d
                        .name
                        .trim()
                        .strip_prefix(&d.code)
                        .unwrap_or(&d.name)
                        .trim();
                    if !text.is_empty() {
                        names
                            .entry(d.code.clone())
                            .or_insert_with(|| text.to_owned());
                    }
                }
            }
        }
        names
    }

    pub fn dtc_history(&self) -> Result<DtcHistory, String> {
        let (root, vehicle_id, vehicle_epoch) = {
            let scope = self.dtc_scope.lock().unwrap();
            let (root, id) = scope
                .selected
                .as_ref()
                .ok_or("Open a saved vehicle in Vehicles first.")?;
            (
                root.clone(),
                id.clone(),
                scope.epoch.load(Ordering::Acquire),
            )
        };
        if *self.store_root.lock().unwrap() != root {
            return Err("Vehicle store changed; refresh the selected vehicle.".into());
        }
        let store = Store::open_existing(&root).map_err(|e| e.to_string())?;
        let vehicle = store
            .saved_vehicle(&vehicle_id)
            .map_err(|e| e.to_string())?;
        let (mut reports, damaged_files) = store
            .read_dtc_reports(&vehicle_id)
            .map_err(|e| e.to_string())?;
        // Resolve pre-description reports without rewriting archived files.
        for report in &mut reports {
            if report.descriptions.is_empty() && !report.codes.is_empty() {
                report.descriptions =
                    self.dtc_descriptions(&report.ecu_id, report.source, &report.codes);
            }
        }
        let st = self.worker.status.load();
        let capture_unavailable = if vehicle.ecu_id.is_empty() {
            Some("Save an identified ECU ID on the vehicle profile before scanning.")
        } else if !st.connected || st.ecu_id.is_empty() {
            Some("Connect to an identified ECU to read DTCs.")
        } else if st.vin_conflict(&vehicle.vin) {
            Some("The ECU-reported VIN differs from the saved vehicle.")
        } else if st.obd_candidate && st.running {
            Some("Stop logging before scanning active and stored DTCs.")
        } else if !vehicle.ecu_id.eq_ignore_ascii_case(&st.ecu_id) {
            Some("The identified ECU does not match the saved vehicle.")
        } else {
            None
        };
        let capture_target = capture_unavailable.is_none().then(|| DtcTarget {
            vehicle_id: vehicle_id.clone(),
            vehicle_epoch,
            expected_ecu_id: st.ecu_id.clone(),
            connection_epoch: st.connection_epoch,
        });
        Ok(DtcHistory {
            vehicle_id,
            vehicle_epoch,
            vehicle_name: format!("{} {} {}", vehicle.year, vehicle.make, vehicle.model)
                .trim()
                .to_owned(),
            capture_target,
            capture_unavailable,
            reports,
            damaged_files,
        })
    }

    /// Delete one report of the open vehicle, on the user's own request.
    pub fn delete_dtc_report(&self, vehicle_id: &str, id: &str) -> Result<(), String> {
        let root = {
            let scope = self.dtc_scope.lock().unwrap();
            let open = scope.selected.as_ref().filter(|(_, v)| v == vehicle_id);
            open.ok_or("The open vehicle changed.")?.0.clone()
        };
        let store = Store::open_existing(&root).map_err(|e| e.to_string())?;
        store
            .delete_dtc_report(vehicle_id, id)
            .map_err(|e| e.to_string())?;
        let args = serde_json::json!({"vehicle_id": vehicle_id, "report_id": id});
        self.audit("ui", "delete_dtc_report", &args, "ok");
        Ok(())
    }

    pub(crate) fn capture_active_dtcs(&self, args: &Value) -> Result<DtcReport, String> {
        let (root, id, epoch) = {
            let scope = self.dtc_scope.lock().unwrap();
            let (root, id) = scope
                .selected
                .as_ref()
                .ok_or("open a saved vehicle before capturing DTCs")?;
            (root.clone(), id.clone(), scope.epoch.clone())
        };
        let expected_epoch = args["vehicle_epoch"]
            .as_u64()
            .ok_or("vehicle_epoch is required")?;
        let fields = args.as_object().ok_or("expected capture arguments")?;
        if fields.keys().any(|k| {
            !matches!(
                k.as_str(),
                "vehicle_id"
                    | "vehicle_epoch"
                    | "expected_ecu_id"
                    | "connection_epoch"
                    | "mileage_mi"
            )
        }) {
            return Err("unexpected capture arguments".into());
        }
        if args["vehicle_id"].as_str() != Some(id.as_str())
            || epoch.load(Ordering::Acquire) != expected_epoch
            || *self.store_root.lock().unwrap() != root
        {
            return Err("selected vehicle changed; refresh DTC history before capturing".into());
        }
        let mileage = fields
            .get("mileage_mi")
            .map(|v| {
                v.as_u64()
                    .ok_or("mileage_mi must be a nonnegative whole number of US miles")
            })
            .transpose()?;
        let ecu = args["expected_ecu_id"]
            .as_str()
            .filter(|e| !e.is_empty())
            .ok_or("identified ECU ID is required")?;
        let connection_epoch = args["connection_epoch"]
            .as_u64()
            .ok_or("connection_epoch is required")?;
        let st = self.worker.status.load_full();
        if !st.connected || st.ecu_id != ecu || st.connection_epoch != connection_epoch {
            return Err("active DTC target changed or is not identified".into());
        }
        let store = Store::open_existing(&root).map_err(|e| e.to_string())?;
        let car = store.saved_vehicle(&id).map_err(|e| e.to_string())?;
        if st.vin_conflict(&car.vin) || !car.ecu_id.eq_ignore_ascii_case(ecu) {
            return Err("identified ECU does not match the saved vehicle".into());
        }
        let (reply, rx) = mpsc::channel();
        let budget = Duration::from_secs(15);
        self.worker
            .send(WorkerCommand::ReadActiveDtcs {
                expected_ecu_id: ecu.to_owned(),
                connection_epoch,
                selection_epoch: (epoch.clone(), expected_epoch),
                deadline: Instant::now() + budget,
                reply,
            })
            .map_err(|e| e.to_string())?;
        let (codes, stored) = rx
            .recv_timeout(budget)
            .map_err(|e| format!("active DTC scan did not complete: {e}"))?
            .map_err(|e| e.to_string())?;
        let scope = self.dtc_scope.lock().unwrap();
        if scope.epoch.load(Ordering::Acquire) != expected_epoch
            || *self.store_root.lock().unwrap() != root
        {
            return Err("selected vehicle changed during scan; report not filed".into());
        }
        let current = self.worker.status.load();
        if !current.connected
            || current.connection_epoch != connection_epoch
            || current.ecu_id != ecu
        {
            return Err("ECU connection changed during scan; report not filed".into());
        }
        let source = if st.simulated_diagnostics {
            DtcSource::Mock
        } else {
            DtcSource::SsmActive
        };
        let all = [codes.as_slice(), stored.codes()].concat();
        let descriptions = self.dtc_descriptions(ecu, source, &all);
        store
            .file_dtc_report(&id, ecu, mileage, source, codes, stored, descriptions)
            .map_err(|e| format!("could not file DTC report: {e}"))
    }
}
