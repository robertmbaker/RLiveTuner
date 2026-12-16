use rt_comms::markers::{MarkerEvent, MarkerSwitch, SwitchRequest};
use rt_core::{
    marker::{MARKER_KEYS, MarkerTrigger},
    tunestore::Store,
};
use serde::Serialize;

use super::Session;

#[derive(Default)]
pub(super) struct MarkerConfig {
    vehicle_id: Option<String>,
    expected_ecu: String,
    trigger: MarkerTrigger,
    testing: bool,
    keyboard_level: Option<bool>,
}

#[derive(Serialize)]
pub struct MarkerStatus {
    pub vehicle_id: Option<String>,
    pub trigger: MarkerTrigger,
    pub testing: bool,
    pub pressed: Option<bool>,
    pub switches: Vec<MarkerSwitch>,
    pub ecu_mismatch: bool,
}

impl Session {
    fn marker_store(&self) -> Result<Store, String> {
        Store::open(self.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())
    }

    fn publish_marker_config(&self, config: &MarkerConfig) {
        self.worker.markers.configure(SwitchRequest {
            id: match &config.trigger {
                MarkerTrigger::EcuSwitch { switch_id } => Some(switch_id.clone()),
                _ => None,
            },
            test: config.testing,
            expected_ecu: config.expected_ecu.clone(),
        });
    }

    pub(super) fn cancel_marker_test(&self, config: &mut MarkerConfig) {
        if config.testing {
            config.testing = false;
            config.keyboard_level = None;
            self.publish_marker_config(config);
        }
    }

    /// Set the marker context when the app opens/closes a vehicle or changes stores.
    pub fn set_marker_vehicle(&self, vehicle_id: Option<&str>) -> Result<(), String> {
        let mut config = self.marker_config.lock().unwrap();
        *config = MarkerConfig::default();
        let loaded = (|| {
            if let Some(id) = vehicle_id {
                let store = self.marker_store()?;
                let trigger = store.marker_trigger(id).map_err(|e| e.to_string())?;
                let vehicle = store.get_vehicle(id).ok_or("unknown vehicle")?;
                config.trigger = trigger;
                config.expected_ecu = vehicle.ecu_id;
                config.vehicle_id = Some(id.to_owned());
            }
            Ok(())
        })();
        self.publish_marker_config(&config);
        loaded
    }

    pub fn marker_trigger(&self) -> MarkerTrigger {
        self.marker_config.lock().unwrap().trigger.clone()
    }

    pub fn saved_marker_trigger(&self, vehicle_id: &str) -> Result<MarkerTrigger, String> {
        self.marker_store()?
            .marker_trigger(vehicle_id)
            .map_err(|e| e.to_string())
    }

    pub fn marker_status(&self) -> MarkerStatus {
        let config = self.marker_config.lock().unwrap();
        let st = self.worker.status.load();
        let ecu_mismatch =
            st.connected && !config.expected_ecu.is_empty() && config.expected_ecu != st.ecu_id;
        let observation = self.worker.markers.observation.load();
        let pressed = match &config.trigger {
            MarkerTrigger::EcuSwitch { switch_id } if st.connected && !ecu_mismatch => {
                (observation.switch_id.as_ref() == Some(switch_id))
                    .then_some(observation.pressed)
                    .flatten()
            }
            MarkerTrigger::Keyboard { .. } if config.testing => config.keyboard_level,
            _ => None,
        };
        MarkerStatus {
            vehicle_id: config.vehicle_id.clone(),
            trigger: config.trigger.clone(),
            testing: config.testing,
            pressed,
            switches: if st.connected && !ecu_mismatch {
                self.worker.markers.switches.load().to_vec()
            } else {
                Vec::new()
            },
            ecu_mismatch,
        }
    }

    pub fn save_marker_trigger(
        &self,
        vehicle_id: Option<&str>,
        trigger: MarkerTrigger,
    ) -> Result<(), String> {
        let mut config = self.marker_config.lock().unwrap();
        let vid = vehicle_id
            .or(config.vehicle_id.as_deref())
            .ok_or("open a vehicle first")?
            .to_owned();
        let store = self.marker_store()?;
        // Validate this ID through the store before any further path access.
        store.marker_trigger(&vid).map_err(|e| e.to_string())?;
        let v = store.get_vehicle(&vid).ok_or("unknown vehicle")?;
        match &trigger {
            MarkerTrigger::Off => {}
            MarkerTrigger::Keyboard { key } if MARKER_KEYS.contains(&key.as_str()) => {}
            MarkerTrigger::Keyboard { .. } => return Err("choose a supported marker key".into()),
            MarkerTrigger::EcuSwitch { switch_id } => {
                let st = self.worker.status.load();
                if !st.connected
                    || (!v.ecu_id.is_empty() && v.ecu_id != st.ecu_id)
                    || !self
                        .worker
                        .markers
                        .switches
                        .load()
                        .iter()
                        .any(|s| s.id == *switch_id)
                {
                    return Err(
                        "choose an allowlisted driver switch from the connected ECU's active logger definitions".into(),
                    );
                }
            }
        }
        store
            .save_marker_trigger(&vid, &trigger)
            .map_err(|e| e.to_string())?;
        if store.marker_trigger(&vid).map_err(|e| e.to_string())? != trigger {
            return Err("saved marker trigger failed verification".into());
        }
        if config.vehicle_id.as_deref() == Some(&vid) {
            config.trigger = trigger;
            config.expected_ecu = v.ecu_id;
            config.testing = false;
            config.keyboard_level = None;
            self.publish_marker_config(&config);
        }
        Ok(())
    }

    pub fn set_marker_test(&self, on: bool) -> Result<(), String> {
        let mut config = self.marker_config.lock().unwrap();
        if on {
            if self.worker.markers.take_id().is_some() {
                return Err("stop recording before testing the trigger".into());
            }
            match &config.trigger {
                MarkerTrigger::Off => return Err("configure a marker trigger first".into()),
                MarkerTrigger::EcuSwitch { switch_id } => {
                    let st = self.worker.status.load();
                    if !st.connected
                        || (!config.expected_ecu.is_empty() && config.expected_ecu != st.ecu_id)
                        || !self
                            .worker
                            .markers
                            .switches
                            .load()
                            .iter()
                            .any(|s| s.id == *switch_id)
                    {
                        return Err(
                            "connect the vehicle with the selected driver switch available, or choose a supported trigger".into(),
                        );
                    }
                }
                MarkerTrigger::Keyboard { .. } => {}
            }
        }
        if config.testing != on {
            config.testing = on;
            config.keyboard_level = None;
            self.publish_marker_config(&config);
        }
        Ok(())
    }

    /// UI keyboard input only: caller supplies fresh non-repeated presses from a focused window.
    pub fn marker_keyboard_input(
        &self,
        key: &str,
        level: Option<bool>,
        press: bool,
        take_id: Option<u64>,
    ) {
        let mut config = self.marker_config.lock().unwrap();
        if !matches!(&config.trigger, MarkerTrigger::Keyboard { key: configured } if configured == key)
        {
            return;
        }
        config.keyboard_level = level;
        if press
            && !config.testing
            && let Some(take_id) = take_id
        {
            self.worker.markers.emit(
                take_id,
                MarkerEvent {
                    label: format!("Keyboard {key}"),
                    t_micros: self.worker.markers.now_micros(),
                },
            );
        }
    }

    pub fn add_log_marker(&self, label: Option<&str>) -> Result<MarkerEvent, String> {
        let label = label.unwrap_or("").trim();
        if label.chars().count() > 120 || label.chars().any(char::is_control) {
            return Err("marker label must be at most 120 characters on one line".into());
        }
        let label = if label.is_empty() { "Marker" } else { label };
        let port = &self.worker.markers;
        let take_id = port
            .take_id()
            .ok_or("start recording before adding a marker")?;
        let event = MarkerEvent {
            t_micros: port.now_micros(),
            label: label.to_owned(),
        };
        if !port.emit(take_id, event.clone()) {
            return Err("recording ended or its CSV writer stopped".into());
        }
        Ok(event)
    }
}
