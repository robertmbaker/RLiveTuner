//! Offline comparisons only. Inputs agree by normalized channel name and declared
//! unit; no magnitude-based unit inference or implicit unit conversion.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::{
    markers::LogMarker,
    worker::{LogData, read_log_csv},
};
use serde::{Deserialize, Serialize};

#[path = "log_metrics.rs"]
mod metrics;
pub use metrics::*;

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Lane {
    pub name: String,
    pub unit: Option<String>,
}

impl Lane {
    pub fn from_header(raw: &str) -> Self {
        let raw = raw.trim();
        let tag = |open, close| raw.strip_suffix(close)?.rsplit_once(open);
        let (name, unit) = tag('[', ']')
            .filter(|(name, unit)| !name.trim().is_empty() && !unit.trim().is_empty())
            .or_else(|| {
                tag('(', ')').filter(|(name, unit)| {
                    !name.trim().is_empty() && canonical_unit(unit).is_some()
                })
            })
            .map_or((raw, None), |(name, unit)| {
                (
                    name,
                    Some(canonical_unit(unit).unwrap_or_else(|| unit.trim().to_owned())),
                )
            });
        let name = name.replace('_', " ");
        Self {
            name: name
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
            unit,
        }
    }

    pub fn label(&self) -> String {
        self.unit.as_ref().map_or_else(
            || format!("{} [unit unknown]", self.name),
            |u| format!("{} [{u}]", self.name),
        )
    }
}

fn canonical_unit(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // Preserve the case of potentially meaningful SI prefixes.
    if matches!(raw, "MPa" | "mPa" | "MV" | "mV" | "MA" | "mA" | "MW" | "mW") {
        return Some(raw.to_owned());
    }
    let unit = raw.replace('_', " ").to_lowercase();
    known_legacy_unit(&unit).then_some(unit)
}

fn known_legacy_unit(unit: &str) -> bool {
    matches!(
        unit,
        "rpm"
            | "%"
            | "psi"
            | "bar"
            | "kpa"
            | "mbar"
            | "mmhg"
            | "inhg"
            | "psi relative"
            | "bar relative"
            | "kpa relative"
            | "mbar relative"
            | "mmhg relative"
            | "inhg relative"
            | "psi absolute"
            | "bar absolute"
            | "kpa absolute"
            | "psiabsolute"
            | "barabsolute"
            | "afr"
            | "lambda"
            | "v"
            | "a"
            | "f"
            | "c"
            | "°f"
            | "°c"
            | "mph"
            | "km/h"
            | "kph"
            | "g/s"
            | "g/rev"
            | "ms"
            | "s"
            | "count"
            | "counts"
            | "misfire count"
            | "raw"
            | "gear"
            | "bool"
            | "switch"
            | "degrees"
            | "deg"
            | "°"
            | "air/fuel"
            | "g/kg"
            | "mg/stroke"
    )
}

/// Header tag for newly recorded CSVs; old and OpenPort files still parse unchanged.
pub fn tagged_header(name: &str, unit: &str) -> String {
    let unit = unit.trim();
    if unit.is_empty() {
        return name.to_owned();
    }
    format!(
        "{name} [{}]",
        unit.replace([',', '\r', '\n', '[', ']'], "_")
    )
}

pub struct Recording {
    pub path: std::path::PathBuf,
    pub times_ms: Vec<f64>,
    pub markers: Vec<LogMarker>,
    channels: BTreeMap<Lane, Vec<f64>>,
    pub ambiguous: BTreeSet<Lane>,
}

impl Recording {
    pub fn read(path: &Path) -> Result<Self, String> {
        let data = read_log_csv(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::new(data).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn new(data: LogData) -> Result<Self, String> {
        let t = &data.times_ms;
        if t.is_empty() || t.iter().any(|t| !t.is_finite()) || t.windows(2).any(|p| p[1] < p[0]) {
            return Err("comparison requires finite, nondecreasing timestamps".into());
        }
        if data.columns.len() != data.names.len() || data.columns.iter().any(|c| c.len() != t.len())
        {
            return Err("column length does not match timestamps".into());
        }
        // Recording precision can produce duplicate timestamps. Push rows carry
        // only a few channels each, so every channel keeps its own last value.
        let rows: Vec<_> = (0..t.len())
            .filter(|&i| t.get(i + 1) != Some(&t[i]))
            .collect();
        if rows.iter().any(|&i| !(t[i] - t[0]).is_finite()) {
            return Err("elapsed timestamp overflow".into());
        }
        let keep_all_rows = rows.len() == t.len();
        let mut channels = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for (name, values) in data.names.iter().zip(data.columns) {
            let lane = Lane::from_header(name);
            if lane.name.is_empty() || ambiguous.contains(&lane) {
                continue;
            }
            if channels.contains_key(&lane) {
                channels.remove(&lane);
                ambiguous.insert(lane);
            } else {
                let values = if keep_all_rows {
                    values
                } else {
                    let mut first = 0;
                    rows.iter()
                        .map(|&last| {
                            let same = &values[std::mem::replace(&mut first, last + 1)..=last];
                            same.iter()
                                .rev()
                                .copied()
                                .find(|v| v.is_finite())
                                .unwrap_or(f64::NAN)
                        })
                        .collect()
                };
                channels.insert(lane, values);
            }
        }
        // Session CSVs include the full parameter layout; unrecorded columns
        // consist entirely of missing cells and should not offer empty lanes.
        channels.retain(|_, values| values.iter().any(|v| v.is_finite()));
        let base = data.markers.iter().map(|m| m.time_ms).fold(t[0], f64::min);
        Ok(Self {
            path: data.path,
            times_ms: rows.iter().map(|&i| t[i] - base).collect(),
            markers: data
                .markers
                .into_iter()
                .map(|m| LogMarker {
                    time_ms: m.time_ms - base,
                    label: m.label,
                })
                .collect(),
            channels,
            ambiguous,
        })
    }

    pub fn lanes(&self) -> impl Iterator<Item = &Lane> {
        self.channels.keys()
    }

    pub fn values(&self, lane: &Lane) -> Option<&[f64]> {
        self.channels.get(lane).map(Vec::as_slice)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Align {
    /// Positive offsets move B later on A's elapsed-time axis.
    pub b_offset_ms: f64,
    pub max_gap_ms: f64,
    pub assume_same_untagged_units: bool,
}

impl Default for Align {
    fn default() -> Self {
        Self {
            b_offset_ms: 0.,
            max_gap_ms: 250.,
            assume_same_untagged_units: false,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Stats {
    pub count: usize,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
}

fn stats(values: impl Iterator<Item = f64>) -> Stats {
    let mut out = Stats::default();
    for v in values.filter(|v| v.is_finite()) {
        out.push(v);
    }
    out
}

impl Stats {
    fn push(&mut self, v: f64) {
        self.count += 1;
        let n = self.count as f64;
        self.mean = finite(self.mean.unwrap_or(0.) * ((n - 1.) / n) + v / n);
        self.min = Some(self.min.map_or(v, |prev| prev.min(v)));
        self.max = Some(self.max.map_or(v, |prev| prev.max(v)));
    }
}

#[derive(Debug, Serialize)]
pub struct Delta {
    pub lane: Lane,
    pub stats: Stats,
    /// One value per A timestamp, with explicit absence (no extrapolation).
    #[serde(skip)]
    pub values: Vec<Option<f64>>,
    /// Whether a point connects to the last point before it that has a value.
    #[serde(skip)]
    pub join_previous: Vec<bool>,
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub deltas: Vec<Delta>,
    pub unavailable: Vec<(Lane, &'static str)>,
    pub overlap_ms: Option<[f64; 2]>,
    pub mean_afr_delta: Option<f64>,
    pub afr_samples: usize,
    pub afr_lane: Option<Lane>,
}

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

fn afr(l: &Lane) -> bool {
    matches!(l.unit.as_deref(), Some("afr" | "air/fuel"))
        && (matches!(l.name.as_str(), "afr" | "wideband")
            || l.name.starts_with("wideband afr")
            || l.name == "a/f sensor #1"
            || l.name.starts_with("a/f sensor #1 ("))
}

// Mathematically identical elapsed times can differ after CSV float
// parsing/rebasing or applying the user-entered offset. This is far below
// the recorder's 1ms sample timestamp resolution.
const EPS_MS: f64 = 0.000_5;

/// Whether each value connects to the channel's previous value. Rows without
/// this channel (Push rows, markers) do not break a line; time gaps do.
pub fn joined(times_ms: &[f64], values: &[f64], max_gap_ms: f64) -> Vec<bool> {
    let mut previous = None;
    times_ms
        .iter()
        .zip(values)
        .map(|(&t, v)| {
            v.is_finite()
                && previous
                    .replace(t)
                    .is_some_and(|last| t - last <= max_gap_ms + EPS_MS)
        })
        .collect()
}

/// B is linearly interpolated only between its channel's neighboring values within
/// the gap limit. Stateful/discrete lanes use exact timestamp matches only.
pub fn compare(
    a: &Recording,
    b: &Recording,
    align: Align,
    requested: Option<&BTreeSet<Lane>>,
) -> Comparison {
    compare_impl(a, b, align, requested, true)
}

/// Same full-resolution statistics as [`compare`], without retaining point arrays.
pub fn compare_stats(
    a: &Recording,
    b: &Recording,
    align: Align,
    requested: Option<&BTreeSet<Lane>>,
) -> Comparison {
    compare_impl(a, b, align, requested, false)
}

fn compare_impl(
    a: &Recording,
    b: &Recording,
    align: Align,
    requested: Option<&BTreeSet<Lane>>,
    retain_points: bool,
) -> Comparison {
    let lo = 0.0_f64.max(b.times_ms[0] + align.b_offset_ms);
    let hi =
        a.times_ms[a.times_ms.len() - 1].min(b.times_ms[b.times_ms.len() - 1] + align.b_offset_ms);
    let lanes: BTreeSet<_> = a
        .lanes()
        .chain(b.lanes())
        .chain(&a.ambiguous)
        .chain(&b.ambiguous)
        .cloned()
        .collect();
    let mut out = Comparison {
        overlap_ms: (align.b_offset_ms.is_finite() && lo <= hi).then_some([lo, hi]),
        deltas: Vec::new(),
        unavailable: Vec::new(),
        mean_afr_delta: None,
        afr_samples: 0,
        afr_lane: None,
    };
    // Compute the AFR report even if the caller requests a different plotted subset.
    for lane in &lanes {
        let selected = requested.is_none_or(|r| r.contains(lane));
        let report_afr = out.afr_samples == 0 && afr(lane);
        if !selected && !report_afr {
            continue;
        }
        let why = if a.ambiguous.contains(lane) || b.ambiguous.contains(lane) {
            Some("duplicate channel")
        } else if a.values(lane).is_none() || b.values(lane).is_none() {
            Some("missing channel or different units")
        } else if lane.unit.is_none() && !align.assume_same_untagged_units {
            Some("units undeclared")
        } else {
            None
        };
        if let Some(why) = why {
            if selected {
                out.unavailable.push((lane.clone(), why));
            }
            continue;
        }
        let (av, bv) = (a.values(lane).unwrap(), b.values(lane).unwrap());
        let discrete = lane.name.contains("knock sum")
            || lane.name.starts_with("knocksum")
            || lane.name.starts_with("knock sensor")
            || lane.name.ends_with(" switch")
            || matches!(
                lane.unit.as_deref(),
                Some("count" | "counts" | "misfire count" | "raw" | "bool" | "switch" | "gear")
            )
            || matches!(lane.name.as_str(), "knock" | "gear" | "gear commanded");
        // Only B's own observations of this channel: other rows carry no news.
        let (bt, bv): (Vec<f64>, Vec<f64>) = b
            .times_ms
            .iter()
            .zip(bv)
            .filter(|(_, v)| v.is_finite())
            .map(|(t, v)| (t + align.b_offset_ms, *v))
            .unzip();
        let mut runs = vec![0; bv.len()];
        for i in 1..bv.len() {
            runs[i] = runs[i - 1] + usize::from(bt[i] - bt[i - 1] > align.max_gap_ms + EPS_MS);
        }
        let mut j = 0;
        let keep = selected && retain_points;
        let mut values = Vec::with_capacity(if keep { av.len() } else { 0 });
        let mut join_previous = Vec::with_capacity(values.capacity());
        let mut stats = Stats::default();
        let a_joins = if keep {
            joined(&a.times_ms, av, align.max_gap_ms)
        } else {
            Vec::new()
        };
        let mut previous = None;
        for (i, (&t, &v)) in a.times_ms.iter().zip(av).enumerate() {
            if !v.is_finite() {
                if keep {
                    values.push(None);
                    join_previous.push(false);
                }
                continue;
            }
            while j < bt.len() && bt[j] < t - EPS_MS {
                j += 1;
            }
            let sample = if j >= bt.len() || !align.b_offset_ms.is_finite() {
                None
            } else if (bt[j] - t).abs() <= EPS_MS {
                finite(bv[j])
            } else if !discrete && j > 0 && runs[j - 1] == runs[j] && bt[j] > bt[j - 1] {
                let f = (t - bt[j - 1]) / (bt[j] - bt[j - 1]);
                finite(bv[j - 1] * (1. - f) + bv[j] * f)
            } else {
                None
            };
            let delta = sample.and_then(|s| finite(v - s));
            if let Some(v) = delta {
                stats.push(v);
            }
            if keep {
                let run = delta.map(|_| runs[j]);
                join_previous.push(!discrete && run.is_some() && run == previous && a_joins[i]);
                values.push(delta);
                previous = run;
            }
        }
        if report_afr {
            out.afr_lane = Some(lane.clone());
            out.mean_afr_delta = stats.mean;
            out.afr_samples = stats.count;
        }
        if selected {
            out.deltas.push(Delta {
                lane: lane.clone(),
                stats,
                values,
                join_previous,
            });
        }
    }
    out
}
