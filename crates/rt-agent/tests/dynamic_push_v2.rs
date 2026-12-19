use rt_agent::{hub::Session, mcp, policy::Policy, registry};
use rt_comms::worker::WorkerCommand;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn until(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < deadline, "condition did not become true");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn mcp_only_advertises_and_accepts_v2_push() {
    let session = Session::start(30, None);
    let dispatch = |method, params| {
        mcp::dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
            &session,
        )
        .unwrap()["result"]
            .clone()
    };
    let listed = dispatch("tools/list", json!({}));
    let tools = listed["tools"].as_array().unwrap();
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    assert!(
        tools
            .iter()
            .all(|t| t["name"] != "get_dynamic_push" && t["name"] != "set_dynamic_push")
    );
    tool("get_dynamic_push_v2");
    assert_eq!(
        tool("set_dynamic_push_v2")["inputSchema"]["properties"]["channels"]["maxItems"],
        60
    );
    let call = |name, arguments| dispatch("tools/call", json!({"name":name,"arguments":arguments}));
    let legacy = json!({"signal_ids":[1]});
    let push = json!({"channels":[{"name":"RPM","hz":100}]});
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    session.set_policy(Policy::ReadOnly);
    assert_eq!(call("set_dynamic_push_v2", push.clone())["isError"], true);
    session.set_policy(Policy::Unattended);
    assert_eq!(call("get_dynamic_push", json!({}))["isError"], true);
    assert_ne!(call("set_dynamic_push_v2", push)["isError"], true);
    assert_eq!(call("set_dynamic_push", legacy)["isError"], true);
}

#[test]
fn poll_none_does_not_disable_an_applied_push_channel_or_its_fallback() {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    session
        .configure_dynamic_push_v2(vec![("RPM".into(), 100)])
        .unwrap();
    session.command(WorkerCommand::ApplyParamSelection { names: vec![] });
    session.command(WorkerCommand::SetParamEnabled {
        name: "RPM".into(),
        enabled: false,
    });
    session.command(WorkerCommand::Start);
    until(|| session.worker.status.load().dynamic_push_v2.frames > 3);
    let rpm = session
        .column_list()
        .iter()
        .position(|(name, _)| name == "RPM")
        .unwrap();
    assert!(session.worker.latest.load().enabled[rpm]);
    assert!(
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .fresh
            .contains(&"RPM".into())
    );
    session.configure_dynamic_push_v2(vec![]).unwrap();
    let cleared_at = session.worker.markers.now_micros();
    until(|| {
        let snap = session.worker.latest.load();
        snap.t_micros > cleared_at && snap.values[rpm].is_finite()
    });
    assert!(session.worker.latest.load().enabled[rpm]);
}

#[test]
fn ordinary_columns_record_sparse_push_and_poll_across_reselection() {
    let session = Session::start(30, None);
    let call = |name, args: Value| registry::call(&session, name, &args, "agent");
    let mixed = json!({"channels":[{"name":"RPM","hz":100},{"name":"CLT","hz":20}]});
    let status = || call("get_dynamic_push_v2", json!({})).unwrap();
    session.set_policy(Policy::ReadOnly);
    assert_eq!(status()["diagnostics"]["raw_643"], 0);
    assert!(
        call("set_dynamic_push_v2", mixed.clone())
            .unwrap_err()
            .contains("read-only")
    );
    session.set_policy(Policy::Unattended);
    assert!(
        call("set_dynamic_push_v2", mixed.clone())
            .unwrap_err()
            .contains("catalog")
    );
    session.connect("mock").unwrap();
    until(|| status()["capable"] == true);
    assert!(
        status()["diagnostics"]["matching_capabilities"]
            .as_u64()
            .unwrap()
            > 0
    );
    let channels = |n, hz| {
        (0..n)
            .map(|i| json!({"name":format!("synthetic-{i}"),"hz":hz}))
            .collect::<Vec<_>>()
    };
    assert!(
        call("set_dynamic_push_v2", json!({"channels":channels(61, 20)}))
            .unwrap_err()
            .contains("60 channels")
    );
    assert!(
        call("set_dynamic_push_v2", json!({"channels":channels(13, 100)}))
            .unwrap_err()
            .contains("12 at 100 Hz")
    );
    assert!(
        call("set_dynamic_push_v2", json!({"channels":channels(49, 20)}))
            .unwrap_err()
            .contains("48 at 20 Hz")
    );
    assert!(
        call(
            "set_dynamic_push_v2",
            json!({"channels":[{"name":"IAT","hz":100}]})
        )
        .is_err()
    );
    assert!(
        call(
            "set_dynamic_push_v2",
            json!({"channels":[{"name":"RPM","hz":100,"address":14}]})
        )
        .is_err()
    );
    call("set_param_enabled", json!({"name":"IAT","enabled":true})).unwrap();
    let names = session.column_list();
    session.set_recording(true).unwrap();
    let path = session.csv_path();
    call("set_dynamic_push_v2", mixed).unwrap();
    session.command(WorkerCommand::Start);
    until(|| status()["frames"].as_u64().unwrap() >= 35);
    let frames = status()["frames"].as_u64().unwrap();
    call(
        "set_dynamic_push_v2",
        json!({"channels":[{"name":"TPS_E","hz":100}]}),
    )
    .unwrap();
    until(|| {
        status()["frames"].as_u64().unwrap() >= frames + 12 && status()["fresh"][0] == "TPS_E"
    });
    assert_eq!(session.column_list(), names);
    session.command(WorkerCommand::Stop);
    until(|| status()["active"] == false);
    session.set_recording(false).unwrap();
    until(|| std::fs::read_to_string(&path).is_ok_and(|t| t.lines().count() > 35));
    let text = std::fs::read_to_string(&path).unwrap();
    let mut rows = text.lines();
    let head: Vec<_> = rows.next().unwrap().split(',').collect();
    let col = |name: &str| {
        head.iter()
            .position(|v| v.split(" [").next() == Some(name))
            .unwrap()
    };
    let (rpm, clt, iat, tps) = (col("RPM"), col("CLT"), col("IAT"), col("TPS_E"));
    let rows: Vec<Vec<_>> = rows.map(|r| r.split(',').collect()).collect();
    assert!(rows.iter().all(|r| r.len() == head.len()));
    assert!(
        rows.iter()
            .any(|r| !r[rpm].is_empty() && r[clt].is_empty() && r[iat].is_empty())
    );
    assert!(
        rows.iter()
            .any(|r| r[rpm].is_empty() && !r[clt].is_empty() && r[iat].is_empty())
    );
    assert!(rows.iter().any(|r| !r[iat].is_empty()));
    assert!(rows.iter().any(|r| !r[tps].is_empty() && r[iat].is_empty()));
    session.disconnect().unwrap();
    until(|| status()["capable"] == false);
    let _ = std::fs::remove_file(path);
}

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn verified_full_profile_applies_via_registry_and_receives_all_twenty_fragments_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let session = Session::start(100, Some(defs));
    let call = |name, args: Value| registry::call(&session, name, &args, "agent").unwrap();
    let status = || call("get_dynamic_push_v2", json!({}));
    session.set_policy(Policy::Unattended);
    session.connect("mock").unwrap();
    until(|| status()["capable"] == true);
    let names = session.column_list();
    assert_eq!(names.len(), 484, "ordinary logger definition columns only");
    assert!(names.iter().all(|(name, _)| !name.starts_with("BC ")));
    let available = status()["available"].as_array().unwrap().clone();
    assert_eq!(available.len(), 60);
    let channels: Vec<_> = available
        .iter()
        .map(|entry| {
            let (name, id) = (&entry[0], entry[1].as_u64().unwrap());
            json!({"name":name,"hz": if id <= 12 { 100 } else { 20 }})
        })
        .collect();
    call("set_dynamic_push_v2", json!({"channels":channels}));
    session.command(WorkerCommand::Start);
    until(|| {
        let st = status();
        st["active"] == true
            && st["frames"].as_u64().unwrap() >= 20
            && st["fresh"].as_array().unwrap().len() == 60
    });
    for channel in &channels {
        assert!(
            status()["fresh"]
                .as_array()
                .unwrap()
                .contains(&channel["name"])
        );
    }
    assert_eq!(session.column_list(), names);
    session.command(WorkerCommand::Stop);
    until(|| status()["active"] == false && status()["fresh"].as_array().unwrap().is_empty());
    session.disconnect().unwrap();
}
