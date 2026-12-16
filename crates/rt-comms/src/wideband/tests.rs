use super::*;
fn cfg(protocol: Protocol) -> Config {
    Config {
        protocol,
        port: "COM7".into(),
        stoich: 14.7,
    }
}
#[test]
fn fragmented_serial_formats_and_faults() {
    use Protocol::*;
    for (p, data) in [
        (AemAfr, &b"14.7\r\n"[..]),
        (AemLambda, b"1.000\n"),
        (AemStatus, b"1.000\tReady\tNo-errors\r"),
        (Innovate, b"\xb2\x82\x43\x13\x03\x74"),
    ] {
        let mut d = Decoder::default();
        let mut out = vec![];
        for &b in data {
            if let Some(v) = d.feed(b, &cfg(p)) {
                out.push(v);
            }
        }
        assert_eq!(out, vec![Observation::Lambda(1.)]);
    }
    for (p, data) in [
        (AemAfr, &b"NaN\r"[..]),
        (AemAfr, b"1.00\r"),
        (AemStatus, b"1.0\tWarmup\tNo-errors\r"),
        (Innovate, b"\xb2\x82\x47\x13\x03\x74"),
    ] {
        let mut d = Decoder::default();
        assert_eq!(
            data.iter()
                .filter_map(|&b| d
                    .feed(b, &cfg(p))
                    .map(|v| if let Observation::Lambda(x) = v {
                        Some(x)
                    } else {
                        None
                    }))
                .collect::<Vec<_>>(),
            vec![None]
        );
    }
}
#[test]
fn bounded_age_and_no_future_samples() {
    let t = Instant::now();
    let mut s = Status::default();
    s.update(t, Observation::Lambda(1.), 14.7);
    assert!(s.sample(t - Duration::from_millis(1)).is_none());
    assert_eq!(s.sample(t).unwrap(), [1., 14.7, 0.]);
    assert!(s.sample(t + Duration::from_millis(501)).is_none());
    s.update(t, Observation::Invalid, 14.7);
    assert!(s.sample(t).is_none());
}

#[test]
fn mock_ecu_frames_include_external_observations_and_drop_stale_values() {
    use crate::{
        ecusim::EcuSim,
        mockphy::MockCanPhy,
        worker::{WorkerCommand, spawn_worker},
    };
    use rt_core::{defs::builtin_param_set, translator::Translator};
    let columns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (tx, rx) = crossbeam_channel::unbounded();
    let mut w = spawn_worker(
        None,
        Translator::new(builtin_param_set()),
        "",
        10,
        Some(tx),
        None,
        columns.clone(),
    );
    let mut state = Status::default();
    let mut decoder = Decoder::default();
    for &b in b"14.7\r" {
        if let Some(value) = decoder.feed(b, &cfg(Protocol::AemAfr)) {
            state.update(Instant::now(), value, 14.7);
        }
    }
    let feed = Arc::new(Feed {
        simulated: false,
        config: cfg(Protocol::AemAfr),
        status: ArcSwap::from_pointee(state),
    });
    w.wideband.active.store(Some(feed.clone()));
    w.send(WorkerCommand::Connect {
        phy: Box::new(MockCanPhy::new(EcuSim::new())),
        label: "mock".into(),
    })
    .unwrap();
    w.send(WorkerCommand::Start).unwrap();
    let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let i = columns
        .lock()
        .unwrap()
        .iter()
        .position(|x| x.0 == CHANNELS[0].0)
        .unwrap();
    assert_eq!(&first.values[i..i + 2], &[1., 14.7]);
    assert!(first.values[i + 2] <= 500.);
    let mut stale = Status::default();
    stale.update(
        Instant::now() - Duration::from_secs(1),
        Observation::Lambda(1.),
        14.7,
    );
    feed.status.store(Arc::new(stale));
    let deadline = Instant::now() + Duration::from_secs(2);
    let expired = loop {
        let row = rx.recv_deadline(deadline).unwrap();
        if row.values[i].is_nan() {
            break row;
        }
    };
    let names: Vec<_> = columns
        .lock()
        .unwrap()
        .iter()
        .map(|(name, unit)| crate::log_compare::tagged_header(name, unit))
        .collect();
    let path = std::env::temp_dir().join(format!("wideband-{}.csv", std::process::id()));
    let (out, rows) = crossbeam_channel::unbounded();
    out.send(first).unwrap();
    out.send(expired).unwrap();
    drop(out);
    assert_eq!(crate::worker::write_csv(rows, &names, &path).unwrap(), 2);
    let log = crate::worker::read_log_csv(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(log.names[i], names[i]);
    assert_eq!(log.columns[i][0], 1.0);
    assert_eq!(log.columns[i + 1][0], 14.7);
    assert!(log.columns[i][1].is_nan());
    w.wideband.stop();
    while rx.recv_deadline(deadline).unwrap().values.len() > i {}
    w.shutdown();
}
#[test]
fn stopped_simulation_does_not_publish_to_retained_feed() {
    let wb = Wideband::default();
    wb.simulate(Config::default(), "sweep").unwrap();
    let feed = wb.current().unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    while feed.status.load().valid < 3 {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(feed.status.load().health(Instant::now()).hz > 0.);
    wb.stop();
    let count = feed.status.load().valid;
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(feed.status.load().valid, count);
}

#[test]
fn simulator_uses_protocol_frames_and_rejects_replacement() {
    let wb = Wideband::default();
    assert!(!wb.is_simulated());
    assert!(wb.simulate(Config::default(), "typo").is_err());
    for p in Protocol::ALL {
        for name in [
            "sweep",
            "fixed",
            "step",
            "warmup",
            "calibration",
            "fault",
            "dropout",
            "corrupt",
            "disagreement",
            "delayed",
        ] {
            wb.simulate(cfg(p), name).unwrap();
            assert!(wb.is_simulated());
            assert!(wb.simulate(cfg(p), "fixed").is_err());
            let f = wb.current().unwrap();
            let s = f.status.load();
            let now = Instant::now();
            let h = s.health(now);
            assert_eq!(
                s.sample(now).is_some(),
                !matches!(name, "warmup" | "calibration" | "fault" | "corrupt"),
                "{p:?} {name} {h:?}"
            );
            if name == "corrupt" {
                assert_eq!(h.link, "corrupt");
            }
            if p == Protocol::Innovate && matches!(name, "warmup" | "calibration" | "fault") {
                assert_eq!(h.sensor, name);
                if name == "fault" {
                    assert_eq!(h.code, Some(8))
                }
            }
            wb.stop();
            assert!(!wb.is_simulated());
        }
    }
}

#[test]
fn frame_rate_and_age_distinguish_status_corruption_and_silence() {
    let mut s = Status::default();
    let mut d = Decoder::default();
    let c = cfg(Protocol::AemStatus);
    let t = Instant::now();
    assert_eq!(s.health(t).link, "waiting");
    for (i, line) in [
        "1.0\tReady\tNo-errors\r",
        "0.0\tWarmup\tNo-errors\r",
        "1.0\tReady\tError\r",
        "bad\r",
    ]
    .iter()
    .enumerate()
    {
        let now = t + Duration::from_millis(i as u64 * 50);
        for b in line.bytes() {
            if let Some(v) = d.feed(b, &c) {
                s.update(now, v, c.stoich)
            }
        }
        let h = s.health(now);
        assert_eq!(h.sensor, ["ready", "warmup", "fault", "unknown"][i]);
        if i > 0 {
            assert!(s.sample(now).is_none());
            assert_eq!(h.hz, 20.)
        }
    }
    let h = s.health(t + Duration::from_millis(160));
    assert_eq!(h.link, "corrupt");
    assert_eq!(h.age_ms, Some(10.));
    assert_eq!(s.health(t + Duration::from_secs(1)).hz, 0.);
}

#[test]
fn mts_functions_are_not_lambda_or_link_failures() {
    let c = cfg(Protocol::Innovate);
    let mut d = Decoder::default();
    let mut state = Status::default();
    let now = Instant::now();
    for (tag, expected) in [
        (0x43, "ready"),
        (0x47, "oxygen"),
        (0x4b, "calibration"),
        (0x4f, "calibration_required"),
        (0x53, "warmup"),
        (0x57, "heater_calibration"),
        (0x5b, "fault"),
        (0x5f, "flash_level"),
    ] {
        for b in [0xb2, 0x82, tag, 0x13, 3, 0x74] {
            if let Some(v) = d.feed(b, &c) {
                state.update(now, v, c.stoich)
            }
        }
        let h = state.health(now);
        assert_eq!(h.link, "live");
        assert_eq!(h.sensor, expected);
        assert_eq!(h.code, (tag == 0x5b).then_some(500));
        assert_eq!(state.sample(now).is_some(), tag == 0x43);
    }
    assert_eq!(state.health(now + Duration::from_millis(501)).link, "stale");
}
