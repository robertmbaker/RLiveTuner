use rt_comms::wideband_analysis::*;
#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn installed_wideband_channels_private_files() {
    let path = std::path::PathBuf::from(std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML").unwrap());
    let lg = rt_core::loggerdef::LoggerDef::load(&path).unwrap();
    let set = lg.param_set_for_ecu("52125A5007", &rt_core::defs::builtin_param_set());
    for input in [
        Input::Left,
        Input::Right,
        Input::MerpLeft,
        Input::MerpRight,
        Input::MerpLambda,
    ] {
        let matched: Vec<_> = set
            .params
            .iter()
            .filter(|p| matches_input(&p.def, input))
            .collect();
        assert_eq!(matched.len(), 1, "{input:?}");
        println!(
            "{input:?}: {} {:x}",
            matched[0].def.name, matched[0].def.address
        );
    }
    assert_eq!(
        set.params
            .iter()
            .filter(|p| matches_target(&p.def, Target::ClosedLoop))
            .count(),
        1
    );
}
#[test]
fn curve_offset_and_limits() {
    let mut c = Setup::default();
    assert_eq!(c.convert(0.), Some(0.5));
    assert_eq!(c.convert(5.), Some(22.39 / 14.7));
    c.points = vec![[0., 0.6], [2., 1.], [5., 1.3]];
    c.offset = 0.1;
    assert_eq!(c.convert(1.9), Some(1.));
    assert!(c.convert(5.).is_none());
    assert!((c.convert(3.4).unwrap() - 1.15).abs() < 1e-9);
    c.points[1][0] = 0.;
    assert!(c.validate().is_err());
}
#[test]
fn aligned_target_signed_error_and_no_stale_target() {
    let mut a = Analysis::default();
    let cfg = Setup {
        delay_ms: 100,
        primary: Primary::Serial,
        ..Setup::default()
    };
    let t = std::time::Instant::now();
    let ms = std::time::Duration::from_millis;
    a.observe(t, &cfg, None, None, Some(0.8));
    let row = a.observe(
        t + ms(100),
        &cfg,
        Some((t + ms(100), 0.88)),
        Some(1.),
        Some(1.),
    );
    assert!((row[5] - 0.08).abs() < 1e-8);
    assert!((row[6] - 10.).abs() < 1e-8);
    assert!(row[7] > 0.);
    assert!(a.observe(t + ms(1500), &cfg, Some((t + ms(1500), 1.)), None, None)[5].is_nan());
}
