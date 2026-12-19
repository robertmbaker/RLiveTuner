use std::{collections::BTreeSet, path::Path};

use rt_comms::log_compare::{
    Align, Lane, Recording, compare, compare_stats, joined, session_report,
};
use serde_json::{Value, json};

fn number(input: &Value, key: &str, default: f64, min: f64, max: f64) -> Result<f64, String> {
    if let Some(raw) = input.get(key) {
        raw.as_f64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{key} must be between {min} and {max}"))
    } else {
        Ok(default)
    }
}

fn read(input: &Value, key: &str) -> Result<Recording, String> {
    let path = input
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{key} required"))?;
    Recording::read(Path::new(path))
}

/// The checked arguments of `compare_csv_logs`.
struct Options<'a> {
    b_offset_s: f64,
    max_gap_s: f64,
    /// Aligned time range of the returned points.
    start_s: f64,
    end_s: f64,
    /// Most points per trace; 0 returns statistics only.
    max_points: usize,
    assume_same_untagged_units: bool,
    /// Further logs to return traces of.
    overlays: &'a [Value],
    /// Channels to compare; None means every one.
    channels: Option<Vec<Lane>>,
}

impl<'a> Options<'a> {
    fn parse(args: &'a Value) -> Result<Self, String> {
        let b_offset_s = number(args, "b_offset_s", 0., -86400., 86400.)?;
        let max_gap_s = number(args, "max_gap_s", 0.25, 0.001, 60.)?;
        let start_s = number(args, "start_s", -f64::MAX, -f64::MAX, f64::MAX)?;
        let end_s = number(args, "end_s", f64::MAX, -f64::MAX, f64::MAX)?;
        if start_s > end_s {
            return Err("start_s must not exceed end_s".into());
        }
        let max_points = match args.get("max_points") {
            None => 0,
            Some(v) => {
                v.as_u64()
                    .filter(|v| *v <= 1000)
                    .ok_or("max_points must be an integer from 0 to 1000")? as usize
            }
        };
        let assume_same_untagged_units = match args.get("assume_same_untagged_units") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or("assume_same_untagged_units must be a boolean")?,
        };
        let overlays = match args.get("overlays") {
            None => &[],
            Some(v) => v
                .as_array()
                .filter(|a| a.len() <= 6)
                .ok_or("overlays must be an array of up to 6 files")?
                .as_slice(),
        };
        let channels = args
            .get("channels")
            .map(|v| {
                v.as_array()
                    .ok_or("channels must be an array of names")?
                    .iter()
                    .map(|s| s.as_str().ok_or("channel must be a string"))
                    .map(|s| s.map(|s| Lane::from_header(s.trim())))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        Ok(Self {
            b_offset_s,
            max_gap_s,
            start_s,
            end_s,
            max_points,
            assume_same_untagged_units,
            overlays,
            channels,
        })
    }

    fn align(&self) -> Align {
        Align {
            b_offset_ms: self.b_offset_s * 1000.,
            max_gap_ms: self.max_gap_s * 1000.,
            assume_same_untagged_units: self.assume_same_untagged_units,
        }
    }

    fn wants(&self, l: &Lane) -> bool {
        self.channels.as_ref().is_none_or(|names| {
            names.iter().any(|n| {
                n.name == l.name
                    && (n.unit.is_none()
                        || n == l
                        || (l.unit.is_none() && n.unit.as_deref() == Some("unit unknown")))
            })
        })
    }
}

/// A trace to take points from, with its time shift in seconds.
struct Trace<'a> {
    times_ms: &'a [f64],
    offset_s: f64,
    value: &'a dyn Fn(usize) -> Option<f64>,
    /// Whether a row connects to the one before it.
    joins: &'a dyn Fn(usize) -> bool,
}

impl Trace<'_> {
    /// Up to `cap` evenly spread points in the requested time range, each as
    /// [aligned seconds, value, connect to previous point].
    fn sample(&self, opts: &Options, cap: usize) -> Vec<Value> {
        let mut out = Vec::new();
        if cap == 0 {
            return out;
        }
        let time = |ms: f64| ms / 1000. + self.offset_s;
        let first = self.times_ms.partition_point(|&ms| time(ms) < opts.start_s);
        let stop = self.times_ms.partition_point(|&ms| time(ms) <= opts.end_s);
        // A Push row holds only a few channels: sample the rows with this one.
        let rows: Vec<_> = (first..stop)
            .filter(|&i| (self.value)(i).is_some())
            .collect();
        if rows.is_empty() {
            return out;
        }
        let count = rows.len().min(cap);
        let mut prev = None;
        for k in 0..count {
            let n = k * (rows.len() - 1) / count.saturating_sub(1).max(1);
            let link = prev.is_some_and(|last| rows[last + 1..=n].iter().all(|&i| (self.joins)(i)));
            out.push(json!([
                time(self.times_ms[rows[n]]),
                (self.value)(rows[n]),
                link
            ]));
            prev = Some(n);
        }
        out
    }
}

/// One log's own traces and markers.
fn overlay(log: &Recording, offset_s: f64, opts: &Options, cap: usize) -> Value {
    let traces: Vec<_> = log
        .lanes()
        .filter(|l| opts.wants(l))
        .map(|lane| {
            let v = log.values(lane).unwrap();
            let joins = joined(&log.times_ms, v, opts.align().max_gap_ms);
            let trace = Trace {
                times_ms: &log.times_ms,
                offset_s,
                value: &|i| v[i].is_finite().then_some(v[i]),
                joins: &|i| joins[i],
            };
            json!({"lane": lane, "points": trace.sample(opts, cap)})
        })
        .collect();
    let markers: Vec<_> = log
        .markers
        .iter()
        .filter_map(|m| {
            let time_s = m.time_ms / 1000.0 + offset_s;
            (opts.start_s..=opts.end_s)
                .contains(&time_s)
                .then(|| json!({"time_s": time_s, "label": m.label}))
        })
        .collect();
    json!({
        "path": log.path, "offset_s": offset_s, "samples": log.times_ms.len(),
        "ambiguous": log.ambiguous, "traces": traces, "markers": markers,
    })
}

pub(crate) fn compare_csv_logs(args: &Value) -> Result<Value, String> {
    let opts = Options::parse(args)?;
    let mut logs = vec![
        (read(args, "path_a")?, 0.),
        (read(args, "path_b")?, opts.b_offset_s),
    ];
    for item in opts.overlays {
        logs.push((
            read(item, "path")?,
            number(item, "offset_s", 0., -86400., 86400.)?,
        ));
    }
    let (a, b) = (&logs[0].0, &logs[1].0);
    let requested: BTreeSet<_> = a
        .lanes()
        .chain(b.lanes())
        .chain(&a.ambiguous)
        .chain(&b.ambiguous)
        .filter(|l| opts.wants(l))
        .cloned()
        .collect();
    let cfg = opts.align();
    let comparison = if opts.max_points == 0 {
        compare_stats(a, b, cfg, Some(&requested))
    } else {
        compare(a, b, cfg, Some(&requested))
    };
    let session = session_report(a, b, cfg);
    // Bound the whole result's trace volume as well as each individual series.
    let traces = comparison.deltas.len()
        + logs
            .iter()
            .map(|(log, _)| log.lanes().filter(|l| opts.wants(l)).count())
            .sum::<usize>();
    let cap = opts.max_points.min(24_000 / traces.max(1));
    let deltas: Vec<_> = comparison
        .deltas
        .iter()
        .map(|d| {
            let trace = Trace {
                times_ms: &a.times_ms,
                offset_s: 0.,
                value: &|i| d.values[i],
                joins: &|i| d.join_previous[i],
            };
            json!({"lane": d.lane, "stats": d.stats, "points": trace.sample(&opts, cap)})
        })
        .collect();
    let overlays: Vec<_> = logs
        .iter()
        .map(|(log, offset_s)| overlay(log, *offset_s, &opts, cap))
        .collect();
    Ok(json!({
        "direction": "A - B",
        "b_offset_s": opts.b_offset_s,
        "max_gap_s": opts.max_gap_s,
        "assume_same_untagged_units": opts.assume_same_untagged_units,
        "overlap_ms": comparison.overlap_ms,
        "mean_afr_delta": comparison.mean_afr_delta,
        "afr_lane": comparison.afr_lane,
        "afr_samples": comparison.afr_samples,
        "deltas": deltas,
        "unavailable": comparison.unavailable,
        "overlays": overlays,
        "session": session,
        "note": "Point tuples are [aligned seconds, value, connect to previous point]. Statistics use all valid A samples; point windows only limit returned traces. Whole-session peak/knock metrics use observed data; pulls are heuristic and paired by ordinal, not confirmed matches. Untagged overlays are not unit-verified."
    }))
}
