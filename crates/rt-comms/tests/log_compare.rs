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
