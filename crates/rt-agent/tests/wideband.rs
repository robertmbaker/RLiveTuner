use rt_agent::{hub::Session, policy::Policy, registry};
use serde_json::json;
#[test]
fn analysis_is_bound_to_mock_epoch_and_labeled_in_history() {
    use std::time::{Duration, Instant};
    let s = Session::start(30, None);
    let ui = |op: &str, epoch: u64| {
        registry::call(
            &s,
            "configure_wideband",
            &json!({"operation":op,"vehicle_epoch":0,"connection_epoch":epoch,"scenario":"disagreement","analysis":{"input":"left","primary":"serial"},"config":{"protocol":"innovate","port":"SIM","stoich":14.7}}),
            "ui",
        )
    };
    assert!(ui("simulate", 0).is_err());
    s.connect("mock").unwrap();
    let until = Instant::now() + Duration::from_secs(4);
    let wait = |f: &dyn Fn() -> bool| {
        while !f() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&|| s.worker.status.load().connected);
    let epoch = s.worker.status.load().connection_epoch;
    assert!(ui("simulate", epoch + 1).is_err());
    assert_eq!(ui("simulate", epoch).unwrap()["simulated"], true);
    s.command(rt_comms::worker::WorkerCommand::Start);
    wait(&|| s.wideband_status()["derived"]["WB Disagreement"] == 1.0);
    let cols = s.column_list();
    let i = cols.iter().position(|x| x.0 == "SIM WB Measured").unwrap();
    assert!(!cols.iter().any(|x| x.0 == "External Wideband Lambda"));
    wait(&|| {
        s.history
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.values.get(i).is_some_and(|v| v.is_finite()))
    });
    s.disconnect().unwrap();
    wait(&|| !s.worker.status.load().connected);
    wait(&|| s.wideband_status()["simulated"] == false);
}

#[test]
fn wideband_policy_and_scope() {
    let s = Session::start(30, None);
    s.set_policy(Policy::ReadOnly);
    let call = |name, args| registry::call(&s, name, &args, "agent");
    assert_eq!(call("wideband_status", json!({})).unwrap()["state"], "off");
    assert!(
        call("configure_wideband", json!({}))
            .unwrap_err()
            .contains("read-only")
    );
    let root = std::env::temp_dir().join(format!("wb-{}", std::process::id()));
    let store = rt_core::tunestore::Store::open(&root).unwrap();
    *s.store_root.lock().unwrap() = root.clone();
    let a = store.create_vehicle("Subaru", "Legacy", "2008");
    let b = store.create_vehicle("Subaru", "Legacy", "2009");
    let epoch = s.set_dtc_vehicle(Some(&a.id));
    let args = json!({"vehicle_epoch":epoch,"operation":"save","config":{"port":"COM99","protocol":"aem_afr","stoich":14.7}});
    s.set_policy(Policy::Unattended);
    assert_eq!(
        call("configure_wideband", args.clone()).unwrap()["queued"],
        true
    );
    let ui = |a| registry::call(&s, "configure_wideband", &a, "ui");
    ui(args.clone()).unwrap();
    ui(json!({"vehicle_epoch":epoch,"operation":"save_analysis","analysis":{"input":"right","offset":0.12,"delay_ms":160}})).unwrap();
    assert!(ui(json!({"vehicle_epoch":epoch,"operation":"save_analysis","analysis":{"points":[[1,1],[0,1]]}})).is_err());
    assert_eq!(
        call("wideband_status", json!({})).unwrap()["saved"]["port"],
        "COM99"
    );
    s.set_dtc_vehicle(Some(&b.id));
    assert!(s.wideband_status()["saved_analysis"].is_null());
    assert!(call("wideband_status", json!({})).unwrap()["saved"].is_null());
    assert!(ui(args).is_err());
    s.set_dtc_vehicle(Some(&a.id));
    assert_eq!(s.wideband_status()["saved_analysis"]["delay_ms"], 160);
    assert_eq!(
        call("wideband_status", json!({})).unwrap()["saved"]["port"],
        "COM99"
    );
    std::fs::remove_dir_all(root).unwrap();
}
