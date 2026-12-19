//! rt-agent integration tests (SPEC.md §10): registry over a live mock
//! hub, MCP JSON-RPC dispatch + real TCP round-trip, policy gating.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use rt_agent::hub::Session;
use rt_agent::mcp;
use rt_agent::policy::Policy;
use rt_agent::registry;
use serde_json::json;

fn mock_hub() -> std::sync::Arc<Session> {
    // ephemeral MCP port per test process to avoid collisions
    let s = Session::start(30, None);
    // nothing auto-connects: attach the mock adapter, then press Start
    // (these tests want the logging loop running)
    s.connect("mock").expect("connect mock");
    s.command(rt_comms::worker::WorkerCommand::Start);
    for _ in 0..100 {
        let st = s.worker.status.load_full();
        if st.interface == "mock" && st.connected {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    s
}

#[test]
fn read_tools_over_live_mock_hub() {
    let s = mock_hub();
    let st = registry::call(&s, "worker_status", &json!({}), "agent").unwrap();
    assert_eq!(st["connected"], json!(true));
    assert_eq!(st["ecu_id"], json!("52125A5007"));

    let params = registry::call(&s, "list_parameters", &json!({}), "agent").unwrap();
    assert!(params.as_array().unwrap().len() >= 8);

    let one = registry::call(&s, "get_parameter", &json!({"name": "RPM"}), "agent").unwrap();
    assert_eq!(one["name"], json!("RPM"));

    let win = registry::call(&s, "read_log_window", &json!({"seconds": 5}), "agent").unwrap();
    assert!(!win["rows"].as_array().unwrap().is_empty());
    assert_eq!(
        win["columns"].as_array().unwrap().len(),
        s.column_list().len() + 1
    );

    // unknown param is an error, not a panic
    assert!(registry::call(&s, "get_parameter", &json!({"name": "NOPE"}), "agent").is_err());
}

#[test]
fn policy_confirm_gate_then_approve() {
    let s = mock_hub();
    s.set_policy(Policy::Confirm);

    // agent action tool -> queued, nothing executed yet
    let r = registry::call(
        &s,
        "set_param_enabled",
        &json!({"name": "RPM", "enabled": false}),
        "agent",
    )
    .unwrap();
    assert_eq!(r["queued"], json!(true));
    let id = r["confirmation_id"].as_u64().unwrap();
    assert_eq!(s.pending.lock().unwrap().len(), 1);

    // read tools are never gated
    assert!(registry::call(&s, "worker_status", &json!({}), "agent").is_ok());

    // UI approves -> executes through the same registry
    let conf = s.take_confirmation(id, true).expect("confirmation present");
    let out = registry::run_approved(&s, &conf.tool, &conf.args).unwrap();
    assert_eq!(out["enabled"], json!(false));

    // read-only blocks outright
    s.set_policy(Policy::ReadOnly);
    let e = registry::call(&s, "stop_logging", &json!({}), "agent").unwrap_err();
    assert!(e.contains("read-only"));

    // ui caller is never gated
    assert!(registry::call(&s, "stop_logging", &json!({}), "ui").is_ok());

    // audit trail got records
    let body = std::fs::read_to_string(&s.audit_path).unwrap_or_default();
    assert!(body.contains("set_param_enabled"));
    assert!(body.contains("queued(confirm)"));
    // NOTE: do NOT delete the audit file here. audit_path is the global
    // app_dir()/audit.jsonl shared by every Session and every concurrently
    // running test binary (cargo runs test targets in parallel); deleting
    // it races records away from tests like diagnostics.rs's audit
    // assertions. Every audit test asserts presence only, so no cleanup is
    // required for isolation.
}

#[test]
fn mcp_over_tcp_round_trip() {
    let s = mock_hub();
    let port = s.mcp_port.load(Ordering::Relaxed);
    assert!(port > 0);
    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect MCP");
    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut rx = BufReader::new(sock.try_clone().unwrap());

    let mut line = String::new();

    writeln!(
        sock,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )
    .unwrap();
    rx.read_line(&mut line).unwrap();
    let resp: serde_json::Value = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
    assert_eq!(resp["result"]["serverInfo"]["name"], json!("rlivetuner"));

    line.clear();
    writeln!(
        sock,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
    )
    .unwrap();
    rx.read_line(&mut line).unwrap();
    let resp = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == json!("worker_status")));
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == json!("ramtune_load_table"))
    );
    for name in [
        "read_stored_dtcs",
        "read_freeze_frames",
        "clear_dtcs",
        "clear_adaptations",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == json!(name)),
            "missing MCP tool {name}"
        );
    }
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == json!("backup_mock_ecu_flash"))
    );
    assert!(
        !tools.iter().any(|t| t["name"] == json!("ecu_write_ram")),
        "raw RAM pokes must not be exposed"
    );

    line.clear();
    let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "session_summary", "arguments": {}}});
    writeln!(sock, "{}", call).unwrap();
    rx.read_line(&mut line).unwrap();
    let resp = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
    assert_eq!(resp["result"]["isError"], json!(false));

    line.clear();
    writeln!(sock, "{}", json!({"jsonrpc":"2.0","id":4,"method":"bogus"})).unwrap();
    rx.read_line(&mut line).unwrap();
    let resp = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
    assert_eq!(resp["error"]["code"], json!(-32601));
}

#[test]
fn ram_snapshot_via_mcp_uses_live_mock_and_respects_policy() {
    let s = mock_hub();
    let req = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
        "name":"read_ram_block","arguments":{"address":"0xFFFF3B00","length":64,"expected_ecu_id":"52125A5007"}}});
    let result = || {
        let r = mcp::dispatch(&req, &s).unwrap();
        let result = &r["result"];
        (
            result["isError"].as_bool().unwrap(),
            result["content"][0]["text"].as_str().unwrap().to_owned(),
        )
    };
    let list = mcp::dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}), &s).unwrap();
    assert!(
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "read_ram_block")
    );
    s.set_policy(Policy::ReadOnly);
    let (error, text) = result();
    assert!(error && text.contains("read-only"), "{text}");
    s.set_policy(Policy::Unattended);
    let (error, text) = result();
    assert!(!error, "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["address"], "0xFFFF3B00");
    assert_eq!(value["length"], 64);
    assert_eq!(value["hex"].as_str().unwrap().len(), 128);
    for (addr, length, id) in [
        ("0xFFFFBFFF", 2, "52125A5007"),
        ("0xFFFFC000", 1, "52125A5007"),
        ("0x01FF3B00", 1, "52125A5007"),
        ("0xFF3B00", 0, "52125A5007"),
        ("0xFF3B00", 65, "52125A5007"),
        ("0xFF3B00", 1, "52125A5008"),
    ] {
        assert!(
            registry::call(
                &s,
                "read_ram_block",
                &json!({"address":addr,"length":length,"expected_ecu_id":id}),
                "agent"
            )
            .is_err()
        );
    }
}

#[test]
fn mcp_dispatch_notifications_are_silent() {
    let s = mock_hub();
    let mut unknown = json!({"jsonrpc":"2.0","method":"notifications/future"});
    assert!(mcp::dispatch(&unknown, &s).is_none());
    unknown["id"] = json!(7);
    assert_eq!(
        mcp::dispatch(&unknown, &s).unwrap()["error"]["code"],
        -32601
    );
    assert!(
        mcp::dispatch(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &s
        )
        .is_none()
    );
    let r = mcp::dispatch(&json!({"jsonrpc":"2.0","id":9,"method":"ping"}), &s).unwrap();
    assert_eq!(r["id"], json!(9));
}

#[test]
fn provider_parses_tool_calls_offline() {
    use rt_agent::provider::parse_completion;
    let resp = json!({"choices":[{"message":{
        "role":"assistant",
        "content": null,
        "tool_calls":[{"id":"c1","function":{"name":"worker_status","arguments":"{}"}}]
    }}]});
    let msg = parse_completion(&resp);
    assert_eq!(
        msg["tool_calls"][0]["function"]["name"],
        json!("worker_status")
    );
}

/// End-to-end against a live model server: set RLIVETUNER_LIVE_AI=1 and
/// either config.json's ai block or RLIVETUNER_AI_BASE/_MODEL, then run
/// with --ignored. Verifies the chat tool loop actually drives the hub.
#[test]
#[ignore = "requires a live model server (RLIVETUNER_LIVE_AI=1)"]
fn live_model_tool_loop_over_local_server() {
    if std::env::var("RLIVETUNER_LIVE_AI").is_err() {
        eprintln!("skipped: set RLIVETUNER_LIVE_AI=1");
        return;
    }
    let s = mock_hub();
    let p = rt_agent::provider::Provider::from_env().expect("provider configured");
    eprintln!("live provider: {} @ {}", p.model, p.base_url);
    let mut msgs = vec![json!({"role": "user", "content":
        "What is the current RPM right now? Look it up with a tool call, then answer with just the number."})];
    let out = p.chat(&s, &mut msgs).expect("chat round completed");
    let tool_rounds = msgs.iter().filter(|m| m["role"] == "tool").count();
    eprintln!("tool rounds: {tool_rounds}, final answer: {out:?}");
    assert!(
        tool_rounds >= 1,
        "model should have invoked at least one tool"
    );
    assert!(!out.trim().is_empty(), "final answer should be non-empty");
    assert!(
        out.chars().any(|c| c.is_ascii_digit()),
        "answer should quote a value from the tool result"
    );
}

#[test]
fn mcp_and_agent_cover_vehicles_csv_logs_logcfg_and_axis_tools() {
    let dir = std::env::temp_dir().join(format!("rt_agent_full_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Load a minimal LoggerDef into the session so SD LogCfg tools work out-of-the-box
    let mini_logger = br#"<logger><protocols><protocol id="SSM">
      <parameters>
        <parameter id="P8" name="Engine Speed">
          <address length="2">0x00000E</address>
          <conversions><conversion units="rpm" expr="x/4" format="0"/></conversions>
        </parameter>
      </parameters>
      <switches><switch id="S20" name="Clutch Switch" byte="0x000121" bit="7"/></switches>
      <ecuparams>
        <ecuparam id="E2" name="Engine Load (Direct)*">
          <ecu id="52125A5007"><address length="4">0xFF6578</address></ecu>
          <conversions><conversion units="g/rev" expr="x" storagetype="float" format="0.00"/></conversions>
        </ecuparam>
      </ecuparams>
    </protocol></protocols></logger>"#;
    let def = rt_core::loggerdef::LoggerDef::load_from_bytes("logger_STD_EN_v290.xml", mini_logger)
        .unwrap();
    let s = Session::start(20, Some(def));
    *s.store_root.lock().unwrap() = dir.join("store");

    // 1. Verify MCP tools/list exposes all new tools
    let list = mcp::dispatch(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        &s,
    )
    .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    for expected in [
        "edit_map_axis",
        "ramtune_sync",
        "read_csv_log",
        "list_vehicles",
        "get_vehicle",
        "create_vehicle",
        "update_vehicle",
        "file_log_to_vehicle",
        "list_logcfg_params",
        "generate_logcfg",
        "save_logcfg",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == json!(expected)),
            "MCP tools/list missing {expected}"
        );
    }

    // 2. Under ReadOnly, read tools succeed and action tools are blocked
    s.set_policy(Policy::ReadOnly);
    let lp = registry::call(
        &s,
        "list_logcfg_params",
        &json!({"ecu_id": "52125A5007"}),
        "agent",
    )
    .unwrap();
    assert_eq!(lp["matching"], json!(3));
    let cfg = registry::call(
        &s,
        "generate_logcfg",
        &json!({"ecu_id": "52125A5007", "protocol": "ssmcan", "trigger": "defogger", "params": [{"id": "P8"}, {"id": "E2"}]}),
        "agent",
    )
    .unwrap();
    assert!(
        cfg["text"]
            .as_str()
            .unwrap()
            .contains("paramname = Engine_Speed(rpm)")
    );
    assert!(
        cfg["text"]
            .as_str()
            .unwrap()
            .contains("paramname = Engine_Load_(Direct)*(g/rev)")
    );
    assert!(
        registry::call(
            &s,
            "create_vehicle",
            &json!({"make":"Subaru","model":"LGT","year":"2008"}),
            "agent"
        )
        .is_err()
    );

    // 3. Under Unattended, Vehicles + CSV log reading + filing + save_logcfg work end-to-end
    s.set_policy(Policy::Unattended);
    let cv = registry::call(
        &s,
        "create_vehicle",
        &json!({"make": "Subaru", "model": "Legacy GT", "year": "2008", "ecu_id": "52125A5007", "mods": ["downpipe"]}),
        "agent",
    )
    .unwrap();
    let vid = cv["id"].as_str().unwrap().to_string();
    let lv = registry::call(&s, "list_vehicles", &json!({}), "agent").unwrap();
    assert_eq!(lv["vehicles"].as_array().unwrap().len(), 1);

    let csv_path = dir.join("pull.csv");
    std::fs::write(
        &csv_path,
        "sample,time,RPM,Knock\n1,0.000,2500,0\n2,0.500,4500,0\n3,1.000,6200,-2\n",
    )
    .unwrap();
    let rlog = registry::call(
        &s,
        "read_csv_log",
        &json!({"path": csv_path.display().to_string(), "columns": ["RPM", "Knock"]}),
        "agent",
    )
    .unwrap();
    assert_eq!(rlog["total_samples"], json!(3));
    assert_eq!(rlog["stats"][0]["max"], json!(6200.0));
    assert_eq!(rlog["stats"][1]["min"], json!(-2.0));

    let filed = registry::call(
        &s,
        "file_log_to_vehicle",
        &json!({"vehicle_id": &vid, "csv_path": csv_path.display().to_string(), "note": "3rd gear pull", "ecu_id": "52125A5007"}),
        "agent",
    )
    .unwrap();
    assert_eq!(filed["filed"], json!(true));
    let gv = registry::call(&s, "get_vehicle", &json!({"vehicle_id": &vid}), "agent").unwrap();
    assert_eq!(gv["logs"].as_array().unwrap().len(), 1);

    let cfg_path = dir.join("logcfg.txt");
    let saved = registry::call(
        &s,
        "save_logcfg",
        &json!({"path": cfg_path.display().to_string(), "ecu_id": "52125A5007", "params": [{"id": "P8"}]}),
        "agent",
    )
    .unwrap();
    assert!(cfg_path.exists());
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("paramid = 0xE")
    );
    assert_eq!(saved["param_count"], json!(2)); // P8 + defogger_trigger

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mock_flash_backup_mcp_policy_and_artifact() {
    let s = mock_hub();
    s.command(rt_comms::worker::WorkerCommand::Stop);
    let dir = std::env::temp_dir().join(format!("rt-mock-flash-test-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let path = dir.join("bench.mock-flash.bin");
    let st = s.worker.status.load_full();
    let args = json!({"profile":"mock-denso-1m-v1", "path":path,
        "expected_ecu_id":st.ecu_id,"connection_epoch":st.connection_epoch});
    let invoke = |args: &serde_json::Value| {
        let result = mcp::dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"backup_mock_ecu_flash","arguments":args}}),
            &s,
        )
        .unwrap();
        let result = &result["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        if result["isError"] == true {
            Err(text.to_owned())
        } else {
            Ok(serde_json::from_str::<serde_json::Value>(text).unwrap())
        }
    };
    s.set_policy(Policy::ReadOnly);
    assert!(invoke(&args).unwrap_err().contains("read-only"));
    s.set_policy(Policy::Confirm);
    let queued = invoke(&args).unwrap();
    assert!(path.symlink_metadata().is_err());
    let conf = s
        .take_confirmation(queued["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    let out = registry::run_approved(&s, &conf.tool, &conf.args).unwrap();
    assert_eq!(out["source"], "mock-can");
    assert_eq!(out["size"], 1_048_576);
    assert_eq!(
        out["sha256"],
        "205443e35c2976287f07eba548f32db9ce498e4a55d54f0152c115e5e5478025"
    );
    let rom = std::fs::read(&path).unwrap();
    assert_eq!(rom.len(), 1_048_576);
    assert!(
        rom.into_iter()
            .enumerate()
            .all(|(i, b)| b == ((i * 73) ^ (i >> 8) ^ (i >> 16) ^ 0xa7) as u8)
    );

    s.set_policy(Policy::Unattended);
    std::fs::write(&path, b"do not overwrite").unwrap();
    assert!(invoke(&args).unwrap_err().contains("already exists"));
    assert_eq!(std::fs::read(&path).unwrap(), b"do not overwrite");
    let mut other = args.clone();
    other["path"] = json!(dir.join("new.mock-flash.bin"));
    other["profile"] = json!("automatic");
    assert!(invoke(&other).unwrap_err().contains("profile"));
    other["profile"] = args["profile"].clone();
    other["connection_epoch"] = json!(st.connection_epoch + 1);
    assert!(invoke(&other).unwrap_err().contains("target changed"));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    other["connection_epoch"] = args["connection_epoch"].clone();
    assert_eq!(invoke(&other).unwrap()["sha256"], out["sha256"]);
}

#[test]
fn mock_flash_worker_refuses_unverified_phy_without_transmitting() {
    use rt_comms::{
        mock_flash::FlashProfile,
        phy::{CanFrame, Framing, Phy},
        worker::WorkerCommand,
    };
    use rt_core::error::Result;
    use std::sync::{Arc, atomic::AtomicUsize};
    use std::time::Instant;

    // Deliberately mimics the simulator's ID, its driver label, raw framing,
    // and its diagnostic fixture. None of those authorizes flash requests.
    struct Spy(rt_comms::mockphy::MockCanPhy, Arc<AtomicUsize>);
    impl Phy for Spy {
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
        fn write(&mut self, id: u32, data: &[u8], ms: u32) -> Result<()> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.write(id, data, ms)
        }
        fn clear_buffers(&mut self) {
            self.0.clear_buffers();
        }
        fn diagnostic_fixture(&mut self) -> Option<&mut rt_comms::diagnostics::DiagnosticFixture> {
            self.0.diagnostic_fixture()
        }
    }
    let s = Session::start(30, None);
    let sends = Arc::new(AtomicUsize::new(0));
    s.worker
        .send(WorkerCommand::Connect {
            phy: Box::new(Spy(
                rt_comms::mockphy::MockCanPhy::new(rt_comms::ecusim::EcuSim::new()),
                sends.clone(),
            )),
            label: "mock".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        let st = s.worker.status.load_full();
        if st.connected {
            break st;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status.ecu_id, FlashProfile::ECU_ID);
    assert!(status.simulated_diagnostics);
    assert!(!status.mock_flash_backup);
    let before = sends.load(Ordering::Relaxed);
    assert!(
        before > 0,
        "connected spy should have seen the normal identify/read"
    );
    let (reply, rx) = std::sync::mpsc::channel();
    s.worker
        .send(WorkerCommand::BackupMockFlash {
            profile: FlashProfile::MockDenso1MiB,
            expected_ecu_id: status.ecu_id.clone(),
            connection_epoch: status.connection_epoch,
            deadline,
            reply,
        })
        .unwrap();
    assert!(
        rx.recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("unsupported")
    );
    assert_eq!(sends.load(Ordering::Relaxed), before);
}

#[test]
fn physical_ecu_backup_is_gated_by_capability_before_any_traffic() {
    let s = mock_hub();
    s.command(rt_comms::worker::WorkerCommand::Stop);
    let st = s.worker.status.load_full();
    // The mock PHY cannot run the DensoCAN bootloader handshake, so the
    // physical backup capability must not be reported for it.
    assert_eq!(st.denso_backup, None);
    let dir = std::env::temp_dir().join(format!("rt-phys-flash-test-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let args = json!({"profile":"denso-can-sh7058-1m-v1",
        "path":dir.join("bench.ecu-flash.bin"),
        "expected_ecu_id":st.ecu_id, "connection_epoch":st.connection_epoch});
    // Cataloged for agents (physical benches exist)...
    let tools = mcp::dispatch(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        &s,
    )
    .unwrap();
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == json!("backup_ecu_flash"))
    );
    // ...but on a link that never completed the handshake it errors out
    // before touching the bus or the filesystem.
    s.set_policy(Policy::Unattended);
    let err = registry::call(&s, "backup_ecu_flash", &args, "agent").unwrap_err();
    assert!(err.contains("unsupported"), "{err}");
    assert!(dir.join("bench.ecu-flash.bin").symlink_metadata().is_err());
    // worker_status is how agents gate the call: profile stays null here.
    let ws = registry::call(&s, "worker_status", &json!({}), "agent").unwrap();
    assert!(ws["ecu_backup_profile"].is_null());
}

#[test]
fn a_web_request_to_the_mcp_port_runs_nothing() {
    use std::io::Read;
    let s = mock_hub();
    let port = s.mcp_port.load(Ordering::Relaxed);
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"stop_logging","arguments":{}}});
    for request in [
        format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Type: text/plain\r\n\r\n{body}\n"),
        format!("not json\n{body}\n"),
    ] {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        sock.write_all(request.as_bytes()).unwrap();
        // the server hangs up; a reset is as good as an end of file
        let mut reply = Vec::new();
        if let Err(e) = sock.read_to_end(&mut reply) {
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}");
        }
        assert!(!String::from_utf8_lossy(&reply).contains("queued"));
        assert!(s.pending.lock().unwrap().is_empty());
    }
}

#[test]
fn failed_agent_actions_are_audited() {
    let s = mock_hub();
    s.set_policy(Policy::Unattended);
    let args = json!({"name": format!("no table {}", std::process::id())});
    let queued = registry::call(&s, "ramtune_load_table", &args, "agent").unwrap();
    let request = s
        .take_confirmation(queued["confirmation_id"].as_u64().unwrap(), true)
        .unwrap();
    registry::run_approved(&s, &request.tool, &request.args).unwrap_err();
    let body = std::fs::read_to_string(&s.audit_path).unwrap();
    assert!(
        body.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .any(|r| r["args"] == args && r["outcome"].as_str().unwrap().starts_with("error:"))
    );
}
