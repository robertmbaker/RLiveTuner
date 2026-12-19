use rt_comms::log_compare::{Align, Recording, compare};
use rt_comms::worker::LogData;

#[test]
fn direct_boost_report_understands_sd_relative_pressure_units() {
    let a = log(
        &[0., 100.],
        &[(
            "Manifold_Relative_Pressure_(Direct)*(psi_relative)",
            &[5., 7.],
        )],
    );
    let b = log(
        &[0., 100.],
        &[(
            "Manifold Relative Pressure (Direct)* [psi relative]",
            &[4., 5.],
        )],
    );
    assert_eq!(
        rt_comms::log_compare::session_report(&a, &b, Align::default()).peak_boost_delta,
        Some(2.)
    );
}

#[test]
fn unit_symbols_with_distinct_si_prefixes_never_match() {
    let a = log(&[0.], &[("Power [mW]", &[1.])]);
    let b = log(&[0.], &[("Power [MW]", &[1.])]);
    assert!(compare(&a, &b, Align::default(), None).deltas.is_empty());
}

#[test]
fn duplicate_timestamps_use_last_row_and_backwards_time_is_rejected() {
    let a = log(&[50., 50., 100.], &[("RPM(rpm)", &[1., 3., 4.])]);
    assert_eq!(a.times_ms, vec![0., 50.]);
    assert_eq!(a.values(a.lanes().next().unwrap()).unwrap(), &[3., 4.]);
    for times_ms in [vec![0., f64::NAN], vec![1., 0.]] {
        assert!(
            Recording::new(LogData {
                markers: Vec::new(),
                path: "x".into(),
                names: vec!["rpm".into()],
                times_ms,
                columns: vec![vec![0.; 2]]
            })
            .is_err()
        );
    }
}

fn log(times: &[f64], columns: &[(&str, &[f64])]) -> Recording {
    Recording::new(LogData {
        markers: Vec::new(),
        path: "fixture.csv".into(),
        names: columns.iter().map(|(name, _)| (*name).into()).collect(),
        times_ms: times.to_vec(),
        columns: columns.iter().map(|(_, values)| values.to_vec()).collect(),
    })
    .unwrap()
}

#[test]
fn signed_diff_aligns_on_a_samples_and_leaves_gaps() {
    let a = log(
        &[0., 50., 100., 150., 200., 300., 350., 500.],
        &[("AFR [AFR]", &[10., 10., 10., 10., 10., 10., 10., 10.])],
    );
    let b = log(
        &[0., 100., 150., 450.],
        &[("AFR(AFR)", &[8., 14., f64::NAN, 9.])],
    );
    let report = compare(
        &a,
        &b,
        Align {
            b_offset_ms: 50.,
            max_gap_ms: 110.,
            ..Align::default()
        },
        None,
    );
    let d = &report.deltas[0];
    assert_eq!(d.lane.name, "afr");
    assert_eq!(
        d.values,
        vec![
            None,
            Some(2.),
            Some(-1.),
            Some(-4.),
            None,
            None,
            None,
            Some(1.)
        ]
    );
    assert_eq!(d.stats.count, 4);
    assert_eq!(d.stats.mean, Some(-0.5));
    assert_eq!(report.mean_afr_delta, Some(-0.5));
}

#[test]
fn session_metrics_use_observations_and_detect_rising_rpm_pulls() {
    use rt_comms::log_compare::session_report;
    let a = log(
        &[0., 250., 500., 750., 1000.],
        &[
            ("Throttle Opening Angle(%)", &[20., 90., 95., 90., 20.]),
            ("Engine Speed(rpm)", &[1000., 2000., 2500., 3000., 3200.]),
            ("Manifold Relative Pressure(psi)", &[0., 2., 6., 5., 0.]),
            ("AFR(AFR)", &[14., 12., 11., 12., 14.]),
            ("Knock Sum [count]", &[20., 20., 22., 3., 4.]),
        ],
    );
    let b = log(
        &[0., 250., 500., 750., 1000.],
        &[
            ("Throttle Opening Angle(%)", &[20., 90., 95., 90., 20.]),
            ("Engine Speed(rpm)", &[1000., 2000., 2480., 2800., 3200.]),
            ("Manifold Relative Pressure(psi)", &[0., 2., 4., 3., 0.]),
            ("AFR(AFR)", &[14., 12., 12., 12., 14.]),
            ("Knock Sum [count]", &[0., 0., 0., 0., 0.]),
        ],
    );
    let report = session_report(&a, &b, Align::default());
    assert_eq!(report.peak_boost_delta, Some(2.));
    assert_eq!(report.knock_hits_delta, Some(3.));
    assert_eq!(report.a.pulls.len(), 1);
    assert_eq!(report.paired_pulls[0].rpm_gain_delta, 200.);
    assert_eq!(report.paired_pulls[0].peak_boost_delta, Some(2.));
}

#[test]
fn incompatible_units_ambiguous_channels_and_unknown_units_are_not_subtracted() {
    let a = log(
        &[0.],
        &[
            ("Boost(psi)", &[1.]),
            ("CLT", &[80.]),
            ("RPM [rpm]", &[2.]),
            ("rpm(rpm)", &[3.]),
        ],
    );
    let b = log(
        &[0.],
        &[
            ("Boost(bar)", &[1.]),
            ("CLT", &[176.]),
            ("RPM [rpm]", &[1.]),
        ],
    );
    assert!(compare(&a, &b, Align::default(), None).deltas.is_empty());
    let assumed = compare(
        &a,
        &b,
        Align {
            assume_same_untagged_units: true,
            ..Align::default()
        },
        None,
    );
    assert_eq!(assumed.deltas.len(), 1);
    assert_eq!(assumed.deltas[0].lane.name, "clt");
}

/// A 4 s recording at 100 Hz with one pull in it. With `push`, each row holds
/// one channel, the way Push samples are recorded.
fn pull(push: bool, knock: f64) -> Recording {
    let n = 400;
    let times: Vec<f64> = (0..n).map(|i| i as f64 * 10.).collect();
    let ramp = |i: usize| i.clamp(100, 300) as f64 - 100.;
    type Value = Box<dyn Fn(usize) -> f64>;
    let channels: [(&str, Value); 4] = [
        ("RPM [rpm]", Box::new(move |i| 2000. + ramp(i) * 10.)),
        (
            "TPS [%]",
            Box::new(|i| if (100..300).contains(&i) { 95. } else { 20. }),
        ),
        ("AFR [AFR]", Box::new(move |i| 14. - ramp(i) / 100.)),
        (
            "Knock Sum [count]",
            Box::new(move |i| if i >= 200 { knock } else { 0. }),
        ),
    ];
    let columns: Vec<(&str, Vec<f64>)> = channels
        .iter()
        .enumerate()
        .map(|(c, (name, value))| {
            let cell = |i: usize| {
                if push && i % 4 != c {
                    f64::NAN
                } else {
                    value(i)
                }
            };
            (*name, (0..n).map(cell).collect())
        })
        .collect();
    let columns: Vec<(&str, &[f64])> = columns.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    log(&times, &columns)
}

#[test]
fn push_recordings_compare_like_fully_sampled_ones() {
    use rt_comms::log_compare::session_report;
    for (a, b) in [(true, true), (true, false), (false, true)] {
        let (a, b) = (pull(a, 3.), pull(b, 0.));
        let result = compare(&a, &b, Align::default(), None);
        let rpm = result.deltas.iter().find(|d| d.lane.name == "rpm").unwrap();
        let own = a
            .values(&rpm.lane)
            .unwrap()
            .iter()
            .filter(|v| v.is_finite());
        let own = own.count();
        assert!(rpm.stats.count + 3 >= own, "{} of {own}", rpm.stats.count);
        assert!(rpm.stats.max.unwrap().abs() < 1e-6);
        // one unbroken line through all of them
        let joins = rpm.join_previous.iter().filter(|j| **j).count();
        assert_eq!(joins + 1, rpm.stats.count);

        let report = session_report(&a, &b, Align::default());
        assert_eq!(report.knock_hits_delta, Some(3.));
        assert_eq!(report.paired_pulls.len(), 1);
        for pull in [&report.a.pulls[0], &report.b.pulls[0]] {
            let length = pull.end_ms - pull.start_ms;
            assert!((1900. ..=2050.).contains(&length), "{length}");
            assert!(pull.end_rpm - pull.start_rpm > 1900.);
        }
    }
}

#[test]
fn a_silent_channel_ends_a_line_and_a_pull() {
    use rt_comms::log_compare::{joined, session_report};
    let nan = f64::NAN;
    let times = [0., 100., 200., 300., 600., 700.];
    assert_eq!(
        joined(&times, &[1., nan, 2., nan, 3., 4.], 250.),
        [false, false, true, false, false, true]
    );
    // the throttle stops reporting at 300 ms, so no 500 ms pull was observed
    let times: Vec<f64> = (0..10).map(|i| i as f64 * 100.).collect();
    let throttle: Vec<f64> = (0..10).map(|i| if i < 4 { 95. } else { nan }).collect();
    let rpm: Vec<f64> = (0..10).map(|i| 2000. + i as f64 * 200.).collect();
    let a = log(&times, &[("TPS [%]", &throttle), ("RPM [rpm]", &rpm)]);
    assert!(session_report(&a, &a, Align::default()).a.pulls.is_empty());
}

#[test]
fn rows_with_one_timestamp_keep_every_channel() {
    let nan = f64::NAN;
    let a = log(
        &[0., 10., 10., 10.],
        &[
            ("RPM [rpm]", &[1., 2., nan, 3.]),
            ("AFR [AFR]", &[nan, nan, 14., nan]),
            ("TPS [%]", &[5., nan, nan, nan]),
        ],
    );
    let row = |name: &str| {
        let lane = a.lanes().find(|l| l.name == name).unwrap();
        a.values(lane).unwrap()[1]
    };
    assert_eq!((row("rpm"), row("afr")), (3., 14.));
    assert!(row("tps").is_nan());
}
