use std::time::{Duration, Instant};

use rt_agent::{hub::Session, policy::Policy, registry};
use serde_json::{Value, json};

fn connected() -> std::sync::Arc<Session> {
    let s = Session::start(30, None);
    s.connect("mock").unwrap();
    wait_for(&s, |st| st.connected);
    s
}

fn wait_for(s: &Session, predicate: impl Fn(&rt_core::snapshot::WorkerStatus) -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !predicate(&s.worker.status.load()) {
        assert!(Instant::now() < end, "worker did not reach expected state");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn target(s: &Session) -> Value {
    let st = registry::call(s, "worker_status", &json!({}), "agent").unwrap();
    json!({"expected_ecu_id":st["ecu_id"],"connection_epoch":st["connection_epoch"]})
}

#[test]
fn registry_lists_stored_diagnostics_as_actions() {
    for name in [
        "read_stored_dtcs",
        "read_freeze_frames",
        "clear_dtcs",
        "clear_adaptations",
    ] {
        assert!(
            registry::tools().iter().any(|t| t.name == name && t.action),
            "missing diagnostic action {name}"
        );
    }
}

#[test]
fn stored_records_are_distinct_from_active_polling_and_clear_together() {
    let s = connected();
    s.set_policy(Policy::Unattended);
    let args = target(&s);
    assert_eq!(
        registry::call(&s, "list_dtcs", &json!({}), "agent").unwrap(),
        json!([])
    );
    assert_eq!(s.worker.status.load().total_samples, 0);
    let invoke = |name| registry::call(&s, name, &args, "agent").unwrap();
    assert_eq!(
        invoke("read_stored_dtcs")["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
    let frames = invoke("read_freeze_frames");
    assert_eq!(frames["source"], "mock");
    assert_eq!(
        frames["freeze_frames"],
        json!([{"code":"P0301","rpm":2240,"coolant_c":88,"vehicle_speed_kph":54}])
    );
    assert!(
        registry::call(&s, "clear_dtcs", &args, "agent")
            .unwrap_err()
            .contains("confirm")
    );
    assert_eq!(
        invoke("read_stored_dtcs")["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
    let mut confirmed = args.clone();
    confirmed["confirm"] = json!(true);
    let queued = registry::call(&s, "clear_dtcs", &confirmed, "agent").unwrap();
    assert_eq!(queued["queued"], true);
    assert_eq!(
        invoke("read_stored_dtcs")["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
    let conf = s
        .take_confirmation(queued["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    let out = registry::run_approved(&s, &conf.tool, &conf.args).unwrap();
    assert_eq!(out["removed_dtcs"], 2);
    assert_eq!(out["removed_frames"], 1);
    assert_eq!(invoke("read_stored_dtcs")["stored_dtcs"], json!([]));
    assert_eq!(invoke("read_freeze_frames")["freeze_frames"], json!([]));
    let audit = std::fs::read_to_string(&s.audit_path).unwrap();
    let records: Vec<Value> = audit
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(records.iter().any(|r| r["tool"] == "clear_dtcs"
        && r["args"] == confirmed
        && r["outcome"] == "ok(after-approval)"));
    assert!(records.iter().any(|r| {
        r["tool"] == "clear_dtcs"
            && r["args"] == args
            && r["outcome"]
                .as_str()
                .is_some_and(|s| s.starts_with("error:"))
    }));
    assert!(
        records.iter().any(|r| r["tool"] == "read_freeze_frames"
            && r["args"] == args
            && r["outcome"] == "ok")
    );
}

#[test]
fn general_reset_requires_approval_even_unattended() {
    let s = connected();
    s.set_policy(Policy::Unattended);
    let args = target(&s);
    let mut reset = args.clone();
    reset["confirm"] = json!(true);
    let q = registry::call(&s, "clear_ecm_memory", &reset, "agent").unwrap();
    let codes =
        || registry::call(&s, "read_stored_dtcs", &args, "ui").unwrap()["stored_dtcs"].clone();
    assert_eq!(codes(), json!(["P0301", "P0171"]));
    let conf = s
        .take_confirmation(q["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    let out = registry::run_approved(&s, &conf.tool, &conf.args).unwrap();
    assert_eq!(out["learning_verified"], false);
    assert_eq!(out["source"], "mock");
    assert_eq!(codes(), json!([]));
}

#[test]
fn learned_reset_preserves_stored_records_and_is_confirmable() {
    let s = connected();
    let args = target(&s);
    let mut reset = args.clone();
    reset["confirm"] = json!(true);
    s.set_policy(Policy::ReadOnly);
    for (tool, a) in [
        ("read_stored_dtcs", &args),
        ("read_freeze_frames", &args),
        ("clear_dtcs", &reset),
        ("clear_adaptations", &reset),
    ] {
        assert!(
            registry::call(&s, tool, a, "agent")
                .unwrap_err()
                .contains("read-only")
        );
    }
    s.set_policy(Policy::Confirm);
    let q = registry::call(&s, "clear_adaptations", &reset, "agent").unwrap();
    let conf = s
        .take_confirmation(q["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    let out = registry::run_approved(&s, &conf.tool, &conf.args).unwrap();
    assert_eq!(out["before"]["fuel_trim_pct"], 6.25);
    assert!(out["before"]["knock_correction_deg"].as_f64().unwrap() < 0.0);
    assert_eq!(
        out["after"],
        json!({"fuel_trim_pct":0.0,"knock_correction_deg":0.0})
    );
    s.set_policy(Policy::Unattended);
    let out2 = registry::call(&s, "clear_adaptations", &reset, "agent").unwrap();
    assert_eq!(out2["before"], out["after"]);
    assert_eq!(
        registry::call(&s, "read_stored_dtcs", &args, "agent").unwrap()["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
    assert_eq!(
        registry::call(&s, "read_freeze_frames", &args, "agent").unwrap()["freeze_frames"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!s.worker.status.load().security_unlocked);
}

#[test]
fn confirmation_cannot_clear_a_replacement_link_with_the_same_ecu_id() {
    let s = connected();
    let old = s.worker.status.load().connection_epoch;
    let mut args = target(&s);
    args["confirm"] = json!(true);
    let q = registry::call(&s, "clear_dtcs", &args, "agent").unwrap();
    s.connect("mock").unwrap();
    wait_for(&s, |st| st.connected && st.connection_epoch != old);
    let conf = s
        .take_confirmation(q["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    assert!(
        registry::run_approved(&s, &conf.tool, &conf.args)
            .unwrap_err()
            .contains("target changed")
    );
    let mut wrong = target(&s);
    wrong["expected_ecu_id"] = json!("WRONG");
    assert!(
        registry::call(&s, "read_stored_dtcs", &wrong, "ui")
            .unwrap_err()
            .contains("target changed")
    );
    assert_eq!(
        registry::call(&s, "read_stored_dtcs", &target(&s), "ui").unwrap()["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
    let fresh = target(&s);
    s.disconnect().unwrap();
    wait_for(&s, |st| !st.connected);
    assert!(
        registry::call(&s, "read_freeze_frames", &fresh, "ui")
            .unwrap_err()
            .contains("connected ECU")
    );
}

struct UnverifiedPhy {
    inner: rt_comms::mockphy::MockCanPhy,
    writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl rt_comms::Phy for UnverifiedPhy {
    fn initialize(&mut self) -> rt_core::error::Result<()> {
        self.inner.initialize()
    }
    fn terminate(&mut self) {
        self.inner.terminate();
    }
    fn framing(&self) -> rt_comms::Framing {
        self.inner.framing()
    }
    fn read(&mut self, n: usize, timeout: u32) -> Vec<rt_comms::CanFrame> {
        self.inner.read(n, timeout)
    }
    fn write(&mut self, id: u32, payload: &[u8], timeout: u32) -> rt_core::error::Result<()> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write(id, payload, timeout)
    }
    fn clear_buffers(&mut self) {
        self.inner.clear_buffers();
    }
}

#[test]
fn unverified_backend_never_transmits_a_diagnostic_request() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let s = Session::start(30, None);
    let writes = Arc::new(AtomicUsize::new(0));
    s.command(rt_comms::worker::WorkerCommand::Connect {
        phy: Box::new(UnverifiedPhy {
            inner: rt_comms::mockphy::MockCanPhy::new(rt_comms::ecusim::EcuSim::new()),
            writes: writes.clone(),
        }),
        // Neither this label nor the normal mock ID grants capability.
        label: "mock".into(),
    });
    wait_for(&s, |st| st.connected);
    let n = writes.load(Ordering::Relaxed);
    assert!(n > 0, "verify spy saw normal bring-up");
    let args = target(&s);
    let mut confirmed = args.clone();
    confirmed["confirm"] = json!(true);
    assert_eq!(
        registry::call(&s, "worker_status", &json!({}), "agent").unwrap()["stored_diagnostics"],
        "unsupported"
    );
    for (tool, a) in [
        ("read_stored_dtcs", &args),
        ("read_freeze_frames", &args),
        ("clear_dtcs", &confirmed),
        ("clear_adaptations", &confirmed),
    ] {
        assert!(
            registry::call(&s, tool, a, "ui")
                .unwrap_err()
                .contains("unsupported")
        );
    }
    assert_eq!(writes.load(Ordering::Relaxed), n);
}

#[test]
fn expired_worker_mutation_does_not_clear_mock_state() {
    let s = connected();
    let st = s.worker.status.load_full();
    let (reply, rx) = std::sync::mpsc::channel();
    s.command(rt_comms::worker::WorkerCommand::StoredDiagnostic {
        operation: rt_comms::diagnostics::Operation::ClearDtcs,
        expected_ecu_id: st.ecu_id.clone(),
        connection_epoch: st.connection_epoch,
        confirmed: true,
        deadline: Instant::now(),
        reply,
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("expired")
    );
    assert_eq!(
        registry::call(&s, "read_stored_dtcs", &target(&s), "ui").unwrap()["stored_dtcs"],
        json!(["P0301", "P0171"])
    );
}

#[test]
fn clearing_a_stored_code_does_not_clear_its_active_polling_bit() {
    let s = Session::start(30, None);
    let mut ecu = rt_comms::ecusim::EcuSim::new();
    ecu.set_dtc(0x54, 0, true); // builtin P0171, also present in the stored fixture
    s.command(rt_comms::worker::WorkerCommand::Connect {
        phy: Box::new(rt_comms::mockphy::MockCanPhy::new(ecu)),
        label: "mock".into(),
    });
    s.command(rt_comms::worker::WorkerCommand::Start);
    wait_for(&s, |st| st.connected && st.total_samples > 1);
    let active = || registry::call(&s, "list_dtcs", &json!({}), "agent").unwrap();
    assert_eq!(active(), json!(["P0171"]));
    let mut args = target(&s);
    args["confirm"] = json!(true);
    registry::call(&s, "clear_dtcs", &args, "ui").unwrap();
    let old = s.worker.status.load().total_samples;
    wait_for(&s, |st| st.total_samples > old + 1);
    assert_eq!(active(), json!(["P0171"]));
}

#[test]
fn active_capture_is_a_vehicle_report_even_when_no_codes_are_set() {
    let s = connected();
    s.set_policy(Policy::Unattended);
    let root = std::env::temp_dir().join(format!("dtc-capture-{}", std::process::id()));
    let store = rt_core::tunestore::Store::open(&root).unwrap();
    *s.store_root.lock().unwrap() = root.clone();
    let mut car = store.create_vehicle("Subaru", "Test", "2005").unwrap();
    car.ecu_id = s.worker.status.load().ecu_id.clone();
    store.update_vehicle(car.clone()).unwrap();
    // Until the operator opens a saved vehicle, an agent cannot file a scan.
    let mut args = target(&s);
    args["vehicle_id"] = json!(car.id);
    assert!(
        registry::call(&s, "capture_active_dtcs", &args, "agent")
            .unwrap_err()
            .contains("open a saved vehicle")
    );
    // Set the same saved-vehicle selection as the app.
    s.set_dtc_vehicle(Some(&car.id));
    let history = || registry::call(&s, "get_dtc_history", &json!({}), "agent").unwrap();
    let initial = history();
    assert_eq!(initial["reports"], json!([]));
    args["vehicle_epoch"] = initial["vehicle_epoch"].clone();
    args["mileage_mi"] = json!(123456);
    let saved = registry::call(&s, "capture_active_dtcs", &args, "agent").unwrap();
    assert_eq!(saved["codes"], json!([]));
    assert_eq!(saved["stored"]["codes"], json!(["P0301", "P0171"]));
    assert_eq!(saved["stored"]["frames"][0]["code"], "P0301");
    assert_eq!(saved["descriptions"]["P0171"], "System Too Lean (Bank 1)");
    assert_eq!(saved["mileage_mi"], 123456);
    assert_eq!(saved["source"], "mock");
    assert!(saved["captured_at"].as_i64().unwrap() > 0);
    assert_eq!(s.worker.status.load().total_samples, 0);
    s.disconnect().unwrap();
    wait_for(&s, |st| !st.connected);
    assert_eq!(history()["reports"], json!([saved]));
    let _ = std::fs::remove_dir_all(root);
}

struct ScanSpy {
    ecu: rt_comms::ecusim::EcuSim,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    truncate_tail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reply: Option<rt_comms::CanFrame>,
}

impl rt_comms::Phy for ScanSpy {
    fn initialize(&mut self) -> rt_core::error::Result<()> {
        Ok(())
    }
    fn terminate(&mut self) {}
    fn framing(&self) -> rt_comms::Framing {
        rt_comms::Framing::Reassembled
    }
    fn read(&mut self, _: usize, _: u32) -> Vec<rt_comms::CanFrame> {
        self.reply.take().into_iter().collect()
    }
    fn clear_buffers(&mut self) {
        self.reply = None;
    }
    fn write(&mut self, id: u32, request: &[u8], _: u32) -> rt_core::error::Result<()> {
        assert_eq!(id, rt_core::ssm::CAN_REQ_PHYSICAL_ECU);
        self.requests.lock().unwrap().push(request.to_vec());
        self.reply = self.ecu.handle(request).map(|mut data| {
            if request == [0xa8, 0, 0, 0, 0x9d]
                && self
                    .truncate_tail
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                data.truncate(1);
            }
            rt_comms::CanFrame {
                id: self.ecu.resp_id,
                data,
            }
        });
        Ok(())
    }
}

#[test]
fn active_scan_uses_only_ssm_temp_bits_and_never_files_an_incomplete_reply() {
    use rt_core::{loggerdef::LoggerDef, tunestore::Store};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let active_defs = (0x8e..=0x9d)
        .map(|addr| {
            format!(r#"<dtcode name="P0335 Test" tmpaddr="0x{addr:02X}" memaddr="0xAE" bit="1"/>"#)
        })
        .collect::<String>();
    let xml = format!(
        r#"
        <logger_definitions><protocol id="SSM"><ecuparams>
          <ecuparam id="E31" name="Test"><ecu id="52125A5007"><address>0xDC</address></ecu></ecuparam>
        </ecuparams><dtcodes>{active_defs}</dtcodes></protocol>
        <protocol id="OBD"><dtcodes>
          <dtcode name="P1234 Not SSM" tmpaddr="0xAB" memaddr="0xBC" bit="7"/>
        </dtcodes></protocol></logger_definitions>"#
    );
    let defs = LoggerDef::load_from_bytes("fixture.xml", xml.as_bytes()).unwrap();
    let s = Session::start(30, Some(defs));
    let mut ecu = rt_comms::ecusim::EcuSim::new();
    ecu.set_dtc(0x8e, 1, true);
    ecu.set_dtc(0x9d, 1, true);
    ecu.set_dtc(0xaa, 1, true);
    ecu.set_dtc(0xab, 7, true);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let truncate_tail = Arc::new(AtomicBool::new(false));
    s.command(rt_comms::worker::WorkerCommand::Connect {
        phy: Box::new(ScanSpy {
            ecu,
            requests: requests.clone(),
            truncate_tail: truncate_tail.clone(),
            reply: None,
        }),
        label: "offline-ssm-spy".into(),
    });
    wait_for(&s, |st| st.connected);
    requests.lock().unwrap().clear();

    let root = std::env::temp_dir().join(format!("dtc-spy-{}", std::process::id()));
    let store = Store::open(&root).unwrap();
    *s.store_root.lock().unwrap() = root.clone();
    let mut car = store.create_vehicle("Subaru", "Test", "2005").unwrap();
    let mut other = store.create_vehicle("Subaru", "Other", "2007").unwrap();
    car.ecu_id = "52125A5007".into();
    other.ecu_id = car.ecu_id.clone();
    store.update_vehicle(car.clone()).unwrap();
    store.update_vehicle(other.clone()).unwrap();
    s.set_dtc_vehicle(Some(&car.id));
    let mcp = |method, params| {
        rt_agent::mcp::dispatch(&json!({"id": 1,"method":method,"params":params}), &s).unwrap()["result"].clone()
    };
    let invoke = |name, arguments| mcp("tools/call", json!({"name":name,"arguments":arguments}));
    let body = |v: &Value| {
        serde_json::from_str::<Value>(v["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let list = mcp("tools/list", json!({}));
    for name in ["capture_active_dtcs", "get_dtc_history"] {
        assert!(
            list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    let history = || body(&invoke("get_dtc_history", json!({})));
    let args = history()["capture_target"].clone();
    s.set_policy(Policy::ReadOnly);
    let denied = invoke("capture_active_dtcs", args.clone());
    assert_eq!(denied["isError"], true);
    assert!(
        denied["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );
    let mut mismatch = car.clone();
    mismatch.ecu_id = "0000000001".into();
    store.update_vehicle(mismatch).unwrap();
    s.set_policy(Policy::Unattended);
    let denied = invoke("capture_active_dtcs", args.clone());
    assert_eq!(denied["isError"], true);
    assert!(
        denied["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("does not match")
    );
    store.update_vehicle(car.clone()).unwrap();
    s.set_policy(Policy::Confirm);
    let queued = body(&invoke("capture_active_dtcs", args.clone()));
    let conf = s
        .take_confirmation(queued["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    s.set_dtc_vehicle(Some(&other.id));
    assert!(
        registry::run_approved(&s, &conf.tool, &conf.args)
            .unwrap_err()
            .contains("selected vehicle changed")
    );
    assert_eq!(history()["reports"], json!([]));
    assert!(requests.lock().unwrap().is_empty());
    s.set_dtc_vehicle(Some(&car.id));
    let args = history()["capture_target"].clone();
    s.set_policy(Policy::Unattended);
    let outcome = invoke("capture_active_dtcs", args.clone());
    assert_eq!(outcome["isError"], false, "{outcome}");
    let report = body(&outcome);
    assert_eq!(report["source"], "ssm_active");
    assert_eq!(report["stored"]["status"], "unavailable");
    assert_eq!(report["codes"], json!(["P0335"]));
    assert_eq!(report["descriptions"]["P0335"], "Test");
    assert_eq!(store.dtc_reports(&car.id).unwrap().len(), 1);
    let offline = Session::start(30, None);
    *offline.store_root.lock().unwrap() = root.clone();
    offline.set_dtc_vehicle(Some(&car.id));
    let saved = registry::call(&offline, "get_dtc_history", &json!({}), "ui").unwrap();
    assert_eq!(saved["reports"][0], report);
    let mut first = vec![0xa8, 0];
    for addr in 0x8e..0x9d {
        first.extend([0, 0, addr]);
    }
    let expected = vec![first, vec![0xa8, 0, 0, 0, 0x9d]];
    assert_eq!(std::mem::take(&mut *requests.lock().unwrap()), expected);
    assert_eq!(
        registry::call(&s, "list_dtcs", &json!({}), "ui").unwrap(),
        json!([])
    );
    truncate_tail.store(true, Ordering::Relaxed);
    let failed = invoke("capture_active_dtcs", args);
    assert_eq!(failed["isError"], true);
    assert!(
        failed["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("incomplete active DTC read")
    );
    assert_eq!(*requests.lock().unwrap(), expected);
    assert_eq!(history()["reports"], json!([report]));
    assert_eq!(store.dtc_reports(&car.id).unwrap().len(), 1);
    assert!(!s.worker.status.load().security_unlocked);
    std::fs::remove_dir_all(root).unwrap();
}
