use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::sleep;
use std::time::{Duration, Instant};

use rt_agent::{hub::Session, mcp, policy::Policy};
use rt_comms::{
    CanFrame, Framing, Phy,
    ecusim::EcuSim,
    mockphy::MockCanPhy,
    worker::{WorkerCommand, read_log_csv},
};
use rt_core::{Result, loggerdef::LoggerDef, marker::MarkerTrigger, tunestore::Store};
use serde_json::{Value, json};

const ECU: &str = "52125A5007";
const SWITCH_ADDR: u32 = 0x64;
const SWITCH_BIT: u32 = 5;

fn until(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(4);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for mock state");
        sleep(Duration::from_millis(5));
    }
}

struct SwitchMock(MockCanPhy, Arc<AtomicBool>);

impl Phy for SwitchMock {
    fn initialize(&mut self) -> Result<()> {
        self.0.initialize()
    }
    fn terminate(&mut self) {
        self.0.terminate();
    }
    fn framing(&self) -> Framing {
        self.0.framing()
    }
    fn read(&mut self, n: usize, ms: u32) -> Vec<CanFrame> {
        self.0.read(n, ms)
    }
    fn clear_buffers(&mut self) {
        self.0.clear_buffers();
    }
    fn write(&mut self, id: u32, payload: &[u8], ms: u32) -> Result<()> {
        assert!(
            matches!(payload[0], 0xAA | 0xA8),
            "unexpected non-read request {payload:02X?}"
        );
        self.0
            .ecu_mut()
            .set_dtc(SWITCH_ADDR, SWITCH_BIT, self.1.load(Ordering::SeqCst));
        self.0.ecu_mut().set_dtc(SWITCH_ADDR, 1, true); // another bit on the same byte is always set
        self.0.write(id, payload, ms)
    }
}

#[test]
fn definition_switch_is_read_only_and_requires_release_per_take_and_link() {
    let defs = LoggerDef::load_from_bytes("fixture.xml", br#"
        <logger_definitions><protocol id="SSM"><ecuparams>
          <ecuparam id="E31" name="Test Value"><ecu id="52125A5007"><address>0xDC</address></ecu></ecuparam>
        </ecuparams><switches>
          <switch id="S154" name="Cruise Control Cancel Switch" byte="0xD7" bit="0"/>
          <switch id="S20" name="Rear Defogger Switch" byte="0x64" bit="5"/>
          <switch id="S63" name="Clutch Switch" byte="0x121" bit="7"/>
          <switch id="S67" name="Brake Switch" byte="0x121" bit="3"/>
          <switch id="S133" name="Cruise Control System Status" byte="0x121" bit="0"/>
          <switch id="S65" name="Cruise Control System Status" byte="0x121" bit="5"/>
          <switch id="S999" name="Cruise Control Cancel Switch" byte="0xD7" bit="0"/>
          <switch id="malformed" name="Missing bit" byte="0xD8"/>
        </switches></protocol></logger_definitions>"#).unwrap();
    let s = Session::start(80, Some(defs));
    let state = Arc::new(AtomicBool::new(true));
    let connect = || {
        s.worker
            .send(WorkerCommand::Connect {
                phy: Box::new(SwitchMock(MockCanPhy::new(EcuSim::new()), state.clone())),
                label: "switch-mock".into(),
            })
            .unwrap()
    };
    let dir = std::env::temp_dir().join(format!(
        "rt-marker-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap()
    ));
    let store = Store::open(&dir).unwrap();
    *s.store_root.lock().unwrap() = dir.clone();
    let mut vehicle = store.create_vehicle("Test", "A", "2005").unwrap();
    vehicle.ecu_id = ECU.into();
    store.update_vehicle(vehicle.clone()).unwrap();
    let other = store.create_vehicle("Test", "B", "2005").unwrap();
    s.set_marker_vehicle(Some(&vehicle.id)).unwrap();
    assert_eq!(s.marker_trigger(), MarkerTrigger::Off);
    assert!(s.marker_status().switches.is_empty());
    connect();
    until(|| s.worker.status.load().connected);
    let catalog = s.marker_status().switches;
    let cancel = catalog.iter().find(|sw| sw.id == "S154").unwrap();
    assert_eq!((cancel.address, cancel.bit), (0xD7, 0));
    assert_eq!(
        catalog.iter().map(|sw| sw.id.as_str()).collect::<Vec<_>>(),
        ["S154", "S20"]
    );
    assert!(
        s.save_marker_trigger(
            None,
            MarkerTrigger::EcuSwitch {
                switch_id: "S67".into()
            }
        )
        .is_err()
    );
    let rejected = MarkerTrigger::EcuSwitch {
        switch_id: "S67".into(),
    };
    store.save_marker_trigger(&other.id, &rejected).unwrap(); // existing config from before filtering
    s.set_marker_vehicle(Some(&other.id)).unwrap();
    assert!(s.set_marker_test(true).is_err());
    assert_eq!(s.marker_status().pressed, None);
    store
        .save_marker_trigger(&other.id, &MarkerTrigger::Off)
        .unwrap();
    s.set_marker_vehicle(Some(&vehicle.id)).unwrap();
    let config = MarkerTrigger::EcuSwitch {
        switch_id: "S20".into(),
    };
    s.save_marker_trigger(None, config.clone()).unwrap();
    assert_eq!(store.marker_trigger(&vehicle.id).unwrap(), config);
    s.set_marker_vehicle(Some(&other.id)).unwrap();
    assert_eq!(s.marker_trigger(), MarkerTrigger::Off);
    s.set_marker_vehicle(Some(&vehicle.id)).unwrap();
    assert_eq!(s.marker_trigger(), config);

    s.set_marker_test(true).unwrap();
    until(|| s.marker_status().pressed == Some(true));
    assert_eq!(
        s.worker.status.load().total_samples,
        0,
        "test must not start telemetry"
    );
    assert!(s.worker.markers.events().is_empty());
    s.set_recording(true).unwrap(); // switch is already held
    assert!(!s.marker_status().testing);
    s.command(WorkerCommand::Start);
    until(|| s.worker.status.load().total_samples > 2 && s.marker_status().pressed == Some(true));
    assert!(s.worker.markers.events().is_empty());
    let press = |want| {
        state.store(false, Ordering::SeqCst);
        until(|| s.marker_status().pressed == Some(false));
        state.store(true, Ordering::SeqCst);
        until(|| s.marker_status().pressed == Some(true));
        assert_eq!(s.worker.markers.events().len(), want);
    };
    press(1);
    let after_press = s.worker.status.load().total_samples;
    until(|| s.worker.status.load().total_samples >= after_press + 3);
    assert_eq!(
        s.worker.markers.events().len(),
        1,
        "held switch must not repeat"
    );
    s.disconnect().unwrap();
    until(|| !s.worker.status.load().connected);
    connect();
    until(|| s.marker_status().pressed == Some(true));
    assert_eq!(
        s.worker.markers.events().len(),
        1,
        "held switch at reconnect is not a press"
    );
    press(2);
    s.set_recording(false).unwrap();
    let path = s.csv_path();
    until(|| s.csv_write_result(&path).is_some());
    s.csv_write_result(&path).unwrap().unwrap();
    let log = read_log_csv(&path).unwrap();
    assert_eq!(
        log.markers
            .iter()
            .map(|m| m.label.as_str())
            .collect::<Vec<_>>(),
        ["Rear Defogger Switch", "Rear Defogger Switch"]
    );
    assert!(log.markers[1].time_ms > log.markers[0].time_ms);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mcp_marker_tools_are_discoverable_policy_gated_and_round_trip_labels() {
    let s = Session::start(30, None);
    let dir = std::env::temp_dir().join(format!(
        "rt-marker-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap()
    ));
    let store = Store::open(&dir).unwrap();
    *s.store_root.lock().unwrap() = dir.clone();
    let v = store.create_vehicle("MCP", "Fixture", "2005").unwrap();
    s.set_marker_vehicle(Some(&v.id)).unwrap();
    let call = |name: &str, arguments: Value| {
        mcp::dispatch(&json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":name,"arguments":arguments}}), &s).unwrap()
    };
    let names = [
        "get_marker_trigger",
        "set_marker_trigger",
        "set_marker_test",
        "add_log_marker",
    ];
    let listed = mcp::dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}), &s).unwrap();
    for name in names {
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    let trigger = json!({"mode":"keyboard","key":"F9"});
    s.set_policy(Policy::ReadOnly);
    assert_ne!(call(names[0], json!({}))["result"]["isError"], true);
    for (name, args) in [
        (names[1], json!({"trigger":trigger})),
        (names[2], json!({"enabled":true})),
        (names[3], json!({})),
    ] {
        let response = call(name, args);
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("policy: read-only")
        );
    }
    s.set_policy(Policy::Unattended);
    assert_ne!(
        call(names[1], json!({"trigger":trigger}))["result"]["isError"],
        true
    );
    assert_eq!(
        store.marker_trigger(&v.id).unwrap(),
        MarkerTrigger::Keyboard { key: "F9".into() }
    );
    assert_ne!(
        call(names[2], json!({"enabled":true}))["result"]["isError"],
        true
    );
    assert!(s.marker_status().testing);
    let label = "pull, \"one\" — done";
    assert_eq!(
        call(names[3], json!({"label":label}))["result"]["isError"],
        true
    );
    s.set_recording(true).unwrap();
    assert!(!s.marker_status().testing);
    assert_ne!(
        call(names[3], json!({"label":label}))["result"]["isError"],
        true
    );
    s.set_recording(false).unwrap();
    let path = s.csv_path();
    until(|| s.csv_write_result(&path).is_some());
    assert_eq!(s.csv_write_result(&path).unwrap().unwrap().rows, 0);
    let log = read_log_csv(&path).unwrap();
    assert_eq!(log.markers[0].label, label);
    assert_eq!(log.markers[0].time_ms, 0.0);
    assert!(log.times_ms.is_empty());
    let r = call("read_csv_log", json!({"path":path}));
    let data: Value =
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(data["markers"][0]["label"], label);

    let csv_a = dir.join("A.csv");
    let csv_b = dir.join("B.csv");
    let numeric_fixture = "sample,time,RPM [rpm],__rlivetuner_marker\n1,0.000,3000,\n2,0.010,,upshift\n3,0.025,3200,\n";
    std::fs::write(&csv_a, numeric_fixture).unwrap();
    std::fs::write(&csv_b, numeric_fixture).unwrap();
    let response = call(
        "compare_csv_logs",
        json!({"path_a":csv_a,"path_b":csv_b,"b_offset_s":0.125}),
    );
    let data: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        data["overlays"][0]["markers"][0],
        json!({"label":"upshift","time_s":0.010})
    );
    assert_eq!(
        data["overlays"][1]["markers"][0],
        json!({"label":"upshift","time_s":0.135})
    );
    assert_eq!(data["overlays"][1]["samples"], 2);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
