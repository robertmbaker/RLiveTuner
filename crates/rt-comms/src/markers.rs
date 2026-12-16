//! Read-only ECU-switch marker capture and CSV event stream.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam_channel::Sender;
use rt_core::{loggerdef::LoggerDef, snapshot::SampleFrame};
use serde::Serialize;

pub(crate) const CSV_MARKER: &str = "__rlivetuner_marker";

#[derive(Clone, Debug, Serialize)]
pub struct MarkerEvent {
    pub t_micros: i64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogMarker {
    pub time_ms: f64,
    pub label: String,
}

pub enum TakeInput {
    Sample(SampleFrame),
    Marker(MarkerEvent),
}

pub struct MarkerTake {
    pub id: u64,
    pub tx: Sender<TakeInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MarkerSwitch {
    pub id: String,
    pub name: String,
    pub address: u32,
    pub bit: u8,
}

#[derive(Default)]
pub struct SwitchRequest {
    pub id: Option<String>,
    pub test: bool,
    pub expected_ecu: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SwitchObservation {
    pub switch_id: Option<String>,
    pub pressed: Option<bool>,
}

pub struct MarkerPort {
    request: ArcSwap<SwitchRequest>,
    pub switches: ArcSwap<Vec<MarkerSwitch>>,
    pub observation: ArcSwap<SwitchObservation>,
    take: ArcSwapOption<MarkerTake>,
    events: Mutex<VecDeque<MarkerEvent>>,
    pub(crate) epoch: Instant,
}

impl MarkerPort {
    pub(crate) fn new() -> Self {
        Self {
            request: ArcSwap::default(),
            switches: ArcSwap::default(),
            observation: ArcSwap::default(),
            take: ArcSwapOption::empty(),
            events: Mutex::default(),
            epoch: Instant::now(),
        }
    }

    pub fn configure(&self, request: SwitchRequest) {
        let _events = self.events.lock().unwrap();
        self.request.store(Arc::new(request));
        self.observation.store(Arc::default());
    }

    pub fn set_take(&self, take: Option<Arc<MarkerTake>>) {
        let _events = self.events.lock().unwrap();
        self.take.store(take);
    }

    pub fn take_id(&self) -> Option<u64> {
        self.take.load().as_ref().map(|take| take.id)
    }

    pub fn events(&self) -> Vec<MarkerEvent> {
        let now = self.now_micros();
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| now - e.t_micros <= 120_000_000)
            .cloned()
            .collect()
    }

    pub fn emit(&self, take_id: u64, event: MarkerEvent) -> bool {
        self.emit_for(take_id, event, None)
    }

    fn emit_for(
        &self,
        take_id: u64,
        event: MarkerEvent,
        request: Option<&Arc<SwitchRequest>>,
    ) -> bool {
        let mut events = self.events.lock().unwrap();
        if request.is_some_and(|r| !Arc::ptr_eq(&self.request.load(), r)) {
            return false;
        }
        let Some(take) = self.take.load_full().filter(|take| take.id == take_id) else {
            return false;
        };
        if take.tx.send(TakeInput::Marker(event.clone())).is_err() {
            return false;
        }
        events.push_back(event);
        while events.len() > 1_024 {
            events.pop_front();
        }
        true
    }

    pub fn now_micros(&self) -> i64 {
        self.epoch.elapsed().as_micros() as i64
    }
}

pub(crate) struct SwitchRead {
    request: Arc<SwitchRequest>,
    catalog: Arc<Vec<MarkerSwitch>>,
    index: usize,
    take_id: Option<u64>,
}

impl SwitchRead {
    pub fn address(&self) -> u32 {
        self.catalog[self.index].address
    }
}

#[derive(Default)]
pub(crate) struct SwitchTracker {
    config: Option<Arc<SwitchRequest>>,
    take_id: Option<u64>,
    catalog: Option<Arc<Vec<MarkerSwitch>>>,
    index: Option<usize>,
    last: Option<bool>,
}

impl SwitchTracker {
    pub fn resolve(&mut self, port: &MarkerPort, ecu: &str, connected: bool) -> Option<SwitchRead> {
        let request = port.request.load_full();
        let take_id = if request.id.is_some() {
            port.take_id()
        } else {
            None
        };
        if !connected
            || request.id.is_none()
            || (!request.test && take_id.is_none())
            || (!request.expected_ecu.is_empty() && request.expected_ecu != ecu)
        {
            self.reset(port);
            return None;
        }
        let catalog = port.switches.load_full();
        if self.take_id != take_id
            || !self
                .config
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &request))
            || !self
                .catalog
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &catalog))
        {
            self.reset(port);
            self.config = Some(request.clone());
            self.catalog = Some(catalog.clone());
            self.take_id = take_id;
            self.index = catalog
                .iter()
                .position(|s| Some(&s.id) == request.id.as_ref());
        }
        self.index.map(|index| SwitchRead {
            request,
            catalog,
            index,
            take_id,
        })
    }

    pub fn reset(&mut self, port: &MarkerPort) {
        self.last = None;
        if port.observation.load().switch_id.is_some() {
            port.observation
                .store(Arc::new(SwitchObservation::default()));
        }
    }

    pub fn observe(
        &mut self,
        port: &MarkerPort,
        read: &SwitchRead,
        raw: Option<u8>,
        t_micros: i64,
    ) {
        if !Arc::ptr_eq(&port.request.load(), &read.request) || port.take_id() != read.take_id {
            self.reset(port);
            return;
        }
        let switch = &read.catalog[read.index];
        let pressed = raw.map(|v| v & (1 << switch.bit) != 0);
        if self.last == Some(false)
            && pressed == Some(true)
            && !read.request.test
            && let Some(take_id) = read.take_id
        {
            port.emit_for(
                take_id,
                MarkerEvent {
                    t_micros,
                    label: switch.name.clone(),
                },
                Some(&read.request),
            );
        }
        if self.last != pressed || port.observation.load().switch_id.is_none() {
            port.observation.store(Arc::new(SwitchObservation {
                switch_id: Some(switch.id.clone()),
                pressed,
            }));
        }
        self.last = pressed;
    }
}

pub(crate) fn active_switches(logger: Option<&LoggerDef>, ecu: &str) -> Vec<MarkerSwitch> {
    // Verified driver-operated controls in the SSM logger_STD_EN_v290 definitions.
    // Match the complete definition, not a name substring or a bare ID. Never
    // infer a marker from pedals, controller state, or another bit in the byte.
    const DRIVER_SWITCHES: &[(&str, &str, u32, u8)] = &[
        ("S20", "Rear Defogger Switch", 0x64, 5),
        ("S65", "Cruise Control Set/Coast Switch", 0x121, 5),
        ("S66", "Cruise Control Resume/Accelerate Switch", 0x121, 4),
        ("S68", "Cruise Control Main Toggle Switch", 0x121, 1),
        ("S154", "Cruise Control Cancel Switch", 0xd7, 0),
    ];
    let Some(def) = logger.filter(|def| def.matches_ecu(ecu)) else {
        return Vec::new();
    };
    let mut ids = BTreeMap::new();
    for s in &def.switches {
        // Duplicate IDs are ambiguous, even when one entry is malformed.
        ids.entry(&s.id)
            .and_modify(|s| *s = None)
            .or_insert(Some(s));
    }
    let mut switches: Vec<_> = ids
        .into_values()
        .flatten()
        .filter(|s| DRIVER_SWITCHES.contains(&(s.id.as_str(), s.name.as_str(), s.byte_addr, s.bit)))
        .map(|s| MarkerSwitch {
            id: s.id.clone(),
            name: s.name.clone(),
            address: s.byte_addr,
            bit: s.bit,
        })
        .collect();
    switches.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    switches
}
