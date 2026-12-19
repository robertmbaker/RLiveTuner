use super::{Align, Lane, Recording, afr, finite, stats};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Metric {
    pub lane: Lane,
    pub value: f64,
    pub observations: usize,
}

#[derive(Debug, Serialize)]
pub struct Pull {
    pub start_ms: f64,
    pub end_ms: f64,
    pub start_rpm: f64,
    pub end_rpm: f64,
    pub peak_boost: Option<Metric>,
    pub mean_afr: Option<Metric>,
    pub knock_hits: Option<Metric>,
}

#[derive(Debug, Serialize)]
pub struct SessionMetrics {
    pub peak_boost: Option<Metric>,
    pub mean_afr: Option<Metric>,
    pub knock_hits: Option<Metric>,
    pub pull_channels_available: bool,
    pub pulls: Vec<Pull>,
}

#[derive(Debug, Serialize)]
pub struct PullDelta {
    pub ordinal: usize,
    pub duration_delta_ms: f64,
    pub rpm_gain_delta: f64,
    pub peak_boost_delta: Option<f64>,
    pub mean_afr_delta: Option<f64>,
    pub knock_hits_delta: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct SessionReport {
    pub a: SessionMetrics,
    pub b: SessionMetrics,
    pub peak_boost_delta: Option<f64>,
    pub knock_hits_delta: Option<f64>,
    pub paired_pulls: Vec<PullDelta>,
}

fn boost(l: &Lane) -> bool {
    l.unit.as_deref().is_some_and(|u| {
        matches!(
            u.strip_suffix(" relative").unwrap_or(u),
            "psi" | "bar" | "kpa" | "mbar" | "mmhg" | "inhg"
        )
    }) && (matches!(
        l.name.as_str(),
        "boost" | "relative boost" | "manifold relative pressure" | "maprel avg"
    ) || l.name.starts_with("manifold relative pressure ("))
}

fn knock(l: &Lane) -> bool {
    (knock_counter(l) && matches!(l.unit.as_deref(), None | Some("count" | "counts" | "raw")))
        || ((matches!(
            l.name.as_str(),
            "knock sensor" | "knock sensor 1" | "knock sensor 2"
        ) || (l.name == "knock" && l.unit.as_deref() == Some("raw")))
            && matches!(l.unit.as_deref(), None | Some("raw")))
}

fn knock_counter(l: &Lane) -> bool {
    matches!(l.name.trim_end_matches('*'), "knock sum" | "knocksum")
}

/// The channel's value at every row and the row it was observed in. Rows without
/// the channel hold its last value for at most `gap_ms`.
fn held(times_ms: &[f64], values: &[f64], gap_ms: f64) -> (Vec<f64>, Vec<usize>) {
    let mut last = 0;
    (0..values.len())
        .map(|i| {
            if values[i].is_finite() {
                last = i;
            }
            let fresh = times_ms[i] - times_ms[last] <= gap_ms;
            (if fresh { values[last] } else { f64::NAN }, last)
        })
        .unzip()
}

fn session_metrics(log: &Recording, peer: &Recording, gap_ms: f64) -> SessionMetrics {
    let choose = |pred: fn(&Lane) -> bool| {
        let viable = || {
            log.lanes().filter(move |lane| {
                pred(lane) && log.values(lane).unwrap().iter().any(|v| v.is_finite())
            })
        };
        viable()
            .find(|lane| {
                peer.values(lane)
                    .is_some_and(|v| v.iter().any(|v| v.is_finite()))
            })
            .or_else(|| viable().next())
    };
    let boost_lane = choose(boost);
    let afr_lane = choose(afr);
    let knock_lane = choose(knock);
    let throttle = choose(|l| {
        l.unit.as_deref() == Some("%")
            && (matches!(
                l.name.as_str(),
                "throttle" | "throttle opening angle" | "tps"
            ) || l.name.starts_with("throttle plate opening angle ("))
    });
    let rpm = choose(|l| {
        l.unit.as_deref() == Some("rpm") && matches!(l.name.as_str(), "engine speed" | "rpm")
    });
    let metric = |lane: Option<&Lane>, start, end, peak| {
        let lane = lane?;
        let values: &[f64] = &log.values(lane)?[start..=end];
        let st = stats(values.iter().copied());
        Some(Metric {
            lane: lane.clone(),
            value: if peak { st.max? } else { st.mean? },
            observations: st.count,
        })
    };
    let knock_metric = |start: usize, end: usize| {
        let lane = knock_lane?;
        let v = log.values(lane)?;
        let counter = knock_counter(lane);
        let mut count = 0.;
        let mut observations = 0;
        let mut prev = None::<(usize, f64)>;
        for i in start..=end {
            if !v[i].is_finite() {
                continue; // a row without this channel
            }
            let current = finite(v[i]).filter(|x| !counter || (*x >= 0. && x.fract() == 0.));
            if let Some(s) = current {
                let last = prev
                    .filter(|(j, _)| log.times_ms[i] - log.times_ms[*j] <= gap_ms)
                    .map(|(_, v)| v);
                if counter {
                    if let Some(last) = last {
                        // Decreases are reset/wrap boundaries; invent no events there.
                        if s >= last {
                            observations += 1;
                            count += s - last;
                        }
                    }
                } else if let Some(last) = last {
                    observations += 1;
                    if s < -1. && last >= -1. {
                        count += 1.;
                    }
                }
            }
            prev = current.map(|v| (i, v));
        }
        (observations > 0 && count.is_finite()).then(|| Metric {
            lane: lane.clone(),
            value: count,
            observations,
        })
    };
    let t = &log.times_ms;
    let last = t.len() - 1;
    let mut out = SessionMetrics {
        peak_boost: metric(boost_lane, 0, last, true),
        mean_afr: metric(afr_lane, 0, last, false),
        knock_hits: knock_metric(0, last),
        pull_channels_available: throttle.is_some() && rpm.is_some(),
        pulls: Vec::new(),
    };
    if let (Some(throttle), Some(rpm)) = (throttle, rpm) {
        let (throttle, throttle_at) = held(t, log.values(throttle).unwrap(), gap_ms);
        let (rpm, rpm_at) = held(t, log.values(rpm).unwrap(), gap_ms);
        let mut start = None::<usize>;
        for i in 0..=t.len() {
            let active = i < t.len() && (80.0..=100.0).contains(&throttle[i]) && rpm[i].is_finite();
            let interrupted =
                i > 0 && i < t.len() && (t[i] - t[i - 1] > gap_ms || rpm[i] < rpm[i - 1] - 250.);
            if (!active || interrupted)
                && let Some(s) = start.take()
            {
                // a held value extends a pull only until its last observation
                let e = throttle_at[i - 1].min(rpm_at[i - 1]).max(s);
                if t[e] - t[s] >= 500. && rpm[e] - rpm[s] >= 300. {
                    out.pulls.push(Pull {
                        start_ms: t[s],
                        end_ms: t[e],
                        start_rpm: rpm[s],
                        end_rpm: rpm[e],
                        peak_boost: metric(boost_lane, s, e, true),
                        mean_afr: metric(afr_lane, s, e, false),
                        knock_hits: knock_metric(s, e),
                    });
                }
            }
            if active {
                start.get_or_insert(i);
            }
        }
    }
    out
}

/// Whole-session observations (not restricted to time overlap); pulls are
/// independent ≥80% throttle, ≥500ms, ≥300rpm-gain runs paired by ordinal.
/// These are candidate pulls, not proof that gear/load/conditions match.
pub fn session_report(a: &Recording, b: &Recording, align: Align) -> SessionReport {
    let (a, b) = (
        session_metrics(a, b, align.max_gap_ms),
        session_metrics(b, a, align.max_gap_ms),
    );
    let delta = |x: &Option<Metric>, y: &Option<Metric>| {
        let (x, y) = (x.as_ref()?, y.as_ref()?);
        (x.lane == y.lane)
            .then(|| finite(x.value - y.value))
            .flatten()
    };
    let paired_pulls = a
        .pulls
        .iter()
        .zip(&b.pulls)
        .enumerate()
        .map(|(i, (a, b))| PullDelta {
            ordinal: i + 1,
            duration_delta_ms: (a.end_ms - a.start_ms) - (b.end_ms - b.start_ms),
            rpm_gain_delta: (a.end_rpm - a.start_rpm) - (b.end_rpm - b.start_rpm),
            peak_boost_delta: delta(&a.peak_boost, &b.peak_boost),
            mean_afr_delta: delta(&a.mean_afr, &b.mean_afr),
            knock_hits_delta: delta(&a.knock_hits, &b.knock_hits),
        })
        .collect();
    SessionReport {
        peak_boost_delta: delta(&a.peak_boost, &b.peak_boost),
        knock_hits_delta: delta(&a.knock_hits, &b.knock_hits),
        a,
        b,
        paired_pulls,
    }
}
