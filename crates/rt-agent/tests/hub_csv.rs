// Session-level CSV recording: one FRESH file per REC press (no
// clobbering), real sample rows in each, readable by read_log_csv.
use std::path::PathBuf;
use std::time::Duration;

use rt_agent::hub::Session;
use rt_comms::worker::{WorkerCommand, read_log_csv};

fn rec_session() -> std::sync::Arc<Session> {
    let s = Session::start(30, None);
    s.connect("mock").unwrap();
    s.command(WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "CLT".into()],
    });
    s.command(WorkerCommand::Start);
    std::thread::sleep(Duration::from_millis(300));
    s
}

fn settle() {
    // the writer flushes when its sender drops; give it a beat
    std::thread::sleep(Duration::from_millis(250));
}

#[test]
fn rec_presses_make_distinct_files() {
    let s = rec_session();

    s.set_recording(true);
    std::thread::sleep(Duration::from_millis(700));
    let p1 = s.csv_path();
    assert!(!p1.as_os_str().is_empty(), "REC press must set a csv path");
    s.set_recording(false);
    settle();

    s.set_recording(true);
    std::thread::sleep(Duration::from_millis(500));
    let p2 = s.csv_path();
    s.set_recording(false);
    settle();

    assert_ne!(p1, p2, "each REC press must write its own file");
    for p in [&p1, &p2] {
        assert!(p.exists(), "log file missing: {}", p.display());
        assert!(
            p.metadata().unwrap().len() > 100,
            "log file too small: {}",
            p.display()
        );
        let log = read_log_csv(p).unwrap();
        // the writer records the full running column list; selected
        // params must be present and populated
        assert!(log.names.iter().any(|n| n == "RPM [rpm]"));
        assert!(
            !log.times_ms.is_empty(),
            "no sample rows in {}",
            p.display()
        );
        assert!(log.columns.len() == log.names.len());
        let rpm = log.names.iter().position(|n| n == "RPM [rpm]").unwrap();
        assert!(
            log.columns[rpm].iter().any(|v| v.is_finite()),
            "RPM column has no real samples"
        );
    }
}

#[test]
fn no_file_before_first_rec() {
    let s = rec_session();
    assert!(s.csv_path().as_os_str().is_empty());
    let _: PathBuf = s.csv_path();
}
