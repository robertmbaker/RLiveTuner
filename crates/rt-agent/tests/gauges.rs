use rt_agent::{hub::Session, mcp, policy::Policy};
use rt_comms::worker::WorkerCommand;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn wait(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn call(s: &Arc<Session>, name: &str, arguments: Value) -> (bool, String) {
    let r = mcp::dispatch(
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":name,"arguments":arguments}}),
        s,
    )
    .unwrap();
    let r = &r["result"];
    (
        r["isError"].as_bool().unwrap(),
        r["content"][0]["text"].as_str().unwrap().into(),
    )
}

fn read(s: &Arc<Session>) -> Value {
    let (error, text) = call(s, "get_gauge_dashboard", json!({}));
    assert!(!error, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn mcp_gauges_share_logged_values_policy_and_persist_only_configuration() {
    let root = std::env::temp_dir().join(format!(
        "rlivetuner-gauges-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let s = Session::start(60, None);
    *s.store_root.lock().unwrap() = root.clone();
    let list = mcp::dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}), &s).unwrap();
    for name in ["get_gauge_dashboard", "set_gauge_dashboard"] {
        assert!(
            list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    s.connect("mock").unwrap();
    wait(|| s.worker.status.load().connected);
    let (name, unit) = s
        .column_list()
        .into_iter()
        .find(|(name, _)| name == "RPM")
        .unwrap();
    let setting = json!({"gauges":[{"channel":name,"unit":unit,"min":0,"max":8000,
        "high_warning":0,"high_critical":1,"debounce_ms":20,"audible":true}],"muted":false});
    s.set_policy(Policy::ReadOnly);
    let (err, text) = call(&s, "set_gauge_dashboard", setting.clone());
    assert!(err && text.contains("read-only"));
    assert_eq!(read(&s)["gauges"], json!([]));
    s.set_policy(Policy::Unattended);
    assert!(
        call(&s, "set_gauge_dashboard", setting.clone()).0,
        "disabled channel accepted"
    );
    s.command(WorkerCommand::ApplyParamSelection { names: vec![name] });
    wait(|| read(&s)["choices"][0]["unit"] == unit);
    let (err, text) = call(&s, "set_gauge_dashboard", setting.clone());
    assert!(!err, "{text}");
    assert!(read(&s)["readings"][0]["value"].is_null());
    s.command(WorkerCommand::Start);
    wait(|| read(&s)["readings"][0]["alarm_active"] == true);
    let latest = read(&s);
    assert!(latest["readings"][0]["value"].as_f64().unwrap() > 1.);
    assert_eq!(latest["readings"][0]["zone"], "critical");
    assert!(
        s.take_gauge_alert(),
        "MCP reads do not consume the desktop's alert"
    );
    assert!(!s.take_gauge_alert(), "alert is one-shot");
    s.command(WorkerCommand::Stop);
    wait(|| !s.worker.status.load().running);
    assert!(read(&s)["readings"][0]["value"].is_null());
    assert!(!s.take_gauge_alert());
    let reopened = Session::start(60, None);
    *reopened.store_root.lock().unwrap() = root.clone();
    let reloaded = read(&reopened);
    assert_eq!(reloaded["gauges"], latest["gauges"]);
    assert!(reloaded["readings"][0]["value"].is_null());
    assert_eq!(reloaded["readings"][0]["logging"], false);
    reopened.set_policy(Policy::Unattended);
    assert!(
        !call(
            &reopened,
            "set_gauge_dashboard",
            json!({"gauges":[],"muted":true})
        )
        .0
    );
    assert_eq!(read(&reopened)["muted"], true);
    assert_eq!(read(&reopened)["gauges"], json!([]));
    let _ = std::fs::remove_dir_all(root);
}
