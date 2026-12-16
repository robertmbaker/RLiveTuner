//! Opt-in read-only throughput test on an isolated Windows ECU bench.
#![cfg(windows)]

use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use rt_comms::{
    Phy,
    openport::OpenPortIso15765,
    worker::{WorkerCommand, read_log_csv, spawn_worker, write_csv},
};
use rt_core::{defs::builtin_param_set, translator::Translator};

#[test]
#[ignore = "requires the powered A2TB000N bench ECU and exclusive OpenPort access"]
fn openport_worker_sustains_faster_logging() {
    let required_id =
        std::env::var("RT_POLL_BENCH_ID").expect("set RT_POLL_BENCH_ID on an isolated bench");
    assert_eq!(required_id, "52125A5007");
    let (tx, rx) = crossbeam_channel::bounded(1024);
    let columns = Arc::new(Mutex::new(Vec::new()));
    let mut worker = spawn_worker(
        None,
        Translator::new(builtin_param_set()),
        "",
        33,
        Some(tx),
        None,
        columns.clone(),
    );
    let mut phy = OpenPortIso15765::auto().unwrap();
    phy.initialize()
        .expect("initialize the default OpenPort transport");
    assert!(
        phy.uses_event_io(),
        "the bench regression requires overlapped I/O"
    );
    worker
        .send(WorkerCommand::Connect {
            phy: Box::new(phy),
            label: "OpenPort bench".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !worker.status.load().connected {
        assert!(Instant::now() < deadline, "ECU identification timed out");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.status.load().ecu_id, required_id);
    let names: Vec<_> = columns
        .lock()
        .unwrap()
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    let csv = std::env::temp_dir().join(format!(
        "rlivetuner-live-polling-{}.csv",
        std::process::id()
    ));
    let output = csv.clone();
    let writer = thread::spawn(move || write_csv(rx, &names, &output));
    worker
        .send(WorkerCommand::ApplyParamSelection {
            names: [
                "RPM", "CLT", "MAP", "Speed", "IAT", "TPS", "Volts", "MapErr", "VVT_R", "VVT_L",
                "OCV_Duty",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        })
        .unwrap();
    worker.send(WorkerCommand::Start).unwrap();
    thread::sleep(Duration::from_millis(30_500));
    worker.send(WorkerCommand::Stop).unwrap();
    worker.shutdown();
    let status = worker.status.load();
    let rows = writer.join().unwrap().unwrap();
    let log = read_log_csv(&csv).unwrap();
    assert_eq!(rows as usize, log.times_ms.len());
    assert_eq!(rows, status.total_samples);
    let first = log.times_ms.first().copied().expect("empty CSV");
    let times: Vec<_> = log
        .times_ms
        .iter()
        .filter(|&&t| t >= first + 500.0)
        .map(|t| (t * 1000.0).round() as i64)
        .collect();
    let rpm = log.names.iter().position(|name| name == "RPM").unwrap();
    assert!(log.columns[rpm].last().unwrap().is_finite());
    assert!(
        times.len() > 2,
        "no sustained stream: {} samples",
        times.len()
    );
    let hz = (times.len() - 1) as f64 * 1e6 / (times.last().unwrap() - times[0]) as f64;
    let mut gaps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_unstable();
    let p99 = gaps[(gaps.len() - 1) * 99 / 100];
    let max = gaps.last().unwrap();
    println!(
        "worker: {} samples, {hz:.1} Hz, p99={p99} us, max={max} us, errors={}, drops={}",
        times.len(),
        status.write_errors,
        status.dropped_samples
    );
    assert!(
        hz >= 65.0 && p99 <= 20_000 && *max <= 100_000,
        "worker did not sustain fast polling"
    );
    assert_eq!(status.write_errors, 0);
    assert_eq!(status.dropped_samples, 0);
    println!("CSV verified: {rows} rows at {}", csv.display());
}
