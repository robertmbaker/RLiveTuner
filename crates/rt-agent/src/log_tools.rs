use std::{collections::BTreeSet, path::Path};

use rt_comms::log_compare::{Align, Recording, compare, compare_stats, joined, session_report};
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

pub(crate) fn compare_csv_logs(args: &Value) -> Result<Value, String> {
    let b_offset_s = number(args, "b_offset_s", 0., -86400., 86400.)?;
    let max_gap_s = number(args, "max_gap_s", 0.25, 0.001, 60.)?;
    let start_s = number(args, "start_s", -f64::MAX, -f64::MAX, f64::MAX)?;
    let end_s = number(args, "end_s", f64::MAX, -f64::MAX, f64::MAX)?;
    if start_s > end_s {
        return Err("start_s must not exceed end_s".into());
    }
    let max_points = match args.get("max_points") {
        None => 0,
        Some(v) => v
            .as_u64()
            .filter(|v| *v <= 1000)
            .ok_or("max_points must be an integer from 0 to 1000")? as usize,
    };
    let assume = match args.get("assume_same_untagged_units") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or("assume_same_untagged_units must be a boolean")?,
    };
    let extra = args
        .get("overlays")
        .map(|v| {
            v.as_array()
                .filter(|a| a.len() <= 6)
                .ok_or("overlays must be an array of up to 6 files")
        })
        .transpose()?;
    let names = args
        .get("channels")
        .map(|v| {
            v.as_array()
                .ok_or("channels must be an array of names")?
                .iter()
                .map(|s| s.as_str().map(str::trim).ok_or("channel must be a string"))
                .collect::<Result<BTreeSet<_>, _>>()
        })
        .transpose()?;
    let mut logs = vec![
        (read(args, "path_a")?, 0.),
        (read(args, "path_b")?, b_offset_s),
    ];
    for item in extra.into_iter().flatten() {
        logs.push((
            read(item, "path")?,
            number(item, "offset_s", 0., -86400., 86400.)?,
        ));
    }
    let requested_names: Option<Vec<_>> = names.as_ref().map(|names| {
        names
            .iter()
            .map(|s| rt_comms::log_compare::Lane::from_header(s))
            .collect()
    });
    let matches = |l: &rt_comms::log_compare::Lane| {
        requested_names.as_ref().is_none_or(|names| {
            names.iter().any(|n| {
                n.name == l.name
                    && (n.unit.is_none()
                        || n == l
                        || (l.unit.is_none() && n.unit.as_deref() == Some("unit unknown")))
            })
        })
    };
    let (a, b) = (&logs[0].0, &logs[1].0);
    let requested: BTreeSet<_> = a
        .lanes()
        .chain(b.lanes())
        .chain(&a.ambiguous)
        .chain(&b.ambiguous)
        .filter(|l| matches(l))
        .cloned()
        .collect();
    let cfg = Align {
        b_offset_ms: b_offset_s * 1000.,
        max_gap_ms: max_gap_s * 1000.,
        assume_same_untagged_units: assume,
    };
    let comparison = if max_points == 0 {
        compare_stats(a, b, cfg, Some(&requested))
    } else {
        compare(a, b, cfg, Some(&requested))
    };
    let session = session_report(a, b, cfg);
    // Bound the whole result's trace volume as well as each individual series.
    let traces = comparison.deltas.len()
        + logs
            .iter()
            .map(|(log, _)| log.lanes().filter(|l| matches(l)).count())
            .sum::<usize>();
    let points_cap = max_points.min(24_000 / traces.max(1));
    let sample = |times: &[f64],
                  offset: f64,
                  value: &dyn Fn(usize) -> Option<f64>,
                  joins: &dyn Fn(usize) -> bool| {
        let mut out = Vec::new();
        if points_cap == 0 {
            return out;
        }
        let time = |i: usize| times[i] / 1000. + offset;
        let first = times.partition_point(|&ms| ms / 1000. + offset < start_s);
        let stop = times.partition_point(|&ms| ms / 1000. + offset <= end_s);
        // A Push row holds only a few channels: sample the rows with this one.
        let rows: Vec<_> = (first..stop).filter(|&i| value(i).is_some()).collect();
        if rows.is_empty() {
            return out;
        }
        let count = rows.len().min(points_cap);
        let mut prev = None;
        for k in 0..count {
            let n = k * (rows.len() - 1) / count.saturating_sub(1).max(1);
            let link = prev.is_some_and(|last| rows[last + 1..=n].iter().all(|&i| joins(i)));
            out.push(json!([time(rows[n]), value(rows[n]), link]));
            prev = Some(n);
        }
        out
    };
    let deltas: Vec<_> = comparison
        .deltas
        .iter()
        .map(|d| {
            json!({
                "lane": d.lane, "stats": d.stats,
                "points": sample(&a.times_ms, 0., &|i| d.values[i], &|i| d.join_previous[i]),
            })
        })
        .collect();
    let overlays: Vec<_> = logs.iter().map(|(log, offset)| {
        let traces: Vec<_> = log.lanes().filter(|l| matches(l)).map(|lane| {
            let v = log.values(lane).unwrap();
            let joins = joined(&log.times_ms, v, cfg.max_gap_ms);
            json!({"lane": lane, "points": sample(&log.times_ms, *offset,
                &|i| v[i].is_finite().then_some(v[i]),
                &|i| joins[i])})
        }).collect();
        let markers: Vec<_> = log.markers.iter().filter_map(|m| {
            let time_s = m.time_ms / 1000.0 + offset;
            (start_s..=end_s).contains(&time_s).then(|| json!({"time_s": time_s, "label": m.label}))
        }).collect();
        json!({"path": log.path, "offset_s": offset, "samples": log.times_ms.len(), "ambiguous": log.ambiguous, "traces": traces, "markers": markers})
    }).collect();
    Ok(json!({
        "direction": "A - B", "b_offset_s": b_offset_s, "max_gap_s": max_gap_s,
        "assume_same_untagged_units": assume, "overlap_ms": comparison.overlap_ms,
        "mean_afr_delta": comparison.mean_afr_delta, "afr_lane": comparison.afr_lane, "afr_samples": comparison.afr_samples,
        "deltas": deltas, "unavailable": comparison.unavailable, "overlays": overlays, "session": session,
        "note": "Point tuples are [aligned seconds, value, connect to previous point]. Statistics use all valid A samples; point windows only limit returned traces. Whole-session peak/knock metrics use observed data; pulls are heuristic and paired by ordinal, not confirmed matches. Untagged overlays are not unit-verified."
    }))
}
