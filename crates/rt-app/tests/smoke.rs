//! App-smoke equivalent of SPEC.md §10.6 minus the window: the mock
//! session must connect, log at rate, and feed history + snapshots.

use std::thread;
use std::time::Duration;

use rt_app::session::Session;

#[test]
fn mock_session_connects_and_flows() {
    let session = Session::start(30, None);
    // nothing auto-connects: the app test connects mock, then presses
    // Start (both are user acts in the real UI)
    session.connect("mock").expect("connect mock");
    // nothing logs by default: the session selects what to watch
    session.command(rt_comms::worker::WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "CLT".into(), "Speed".into()],
    });
    session.command(rt_comms::worker::WorkerCommand::Start);
    thread::sleep(Duration::from_millis(600));

    let st = session.worker.status.load_full();
    assert!(st.connected, "mock did not connect: {:?}", st.state);
    assert_eq!(st.ecu_id, "52125A5007");
    assert!(
        st.total_samples > 5,
        "too few samples: {}",
        st.total_samples
    );
    assert!(
        (st.actual_sample_hz - 30.0).abs() < 10.0,
        "hz {}",
        st.actual_sample_hz
    );
    drop(st);

    // snapshot carries decoded values (drive-cycle model moves RPM)
    let snap = session.worker.latest.load_full();
    assert_eq!(snap.values.len(), session.column_list().len());
    assert!(
        snap.values.iter().any(|v| v.is_finite()),
        "no decoded values"
    );

    // history is filling for the charts
    let n = session.history.lock().unwrap().len();
    assert!(n >= 5, "history len {n}");

    session.set_recording(true).unwrap();
    assert!(session.recording());
    // let a couple of frames pass through the CSV path
    thread::sleep(Duration::from_millis(150));
    session.set_recording(false).unwrap();
    drop(session); // joins worker + csv threads
}

/// the app session populates its parameter list from the ECU's logger
/// definitions — the connected ECU (id from the bus) drives what is
/// loggable, exactly like RomRaider / FastECU
#[test]
#[ignore = "needs the private fixtures/ folder"]
fn mock_session_param_list_follows_ecu_defs_private_files() {
    let defs = rt_core::loggerdef::find_logger_defs(std::path::Path::new(r"fixtures/SubaruDefs"));
    let Some(path) = defs else {
        panic!("needs the private fixtures/ folder");
    };
    let session = Session::start(
        20,
        Some(rt_core::loggerdef::LoggerDef::load(&path).unwrap()),
    );
    session.connect("mock").expect("connect mock");
    session.command(rt_comms::worker::WorkerCommand::Start);
    thread::sleep(Duration::from_millis(700));
    // default-off selection: turn the full def list on for the test
    let all: Vec<String> = session.column_list().into_iter().map(|(n, _)| n).collect();
    session.command(rt_comms::worker::WorkerCommand::ApplyParamSelection { names: all });
    thread::sleep(Duration::from_millis(400));

    let st = session.worker.status.load_full();
    assert!(
        st.params_source.contains("52125A5007"),
        "{}",
        st.params_source
    );
    drop(st);

    let cols = session.column_list();
    // the worker upgrades to the per-CAL defs (MerpMod adds ~92 live RAM
    // params): derive the count
    let lg = rt_core::loggerdef::find_logger_defs_for_ecu(
        std::path::Path::new(r"fixtures/SubaruDefs"),
        "52125A5007",
        Some("A2TBAM16"),
        false,
    )
    .expect("per-CAL defs for mock ECU");
    let n_defs = lg
        .param_set_for_ecu("52125A5007", &rt_core::defs::builtin_param_set())
        .params
        .len();
    assert_eq!(cols.len(), n_defs, "def-driven param count");

    // every def param traces a live value: NaN only where the model is
    // silent, and the unmodeled 360 are animated (finite) by the sim
    let snap = session.worker.latest.load_full();
    assert_eq!(snap.values.len(), n_defs);
    let finite = snap.values.iter().filter(|v| v.is_finite()).count();
    assert!(finite > 350, "animated values too few: {finite}");

    // charts see it too
    let n = session.history.lock().unwrap().len();
    assert!(n >= 5, "history len {n}");
    drop(session);
}
