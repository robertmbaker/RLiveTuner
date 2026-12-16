use rt_core::gauges::{Dashboard, Gauge, GaugeConfig, Zone};
use std::time::{Duration, Instant};

fn gauge() -> Gauge {
    Gauge {
        channel: "RPM".into(),
        unit: "rpm".into(),
        min: 0.,
        max: 9000.,
        high_warning: Some(6000.),
        high_critical: Some(7000.),
        hysteresis: 200.,
        debounce_ms: 100,
        audible: true,
        ..Gauge::default()
    }
}

#[test]
fn fresh_debounced_critical_is_one_shot_until_hysteresis_clears() {
    let mut d = Dashboard::default();
    d.set_config(GaugeConfig {
        muted: false,
        gauges: vec![gauge()],
    });
    d.set_channels(&[("RPM".into(), "rpm".into())], &[true]);
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    for (ms, rpm) in [(0, 7100.), (40, 6900.), (60, 7200.), (140, 7250.)] {
        d.observe(0, rpm, at(ms));
        assert!(!d.take_alert(at(ms)));
    }
    assert_eq!(d.readings(at(150))[0].zone, Some(Zone::Critical));
    assert!(!d.take_alert(at(170)), "a redraw is not a new observation");
    d.observe(0, 7200., at(171));
    assert!(d.take_alert(at(171)));
    assert!(!d.take_alert(at(172)));
    for (ms, rpm) in [(180, 6850.), (225, 7010.), (340, 7150.)] {
        d.observe(0, rpm, at(ms));
        assert!(!d.take_alert(at(ms)));
    }
    d.observe(0, 6799., at(350));
    d.observe(0, 7100., at(360));
    d.observe(0, 7150., at(460));
    assert!(d.take_alert(at(460)));
    d.observe(0, f64::NAN, at(500));
    assert_eq!(d.readings(at(501))[0].value, None);
    d.observe(0, 7100., at(510));
    d.observe(0, 7150., at(620));
    assert!(
        !d.take_alert(at(620)),
        "a missing sample is not evidence of re-arm"
    );
}

#[test]
fn sparse_frames_and_invalid_samples_do_not_advance_another_channels_alarm() {
    let mut d = Dashboard::default();
    d.set_config(GaugeConfig {
        muted: false,
        gauges: vec![gauge()],
    });
    d.set_channels(
        &[("RPM".into(), "rpm".into()), ("CLT".into(), "°C".into())],
        &[true, true],
    );
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    d.observe(0, 7200., at(0));
    for ms in [100, 300, 499, 501] {
        d.observe(1, 95., at(ms));
        assert!(!d.take_alert(at(ms)));
    }
    assert_eq!(d.readings(at(501))[0].value, None);
    d.observe(0, 7200., at(520));
    assert!(!d.take_alert(at(520)), "a stale gap resets debounce");
    d.observe(0, f64::NAN, at(600));
    d.observe(0, 7200., at(625));
    assert!(
        !d.take_alert(at(625)),
        "an invalid observation resets debounce"
    );
    d.observe(0, 7200., at(725));
    assert!(
        !d.take_alert(at(876)),
        "an expired alert is discarded even when the reading is fresh"
    );
    assert_eq!(d.readings(at(876))[0].value, Some(7200.));
    d.set_channels(&[("RPM".into(), "rpm".into())], &[false]);
    assert_eq!(d.readings(at(877))[0].value, None);
    assert!(!d.readings(at(877))[0].logging);
}

#[test]
fn low_critical_mute_drops_pending_alert_and_does_not_replay_on_unmute() {
    let g = Gauge {
        channel: "AFR".into(),
        unit: "AFR".into(),
        min: 8.,
        max: 22.,
        low_warning: Some(12.),
        low_critical: Some(10.),
        hysteresis: 1.,
        debounce_ms: 0,
        audible: true,
        ..Gauge::default()
    };
    let mut cfg = GaugeConfig {
        muted: false,
        gauges: vec![g],
    };
    assert!(cfg.validate().is_ok());
    let mut d = Dashboard::default();
    d.set_config(cfg.clone());
    d.set_channels(&[("AFR".into(), "AFR".into())], &[true]);
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    d.observe(0, 11.5, at(0));
    assert_eq!(d.readings(at(0))[0].zone, Some(Zone::Warning));
    d.observe(0, 9., at(1));
    cfg.muted = true;
    d.set_config(cfg.clone());
    assert!(!d.take_alert(at(1)));
    cfg.muted = false;
    d.set_config(cfg);
    d.observe(0, 10.8, at(2));
    d.observe(0, 9., at(3));
    assert!(!d.take_alert(at(3)));
    d.observe(0, 11.1, at(4));
    d.observe(0, 9., at(5));
    assert!(d.take_alert(at(5)));
}

#[test]
fn rejects_conflicting_thresholds_and_does_not_rebind_across_units() {
    let g = gauge();
    let mut cfg = GaugeConfig {
        muted: false,
        gauges: vec![g.clone()],
    };
    cfg.gauges[0].low_warning = Some(7500.);
    assert!(cfg.validate().is_err());
    cfg.gauges[0] = g.clone();
    cfg.gauges.push(g.clone());
    assert!(cfg.validate().is_err());
    cfg.gauges.pop();
    let mut d = Dashboard::default();
    d.set_config(cfg);
    d.set_channels(&[("RPM".into(), "rev/s".into())], &[true]);
    assert!(!d.is_logged(&g));
    d.set_channels(
        &[("RPM".into(), "rpm".into()), ("RPM".into(), "rpm".into())],
        &[true, true],
    );
    assert!(!d.is_logged(&g));
    assert!(d.choices().is_empty());
}
