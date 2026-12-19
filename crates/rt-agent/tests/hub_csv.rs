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

    s.set_recording(true).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let p1 = s.csv_path();
    assert!(!p1.as_os_str().is_empty(), "REC press must set a csv path");
    s.set_recording(false).unwrap();
    settle();

    s.set_recording(true).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let p2 = s.csv_path();
    s.set_recording(false).unwrap();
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

fn until(mut done: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !done() {
        assert!(t0.elapsed() < Duration::from_secs(5), "timeout");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_failed_file_ends_the_recording_and_the_next_one_works() {
    let s = rec_session();
    let denied = || Err(std::io::Error::other("disk is gone"));
    assert!(s.record(true, denied).unwrap_err().contains("disk is gone"));
    assert!(!s.recording());

    // a folder cannot be opened as the CSV file: the writer fails at once
    let dir = std::env::temp_dir();
    s.record(true, || Ok(dir.clone())).unwrap();
    until(|| !s.recording());
    assert_eq!(s.worker.markers.take_id(), None);
    until(|| s.csv_write_result(&dir).is_some());
    assert!(s.csv_write_result(&dir).unwrap().is_err());

    s.set_recording(true).unwrap();
    let path = s.csv_path();
    std::thread::sleep(Duration::from_millis(300));
    assert!(s.recording());
    s.finish_recording();
    let done = s.csv_write_result(&path).unwrap().unwrap();
    assert!(done.rows > 0 && done.dropped == 0, "{done:?}");
}

#[test]
fn closing_the_app_finishes_the_file_while_a_client_is_connected() {
    use std::io::{BufRead, BufReader, Write};
    let s = rec_session();
    let port = s.mcp_port.load(std::sync::atomic::Ordering::Relaxed);
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut replies = BufReader::new(client.try_clone().unwrap());
    let mut line = String::new();
    writeln!(client, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
    replies.read_line(&mut line).unwrap();
    assert!(line.contains("result"), "{line}");

    s.set_recording(true).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let path = s.csv_path();
    let watch = std::sync::Arc::downgrade(&s);
    drop(s);
    until(|| watch.upgrade().is_none());
    assert!(!read_log_csv(&path).unwrap().times_ms.is_empty());
}
