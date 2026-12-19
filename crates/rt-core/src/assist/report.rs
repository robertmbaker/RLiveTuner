use super::{Sample, Signal::*, Stage};
use serde::Serialize;
use std::collections::BTreeMap;

pub const MAX_GAP_US: i64 = 250_000;
pub const MIN_SAMPLES: usize = 20;

#[derive(Debug, Default, Clone, Serialize)]
pub struct Range {
    pub samples: usize,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub mean: Option<f64>,
}

impl Range {
    fn add(&mut self, v: f64) {
        if !v.is_finite() {
            return;
        }
        self.samples += 1;
        self.low = Some(self.low.map_or(v, |x| x.min(v)));
        self.high = Some(self.high.map_or(v, |x| x.max(v)));
        let mean = self.mean.unwrap_or(0.);
        self.mean = Some(mean + (v - mean) / self.samples as f64);
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Report {
    pub rows: usize,
    pub seconds: f64,
    pub gaps: usize,
    pub missing: Vec<&'static str>,
    pub stable: usize,
    pub median_trim_pct: Option<f64>,
    pub feedback_deg: Range,
    pub learned_deg: Range,
    pub iam: Range,
    pub knock_rows: usize,
    pub rpm: Range,
    pub coolant_c: Range,
    pub intake_c: Range,
    pub closed_loop_rows: usize,
    pub open_loop_rows: usize,
    pub closed_lambda_error_pct: Range,
    pub open_base_error_pct: Range,
    pub wideband_lambda: Range,
    pub injector_duty_pct: Range,
    pub boost_error_psi_by_gear: BTreeMap<u8, Range>,
    pub blend_ratio: Range,
    pub ethanol_raw: Range,
    pub maf_volts: Range,
    pub ve: Range,
    pub cam_difference_deg: Range,
    pub timing_deg: Range,
    pub tip_in_pct: Range,
    pub battery_v: Range,
    pub pulse_ms: Range,
    pub latency_ms: Range,
    pub load_g_rev: Range,
    pub throttle_pct: Range,
    pub airflow_g_s: Range,
    pub boost_psi: Range,
    pub wastegate_pct: Range,
    pub turbo_integral_pct: Range,
    pub turbo_proportional_pct: Range,
    pub idle_trim_pct: Range,
    pub mixed_modes: bool,
    pub hazards: Vec<&'static str>,
    pub guidance: Vec<&'static str>,
}

pub(super) fn median(a: &mut [f64]) -> Option<f64> {
    if a.is_empty() {
        return None;
    }
    a.sort_by(f64::total_cmp);
    Some((a[(a.len() - 1) / 2] + a[a.len() / 2]) * 0.5)
}

pub fn trim(r: &Sample) -> f64 {
    r[Short] + r[Long]
}

fn duty(r: &Sample) -> f64 {
    if r.has(Duty) {
        r[Duty]
    } else {
        r[Pulse] * r[Rpm] / 1200.
    }
}

/// A single observed event is enough to veto a trial, even if it is in a
/// sparse row, outside the fitted bins or hidden by a display average.
pub fn hazard(r: &Sample) -> Option<&'static str> {
    if r.active_fault {
        return Some("Active ECU fault");
    }
    if r.wideband_fault {
        return Some("Configured wideband is stale, missing or invalid");
    }
    if r[Feedback] < 0. {
        return Some("Negative feedback knock correction");
    }
    if r[Learned] < 0. {
        return Some("Negative learned knock correction");
    }
    if r.has(Iam) && (r[Iam] - 1.).abs() > 0.0001 {
        return Some("IAM is not a verified full-scale multiplier of 1");
    }
    if r[Coolant] > 102. || r[Iat] > 55. {
        return Some("Temperature above the trial limit");
    }
    if r[Disagree] > 0. {
        return Some("Wideband sources disagree");
    }
    if r[Mode] == 14. {
        return Some("ECU reports fueling system failure");
    }
    if r[Mode] == 8. && (r[Front] > 1.08 || r[Front] < 0.92 || r[Wb] > 1.08 || r[Wb] < 0.90) {
        return Some("Closed-loop lambda outside trial limits");
    }
    if r[Mode] == 8. && trim(r).abs() > 10. {
        return Some("Combined fuel trim exceeds 10%");
    }
    if duty(r) > 90. {
        return Some("High injector duty cycle");
    }
    None
}

/// The envelope is intentionally narrower than ordinary driving. Missing
/// telemetry fails closed, including unsupported logger unit conversions.
pub fn envelope(r: &Sample, sd: bool) -> Result<(), &'static str> {
    evidence_guard(r, sd)?;
    if r[Rpm] < 1100. || r[Throttle] < 2. || r[Load] < 0.1 {
        return Err("Outside warm, low-load, non-boosted cruise");
    }
    Ok(())
}

// Normal time outside cruise (such as idle) contributes no hits but need
// not erase valid visits. Missing or unsafe observations still block review.
pub(super) fn evidence_guard(r: &Sample, sd: bool) -> Result<(), &'static str> {
    if let Some(why) = hazard(r) {
        return Err(why);
    }
    if r[Mode] != 8. {
        return Err("Requires normal closed-loop operation (status 8)");
    }
    if r[AirMode] != if sd { 3. } else { 1. } {
        return Err("Live airflow mode does not match the selected unblended calibration");
    }
    if ![
        Rpm, Coolant, Iat, Throttle, Load, Short, Long, Front, Feedback, Learned, Iam, Absolute,
        Boost, Blend,
    ]
    .into_iter()
    .all(|s| r.has(s))
        || !r.has(if sd { Ve } else { MafV })
    {
        return Err("Missing a fresh guard channel. Apply the matching profile and use Poll.");
    }
    if !(75.0..=102.).contains(&r[Coolant])
        || !(-20.0..=55.).contains(&r[Iat])
        || !(500.0..=3500.).contains(&r[Rpm])
        || !(0.0..=35.).contains(&r[Throttle])
        || !(0.0..=1.1).contains(&r[Load])
        || !(3.0..=14.7).contains(&r[Absolute])
        || !(-12.0..=0.).contains(&r[Boost])
        || !(9.0..=16.).contains(&(r[Absolute] - r[Boost]))
    {
        return Err("Outside warm, low-load, non-boosted cruise");
    }
    if !(0.92..=1.08).contains(&r[Front])
        || r[Short].abs() > 10.
        || r[Long].abs() > 10.
        || r[Feedback] != 0.
        || r[Learned] != 0.
        || !(0.0..=1.).contains(&r[Blend])
        || if sd {
            !(0.2..=1.5).contains(&r[Ve])
        } else {
            !(0.7..=3.).contains(&r[MafV])
        }
    {
        return Err("Sensor, trim, knock or blend value outside trial bounds");
    }
    Ok(())
}

/// Source guides recommend excluding rapid MAF changes. Use elapsed time,
/// never a row count, and do not bridge missing samples.
pub fn steady(a: &Sample, b: &Sample, sd: bool) -> bool {
    let dt = b.t_us.saturating_sub(a.t_us);
    if !(1..=MAX_GAP_US).contains(&dt) || a[Mode] != 8. || b[Mode] != 8. {
        return false;
    }
    let seconds = dt as f64 / 1e6;
    let rate = |s| (b[s] - a[s]).abs() / seconds;
    rate(Throttle) <= 6.
        && rate(Rpm) <= 400.
        && if sd {
            rate(Absolute) <= 1.5
        } else {
            rate(MafV) <= 0.200001
        }
}

fn lambda_error(measured: f64, target: f64) -> Option<f64> {
    ((0.5..=1.6).contains(&measured) && (0.55..=1.25).contains(&target))
        .then(|| 100. * (measured / target - 1.))
}

impl Report {
    fn observe(&mut self, r: &Sample) {
        self.feedback_deg.add(r[Feedback]);
        self.learned_deg.add(r[Learned]);
        self.iam.add(r[Iam]);
        self.knock_rows += usize::from(r[Feedback] < 0. || r[Learned] < 0.);
        self.rpm.add(r[Rpm]);
        self.coolant_c.add(r[Coolant]);
        self.intake_c.add(r[Iat]);
        self.blend_ratio.add(r[Blend]);
        self.ethanol_raw.add(r[Ethanol]);
        self.maf_volts.add(r[MafV]);
        self.ve.add(r[Ve]);
        self.timing_deg.add(r[Timing]);
        self.cam_difference_deg.add(r[CamLeft] - r[CamRight]);
        self.tip_in_pct.add(r[TipIn]);
        self.battery_v.add(r[Battery]);
        self.pulse_ms.add(r[Pulse]);
        self.latency_ms.add(r[Latency]);
        self.load_g_rev.add(r[Load]);
        self.throttle_pct.add(r[Throttle]);
        self.airflow_g_s.add(r[Airflow]);
        self.boost_psi.add(r[Boost]);
        self.wastegate_pct.add(r[Wastegate]);
        self.turbo_integral_pct.add(r[TurboI]);
        self.turbo_proportional_pct.add(r[TurboP]);
        if r[Mode] == 8.
            && (75.0..=102.).contains(&r[Coolant])
            && (500.0..=1050.).contains(&r[Rpm])
            && (0.0..=6.).contains(&r[Throttle])
        {
            self.idle_trim_pct.add(trim(r));
        }
        self.injector_duty_pct.add(duty(r));
        if let Some(h) = hazard(r)
            && !self.hazards.contains(&h)
        {
            self.hazards.push(h);
        }
        self.closed_loop_rows += usize::from(r[Mode] == 8.);
        self.open_loop_rows += usize::from(r[Mode] == 10.);
        if r[Gear].fract() == 0. && (1.0..=6.).contains(&r[Gear]) {
            let error = if r.has(BoostTarget) && r.has(Boost) {
                r[BoostTarget] - r[Boost]
            } else {
                r[BoostError]
            };
            if error.is_finite() {
                self.boost_error_psi_by_gear
                    .entry(r[Gear] as u8)
                    .or_default()
                    .add(error);
            }
        }
    }

    fn advise(&mut self, stage: &Stage) {
        self.guidance.push(stage.notes);
        if !self.hazards.is_empty() {
            self.guidance.push("Stop trials and investigate the flagged samples. Knock correction is evidence of an ECU response, not a diagnosis.");
        }
        if self.gaps > 0 {
            self.guidance
                .push("Logging has gaps. Reduce channel count and check sample cadence.");
        }
        if self.mixed_modes {
            self.guidance.push("Airflow mode changed. Separate the observations before attributing trim to MAF or VE.");
        }
        if self.median_trim_pct.is_some_and(|v| v.abs() > 2.) {
            self.guidance.push("Check intake leaks, fuel pressure and injector scale/latency before attributing trim to airflow.");
        }
        if self.open_loop_rows > 0 && self.open_base_error_pct.samples == 0 {
            self.guidance.push("No matched open-loop pair. Check calibrated wideband, final fueling base, CL/OL status and the measured transport delay.");
        }
        if self
            .boost_error_psi_by_gear
            .values()
            .any(|g| g.low.is_some_and(|v| v < -1.))
        {
            self.guidance.push("Actual boost exceeded target by over 1 psi. Investigate control, creep and transients by gear before further trials.");
        }
        if self
            .blend_ratio
            .low
            .zip(self.blend_ratio.high)
            .is_some_and(|(a, b)| b - a > 0.01)
        {
            self.guidance
                .push("Blend changed. Collect separate stable windows for each fuel state.");
        }
    }
}

/// Use WB Aligned Target only in closed loop. Final Fueling Base is a
/// pre-injector reference, never proof of a final commanded AFR.
pub fn analyze(rows: &[Sample], stage: &Stage, delay_ms: Option<u64>) -> Report {
    let mut report = Report {
        rows: rows.len(),
        ..Default::default()
    };
    let mut trims = vec![];
    let mut segment = 0;
    let mut mode = None;
    let mut last_serial = None;
    for (i, r) in rows.iter().enumerate() {
        report.observe(r);
        if r.has(AirMode) && mode.replace(r[AirMode]).is_some_and(|v| v != r[AirMode]) {
            report.mixed_modes = true;
        }
        if i > 0 {
            let previous = &rows[i - 1];
            if !(1..=MAX_GAP_US).contains(&r.t_us.saturating_sub(previous.t_us)) {
                report.gaps += 1;
                segment = i;
            }
            if previous[Mode] != r[Mode] {
                segment = i;
            }
            let sd = stage.key == "sd" || stage.key == "verify" && r[AirMode] == 3.;
            if steady(previous, r, sd)
                && (75.0..=102.).contains(&r[Coolant])
                && r[Boost] <= 0.
                && trim(r).is_finite()
                && hazard(r).is_none()
                && hazard(previous).is_none()
            {
                trims.push(trim(r));
            }
        }
        if r.wideband_fault || r[Disagree] > 0. || !r.has(Wb) {
            continue;
        }
        // Serial controllers update at their own cadence. A held reading
        // must count once and pair with the target at sensor time.
        let mut observed = r.t_us;
        if r.has(SerialAge) && r[Wb] == r[SerialLambda] {
            if !(0.0..=250.).contains(&r[SerialAge]) {
                continue;
            }
            observed = observed.saturating_sub((r[SerialAge] * 1000.).round() as i64);
            if last_serial.is_some_and(|last: i64| observed.saturating_sub(last) <= 1000) {
                continue;
            }
            last_serial = Some(observed);
        }
        report.wideband_lambda.add(r[Wb]);
        if r[Mode] == 8.
            && let Some(err) = lambda_error(r[Wb], r[Aligned])
        {
            report.closed_lambda_error_pct.add(err);
        }
        if r[Mode] == 10.
            && r.has(Wb)
            && let Some(ms) = delay_ms.filter(|ms| *ms <= 2000)
        {
            let at = observed.saturating_sub((ms * 1000) as i64);
            let history = &rows[segment..=i];
            let end = history.partition_point(|s| s.t_us <= at);
            if end > 0 {
                let target = &history[end - 1];
                if at.saturating_sub(target.t_us) <= 150_000
                    && let Some(err) = lambda_error(r[Wb], target[FinalBase])
                {
                    report.open_base_error_pct.add(err);
                }
            }
        }
    }
    if let (Some(a), Some(b)) = (rows.first(), rows.last()) {
        report.seconds = b.t_us.saturating_sub(a.t_us).max(0) as f64 / 1e6;
    }
    report.stable = trims.len();
    report.median_trim_pct = median(&mut trims);
    for s in stage.signals() {
        if s == Duty && report.injector_duty_pct.samples > 0 {
            continue;
        }
        if !rows.iter().any(|r| r.has(s)) && !report.missing.contains(&s.names()[0]) {
            report.missing.push(s.names()[0]);
        }
    }
    report.advise(stage);
    report
}
