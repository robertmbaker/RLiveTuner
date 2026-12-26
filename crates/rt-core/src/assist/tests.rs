use super::{Signal::*, *};
use crate as core_lib;
use crate::{
    maps::{RomDef, RomDoc},
    snapshot::{RamTableStatus, RamTuneSnapshot},
};
#[path = "../../tests/data/assist_fixture.rs"]
mod fixture;

fn stage(name: &str) -> &'static Stage {
    Stage::by_key(name).unwrap()
}

fn observations(sd: bool, n: usize) -> Vec<Sample> {
    (0..n)
        .map(|i| {
            let mut r = Sample::empty(i as i64 * 100_000);
            for (s, v) in [
                (Rpm, 2000.),
                (Coolant, 85.),
                (Iat, 32.),
                (Throttle, 16.),
                (Load, 0.6),
                (Feedback, 0.),
                (Learned, 0.),
                (Iam, 1.),
                (Absolute, 500. * 0.01933677),
                (Boost, -5.),
                (MafV, 2.),
                (Mode, 8.),
                (Short, 3.),
                (Long, 1.),
                (Front, 1.),
                (Ve, 0.75),
                (Blend, 0.),
                (Ethanol, 10.),
                (AirMode, if sd { 3. } else { 1. }),
            ] {
                r.set(s, v);
            }
            r
        })
        .collect()
}

struct Setup {
    doc: RomDoc,
    rd: RomDef,
    ram: RamTuneSnapshot,
    rows: Vec<Sample>,
    stage: &'static Stage,
}

impl Setup {
    fn new(sd: bool) -> Self {
        let (doc, rd) = fixture::calibration(sd);
        let t = &rd.tables[if sd { 0 } else { 2 }];
        let addr = t.addr.unwrap();
        let num_bytes = t.sizex * t.sizey * t.st.size();
        let cells = doc.get(addr, num_bytes).unwrap().to_vec();
        let slot = RamTableStatus {
            name: t.name.clone(),
            rom_addr: addr,
            num_bytes,
            ram_addr: Some(0xffffb800),
            allocated: true,
            active: true,
            modified: false,
            pending_alloc: false,
            pending_activate: false,
            live: Some(cells.clone()),
            staged: Some(cells),
        };
        let ram = RamTuneSnapshot {
            state_bits: 1,
            supported: true,
            directory_valid: true,
            connection_epoch: 7,
            remaining_bytes: Some(12),
            tables: vec![slot],
            ..Default::default()
        };
        Self {
            doc,
            rd,
            ram,
            rows: observations(sd, 31),
            stage: stage(if sd { "sd" } else { "maf" }),
        }
    }
    fn plan(&self) -> Result<Proposal, String> {
        let mut evidence = SessionEvidence::default();
        for row in &self.rows {
            evidence.observe(row);
        }
        evidence.propose(&self.rows, self.stage, &self.doc, &self.rd, &self.ram, 3)
    }
    fn set(&mut self, s: Signal, v: f64) {
        for r in &mut self.rows {
            r.set(s, v);
        }
    }
    fn baseline(&mut self, bytes: Vec<u8>) {
        self.ram.tables[0].live = Some(bytes.clone());
        self.ram.tables[0].staged = Some(bytes);
    }
}

#[test]
fn profiles_resolve_units_and_prefer_verified_learning() {
    let columns = [
        ("Engine Speed", "rpm"),
        ("Intake Air Temperature", "°F"),
        ("MAP", "kPa absolute"),
        ("Boost", "psi absolute"),
        ("A/F Learning #1 (4-byte)*", "%"),
        ("A/F Learning #1 (2-byte)**", "%"),
        ("SIM WB Measured", "lambda"),
        ("A/F Sensor #1", "estimated AFR"),
        ("MAF Voltage", "V"),
    ]
    .map(|(n, u)| (n.into(), u.into()));
    let l = Layout::new(&columns);
    let row = l.sample(300, |i| {
        Some([2000., 86., 100., 8., 10., 2., 1., 14.7, f64::NAN][i])
    });
    assert!((row[Iat] - 30.).abs() < 1e-7 && (row[Absolute] - 14.5037738).abs() < 1e-7);
    assert!(!row.has(Boost) && !row.has(Wb) && !row.has(MafV));
    assert_eq!(row[Long], 2.);
    assert!((row[Front] - 1.).abs() < 1e-7);
    assert_eq!(Layout::selected(&columns, |i| i != 5).index(Long), Some(4));
    assert_eq!(
        Layout::new(&[columns[0].clone(), columns[0].clone()]).index(Rpm),
        None
    );
    let builtins = profiles(&columns);
    assert_eq!(builtins.len(), 9);
    for p in builtins {
        assert_eq!(Stage::named(&p.name).unwrap().key, p.stage);
        assert!(p.params.contains(&"Engine Speed".to_string()));
        assert!(p.missing.contains(&"Coolant Temperature"));
        assert!(p.params.iter().all(|n| !n.starts_with("SIM")));
    }
}

#[test]
fn report_respects_delay_gaps_and_loop_boundaries() {
    let mut rows = observations(false, 7);
    for r in &mut rows {
        r.set(Wb, 1.02);
        r.set(Aligned, 1.);
        r.set(FinalBase, 0.8);
    }
    for r in &mut rows[2..] {
        r.set(Mode, 10.);
        r.set(Wb, 0.84);
    }
    let r = analyze(&rows, stage("open_loop"), Some(200));
    assert_eq!(r.closed_lambda_error_pct.samples, 2);
    assert!((r.closed_lambda_error_pct.mean.unwrap() - 2.).abs() < 1e-6);
    assert_eq!(r.open_base_error_pct.samples, 3);
    assert!((r.open_base_error_pct.mean.unwrap() - 5.).abs() < 1e-6);
    assert_eq!(
        analyze(&rows, stage("open_loop"), None)
            .open_base_error_pct
            .samples,
        0
    );
    for r in &mut rows[4..] {
        r.t_us += 1_000_000;
    }
    rows[6].set(Disagree, 1.);
    let r = analyze(&rows, stage("open_loop"), Some(200));
    assert_eq!((r.gaps, r.open_base_error_pct.samples), (1, 0));
    assert!(r.hazards.contains(&"Wideband sources disagree"));
    for row in &mut rows {
        row.set(Wb, f64::NAN);
    }
    assert_eq!(
        analyze(&rows, stage("open_loop"), Some(0))
            .open_base_error_pct
            .samples,
        0
    );
}

#[test]
fn signed_boost_is_separated_by_gear_and_duty_is_derived() {
    let mut rows = observations(false, 5);
    for (r, g) in rows.iter_mut().zip([2., 2., 3., 0., 3.5]) {
        r.set(Gear, g);
        r.set(Boost, 10.);
        r.set(BoostTarget, 8.);
        r.set(Pulse, 6.);
    }
    rows[2].set(BoostTarget, f64::NAN);
    rows[2].set(BoostError, 1.);
    let r = analyze(&rows, stage("boost"), None);
    assert_eq!(r.boost_error_psi_by_gear.len(), 2);
    assert_eq!(r.boost_error_psi_by_gear[&2].mean, Some(-2.));
    assert_eq!(r.boost_error_psi_by_gear[&3].mean, Some(1.));
    assert_eq!(r.injector_duty_pct.low, Some(10.));
    assert_eq!(r.stable, 0);
}

#[test]
fn steady_filter_is_time_based_and_never_bridges_sparse_rows() {
    let mut rows = observations(false, 2);
    rows[1].set(MafV, 2.02);
    assert!(steady(&rows[0], &rows[1], false));
    rows[1].t_us = 50_000;
    assert!(!steady(&rows[0], &rows[1], false));
    rows[1].t_us = MAX_GAP_US + 1;
    assert!(!steady(&rows[0], &rows[1], false));
    rows[1].t_us = 100_000;
    rows[0].set(Throttle, f64::NAN);
    assert!(!steady(&rows[0], &rows[1], true));
    let r = analyze(&[], stage("baseline"), None);
    assert!(r.median_trim_pct.is_none() && r.missing.len() > 4);
}

#[test]
fn proposals_match_exact_bytes_axes_and_caps() {
    for sd in [false, true] {
        let f = Setup::new(sd);
        let p = f.plan().unwrap();
        assert_eq!(p.review().cells.len(), 1);
        let c = &p.review().cells[0];
        assert_eq!((c.x, c.y), if sd { (8, 6) } else { (0, 20) });
        assert_eq!((c.samples, c.trim_pct), (30, 4.));
        assert!(c.change_pct > 0.49 && c.change_pct <= if sd { 0.5 } else { 1. });
        assert_eq!(p.review().expires_us, 3_000_000 + APPROVAL_US);
        assert_eq!(p.review().id, f.plan().unwrap().review().id);
        assert_eq!(p.review().connection_epoch, 7);
        assert_eq!(p.generation(), 3);
        let (off, size) = if sd {
            ((6 * 24 + 8) * 2, 2)
        } else {
            (20 * 4, 4)
        };
        assert_eq!(&p.original()[..off], &p.revised()[..off]);
        assert_eq!(&p.original()[off + size..], &p.revised()[off + size..]);
        assert_ne!(
            &p.original()[off..off + size],
            &p.revised()[off..off + size]
        );
        assert_eq!(
            p.original(),
            f.doc.get(p.address(), p.original().len()).unwrap()
        );
    }
}

#[test]
fn ve_uses_effective_blend_curve_and_refuses_ambiguous_routing() {
    let mut f = Setup::new(true);
    f.set(Blend, 0.5);
    assert!(f.plan().unwrap_err().contains("blended"));
    f.doc.image[0xe9e8c] = 1;
    assert_eq!(f.plan().unwrap().address(), 0xe54fc);
    f.doc.image[0xe9f48..][..22].fill(255);
    assert!(f.plan().is_err());
    f.ram.tables[0].name = "Volumetric Efficiency Table 2".into();
    f.ram.tables[0].rom_addr = 0xe5998;
    let p = f.plan().unwrap();
    assert_eq!(p.address(), 0xe5998);
    let mut changed = f.rows[0].clone();
    changed.set(Blend, 0.7);
    assert!(p.guard(&changed).is_err());
    f.doc.image[0xe9e8c] = 5;
    assert!(f.plan().is_err());
    f.doc.image[0xe9e8c] = 0;
    f.set(Blend, 1.);
    assert!(f.plan().is_ok());
    f.set(AirMode, 4.);
    assert!(f.plan().is_err());
}

#[test]
fn even_one_fault_or_missing_sample_blocks_review() {
    let mut f = Setup::new(false);
    for (s, v) in [
        (Feedback, -1.4),
        (Learned, -0.35),
        (Iam, 0.9),
        (Mode, 14.),
        (Mode, 10.),
        (Coolant, 74.),
        (Coolant, 105.),
        (Iat, 56.),
        (Long, 11.),
        (Short, f64::NAN),
        (Boost, 0.2),
        (Front, 1.1),
        (Front, 0.7),
        (Blend, 0.5),
        (AirMode, 2.),
        (Ethanol, 15.),
        (Disagree, 1.),
        (Duty, 92.),
        (Wb, 1.3),
        (Load, 1.4),
        (MafV, 0.),
    ] {
        let old = f.rows[3][s];
        f.rows[3].set(s, v);
        assert!(f.plan().is_err(), "unexpected eligibility for {s:?}={v}");
        f.rows[3].set(s, old);
    }
    f.rows[0].active_fault = true;
    assert!(f.plan().is_err());
    f.rows[0].active_fault = false;
    f.set(Wb, 1.);
    let p = f.plan().unwrap();
    f.rows.last_mut().unwrap().set(Wb, f64::NAN);
    assert!(p.guard(f.rows.last().unwrap()).is_err());
    assert!(f.plan().is_err());
    f.set(Wb, 1.);
    f.rows[1].t_us = f.rows[0].t_us;
    assert!(f.plan().is_err());
}

#[test]
fn requires_steady_hits_sign_and_low_variation() {
    let mut f = Setup::new(false);
    f.rows = observations(false, 22);
    assert!(f.plan().is_ok());
    for (signal, v) in [(Short, -4.), (Short, 0.), (Short, 8.), (MafV, 2.05)] {
        let old = f.rows[0][signal];
        f.set(signal, v);
        assert!(f.plan().is_err());
        f.set(signal, old);
    }
    for r in &mut f.rows[3..10] {
        r.set(Short, 7.);
    }
    assert!(f.plan().is_err());
    f.rows = observations(false, 60);
    for r in &mut f.rows {
        r.t_us /= 10;
    }
    assert!(f.plan().is_ok());
    f.stage = stage("boost");
    assert!(f.plan().unwrap_err().contains("Analysis only"));
}

#[test]
fn table_and_calibration_changes_fail_closed() {
    let mut f = Setup::new(false);
    f.ram.tables[0].modified = true;
    assert!(f.plan().is_err());
    f.ram.tables[0].modified = false;
    f.ram.tables[0].active = false;
    assert!(f.plan().is_err());
    f.ram.tables[0].active = true;
    f.ram.tables.push(f.ram.tables[0].clone());
    assert!(f.plan().is_err());
    f.ram.tables.pop();
    f.ram.requires_refresh = true;
    assert!(f.plan().is_err());
    f.ram.requires_refresh = false;
    let ok = f.plan().unwrap();
    let mut cells = ok.original().to_vec();
    cells[21 * 4..][..4].copy_from_slice(&41.01f32.to_be_bytes());
    f.baseline(cells);
    assert!(f.plan().unwrap_err().contains("monotonicity"));
    f.baseline(ok.revised().to_vec());
    assert!(f.plan().is_err()); // another 1% would exceed the cumulative 2%
    f.baseline(ok.original().to_vec());
    f.doc.image[0xe540c] = 3;
    assert!(f.plan().is_err());
    f.doc.image[0xe540c] = 1;
    f.rd.tables[2].scalings[0].expr = "x*2".into();
    assert!(f.plan().is_err());
    f.rd.tables[2].scalings[0].expr = "x".into();
    f.doc.image[0xd2528..][..4].copy_from_slice(&f32::NAN.to_be_bytes());
    assert!(f.plan().is_err());
}

#[test]
fn every_qualified_cell_is_included_and_transitions_do_not_count() {
    let mut f = Setup::new(false);
    f.rows = observations(false, 190);
    for (i, r) in f.rows.iter_mut().enumerate() {
        r.set(MafV, 1. + (i / 30) as f64 * 0.1);
    }
    let p = f.plan().unwrap();
    // Six fully observed cells and one short visit to a seventh.
    let cells = &p.review().cells;
    assert_eq!(cells.len(), 6);
    for (i, c) in cells.iter().enumerate() {
        assert_eq!((c.y, c.samples), (10 + i, 29));
    }
}

#[test]
fn ten_steady_hits_qualify_but_nine_over_two_seconds_do_not() {
    for sd in [false, true] {
        let mut f = Setup::new(sd);
        f.rows = observations(sd, 11);
        for (i, r) in f.rows.iter_mut().enumerate() {
            r.t_us = i as i64 * 250_000;
        }
        assert_eq!(f.plan().unwrap().review().cells[0].samples, 10);
        f.rows.pop();
        assert!(f.plan().unwrap_err().contains("10 steady hits"));
    }
}

#[test]
fn visits_minutes_apart_count_together_even_outside_the_report() {
    for sd in [false, true] {
        let mut f = Setup::new(sd);
        f.rows = observations(sd, 1500);
        for r in &mut f.rows[6..1494] {
            r.set(Rpm, 850.);
        }
        let mut session = SessionEvidence::default();
        for r in &f.rows {
            session.observe(r);
        }
        assert_eq!(f.plan().unwrap().review().cells[0].samples, 10);
        let recent = &f.rows[1494..];
        let plan = session
            .propose(recent, f.stage, &f.doc, &f.rd, &f.ram, 3)
            .unwrap();
        assert_eq!(plan.review().cells[0].samples, 10);
        for signal in [Feedback, Short, Blend] {
            let old = f.rows[50][signal];
            f.rows[50].set(
                signal,
                if signal == Feedback {
                    -1.
                } else if signal == Blend {
                    0.5
                } else {
                    f64::NAN
                },
            );
            let mut interrupted = SessionEvidence::default();
            for r in &f.rows {
                interrupted.observe(r);
            }
            assert!(
                interrupted
                    .propose(&f.rows[1494..], f.stage, &f.doc, &f.rd, &f.ram, 3)
                    .is_err()
            );
            f.rows[50].set(signal, old);
        }
    }
}

#[test]
fn serial_measurements_are_delay_matched_once_at_sensor_time() {
    let mut rows = observations(false, 6);
    for r in &mut rows {
        r.set(Mode, 10.);
        r.set(FinalBase, 0.90);
    }
    rows[1].set(FinalBase, 0.80);
    for (i, r) in rows.iter_mut().enumerate().skip(3) {
        r.set(Wb, 0.84);
        r.set(SerialLambda, 0.84);
        r.set(SerialAge, 100. * (i - 2) as f64);
    }
    let report = analyze(&rows, stage("open_loop"), Some(100));
    assert_eq!(report.open_base_error_pct.samples, 1);
    assert!((report.open_base_error_pct.mean.unwrap() - 5.).abs() < 1e-6);
    rows[3].wideband_fault = true;
    assert!(hazard(&rows[3]).unwrap().contains("wideband"));
}

#[test]
fn push_stage_profiles_cover_all_a2tb000n_push_channels_with_100hz_then_20hz() {
    use crate::dynamic_push_v2::{MAX_FAST, MAX_FAST_OLD, MAX_SLOW};

    // Build the exact A2TB000N push catalog (60 channels) plus poll-only stage channels.
    let tsv = include_str!("../push_v2_a2tb000n.tsv");
    let mut available: Vec<(String, u8)> = Vec::new();
    let mut columns: Vec<(String, String)> = Vec::new();
    for line in tsv.lines().skip(1) {
        let c: Vec<_> = line.split('\t').collect();
        let id: u8 = c[0].parse().unwrap();
        let name = c[3].to_string();
        let unit = c[4].to_string();
        available.push((name.clone(), id));
        columns.push((name, unit));
    }
    assert_eq!(available.len(), 60);

    // Poll-only channels used by built-in stages (none of these are in A2TB000N push catalog).
    let poll_only = [
        ("Intake Air Temperature", "F"),
        ("Battery Voltage", "V"),
        ("Vehicle Speed", "mph"),
        ("Mass Airflow Sensor Voltage", "V"),
        ("Mass Airflow", "g/s"),
        ("CL/OL Fueling*", "status"),
        ("Ignition Total Timing", "degrees"),
        ("Injector Duty Cycle", "%"),
        ("Primary Wastegate Duty Cycle", "%"),
        ("Final Fueling Base (4-byte)*", "lambda"),
        ("MerpMod SD Mode Switch", "rawdata"),
        ("MerpMod Map Blending Ratio", "rawdata"),
        ("Intake VVT Advance Angle Left", "degrees"),
        ("Intake VVT Advance Angle Right", "degrees"),
        ("WB Measured", "lambda"),
        ("WB Aligned Target", "lambda"),
        ("WB Disagreement", "flag"),
    ];
    for (name, unit) in poll_only {
        assert!(
            !available.iter().any(|(n, _)| n == name),
            "{name} unexpectedly exists in A2TB000N push catalog"
        );
        columns.push((name.into(), unit.into()));
    }

    for (with_wb, max_fast) in [
        (false, MAX_FAST_OLD),
        (true, MAX_FAST_OLD),
        (false, MAX_FAST),
        (true, MAX_FAST),
    ] {
        for mut poll_profile in profiles(&columns) {
            let stage = Stage::by_key(poll_profile.stage).unwrap();
            let push_name = stage.push_name();
            assert_eq!(Stage::push_named(&push_name).unwrap().key, stage.key);
            assert_eq!(Stage::builtin(&push_name).unwrap().key, stage.key);
            assert_eq!(Stage::builtin(stage.name).unwrap().key, stage.key);
            assert!(Stage::named(&push_name).is_none());

            if with_wb {
                poll_profile.params.push("Merpmod Wideband".into());
            }
            let (push_profile, rates) = poll_profile.clone().into_push(&available, max_fast);
            assert_eq!(push_profile.name, push_name);

            // Every pushable A2TB000N param in the profile MUST be pushed;
            // only channels not in the A2TB000N push catalog may be polled.
            for param in &push_profile.params {
                let is_pushable = available.iter().any(|(a, _)| a == param);
                assert_eq!(
                    rates.contains_key(param),
                    is_pushable,
                    "stage {}: param '{param}' pushable={is_pushable} but in rates={}",
                    stage.key,
                    rates.contains_key(param)
                );
            }

            // Exactly min(pushable, max_fast) at 100 Hz; the rest at 20 Hz; within transport caps.
            let fast = rates.values().filter(|&&hz| hz == 100).count();
            let slow = rates.values().filter(|&&hz| hz == 20).count();
            assert_eq!(fast + slow, rates.len());
            assert_eq!(fast, rates.len().min(max_fast as usize));
            assert!(slow <= MAX_SLOW as usize);

            // Core fast signals are always 100 Hz.
            for core_fast in [
                "Engine Speed",
                "Engine Load (4-Byte)*",
                "Throttle Plate Opening Angle (4-byte)*",
                "Feedback Knock Correction (4-byte)*",
            ] {
                assert_eq!(
                    rates.get(core_fast).copied(),
                    Some(100),
                    "stage {}: {core_fast} must be 100 Hz",
                    stage.key
                );
            }
            if with_wb {
                assert_eq!(
                    rates.get("Merpmod Wideband").copied(),
                    Some(100),
                    "stage {}: wideband must be 100 Hz",
                    stage.key
                );
            }
            // When more channels are pushable than fit at 100 Hz, slow state like Coolant Temperature drops to 20 Hz.
            if rates.len() > max_fast as usize {
                assert_eq!(
                    rates.get("Coolant Temperature").copied(),
                    Some(20),
                    "stage {}: Coolant Temperature should be 20 Hz when not all fit at 100 Hz",
                    stage.key
                );
            }
            // Open loop adds the pushed duty and keeps the factory one: the
            // duty limit check reads only that channel, which is in percent.
            if stage.key == "open_loop" {
                assert!(
                    push_profile
                        .params
                        .iter()
                        .any(|n| n == "Injector Duty Cycle")
                );
                assert_eq!(rates.get("Merpmod Injector Duty Cycle").copied(), Some(100));
            }
            // Verify prioritizes Knock Sum* at 100 Hz even with wideband active.
            if stage.key == "verify" {
                assert_eq!(rates.get("Knock Sum*").copied(), Some(100));
            }
        }
    }
}
