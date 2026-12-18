//! Live logging: parameters, gauges, markers, Push v2, profiles and takes.

use std::path::Path;

use serde_json::{Value, json};

use rt_comms::worker::{WorkerCommand, read_log_csv};
use rt_core::tunestore::LogProfile;

use super::round2;
use crate::args::{req_bool, req_str};
use crate::hub::Session;

pub(super) fn parameters(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    let snap = s.worker.latest.load_full();
    let mut out = Vec::new();
    for (i, (n, u)) in s.column_list().iter().enumerate() {
        if name == "get_parameter" && args["name"].as_str().map_or(true, |q| q != n) {
            continue;
        }
        out.push(json!({"name": n, "unit": u, "value": snap.values.get(i).copied()}));
    }
    if name == "get_parameter" {
        out.first().cloned().ok_or_else(|| {
            format!(
                "no such param: {}",
                args.get("name").unwrap_or(&Value::Null)
            )
        })
    } else {
        Ok(json!(out))
    }
}

pub(super) fn read_log_window(s: &Session, args: &Value) -> Result<Value, String> {
    let st = s.worker.status.load_full();
    let secs = args["seconds"].as_f64().unwrap_or(30.0).max(1.0);
    let h = s.history.lock().unwrap();
    let want = (secs * st.target_sample_hz as f64) as usize;
    let want = want.min(h.len());
    // downsample to <= 240 rows so tool payloads stay model-sized
    let step = (want / 240).max(1);
    let mut colnames: Vec<String> = vec!["t_us".into()];
    colnames.extend(s.column_list().into_iter().map(|(n, _)| n));
    let rows: Vec<Value> = h
        .iter()
        .rev()
        .step_by(step)
        .take(240)
        .map(|f| {
            let mut row = vec![json!(f.t_micros)];
            row.extend(f.values.iter().map(|v| json!(round2(*v))));
            Value::Array(row)
        })
        .collect();
    let cutoff = s.worker.markers.now_micros() - (secs.min(120.0) * 1_000_000.0) as i64;
    let markers: Vec<_> = s
        .worker
        .markers
        .events()
        .into_iter()
        .filter(|m| m.t_micros >= cutoff)
        .collect();
    Ok(
        json!({"columns": colnames, "rows": rows, "markers": markers, "t_unit": "us since worker start"}),
    )
}

pub(super) fn set_param_enabled(s: &Session, args: &Value) -> Result<Value, String> {
    let st = s.worker.status.load_full();
    let n = req_str(args, "name")?;
    let on = req_bool(args, "enabled")?;
    if !on
        && st
            .dynamic_push_v2
            .selected
            .iter()
            .any(|(name, _)| name == n)
    {
        return Err(
            "this parameter is enabled for Push fallback; clear its Push rate first".into(),
        );
    }
    if !s.column_list().iter().any(|(c, _)| c == n) {
        return Err(format!("no such param: {n}"));
    }
    s.command(WorkerCommand::SetParamEnabled {
        name: n.into(),
        enabled: on,
    });
    Ok(json!({"name": n, "enabled": on}))
}

pub(super) fn get_marker_trigger(s: &Session, args: &Value) -> Result<Value, String> {
    let status = s.marker_status();
    let saved = args
        .get("vehicle_id")
        .map(|v| {
            let id = v.as_str().ok_or("vehicle_id must be a string")?;
            s.saved_marker_trigger(id)
        })
        .transpose()?;
    Ok(json!({"active": status, "saved": saved, "keyboard_keys": rt_core::marker::MARKER_KEYS}))
}

pub(super) fn set_marker_trigger(s: &Session, args: &Value) -> Result<Value, String> {
    let vehicle = args
        .get("vehicle_id")
        .map(|v| v.as_str().ok_or("vehicle_id must be a string"))
        .transpose()?;
    let trigger: rt_core::marker::MarkerTrigger =
        serde_json::from_value(args.get("trigger").cloned().ok_or("trigger required")?)
            .map_err(|err| format!("invalid marker trigger: {err}"))?;
    s.save_marker_trigger(vehicle, trigger.clone())?;
    Ok(json!({"trigger": trigger}))
}

pub(super) fn set_marker_test(s: &Session, args: &Value) -> Result<Value, String> {
    let on = args
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or("enabled required")?;
    s.set_marker_test(on)?;
    Ok(json!(s.marker_status()))
}

pub(super) fn add_log_marker(s: &Session, args: &Value) -> Result<Value, String> {
    let label = args
        .get("label")
        .map(|v| v.as_str().ok_or("label must be a string"))
        .transpose()?;
    Ok(json!(s.add_log_marker(label)?))
}

pub(super) fn set_gauge_dashboard(s: &Session, args: &Value) -> Result<Value, String> {
    let config: rt_core::gauges::GaugeConfig = serde_json::from_value(args.clone())
        .map_err(|e| format!("invalid gauge dashboard: {e}"))?;
    s.set_gauge_dashboard(config, None)?;
    Ok(json!(s.gauge_dashboard()?))
}

pub(super) fn list_logging_params(s: &Session) -> Result<Value, String> {
    let cols = s.column_list();
    let snap = s.worker.latest.load_full();
    let params: Vec<Value> = cols
        .iter()
        .enumerate()
        .map(|(i, (n, u))| {
            json!({
                "name": n, "unit": u, "logging": snap.enabled.get(i).copied().unwrap_or(false)
            })
        })
        .collect();
    Ok(json!({"params": params}))
}

pub(super) fn set_dynamic_push_v2(s: &Session, args: &Value) -> Result<Value, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Channel {
        name: String,
        hz: u8,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Selector {
        channels: Vec<Channel>,
    }
    let selector: Selector = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    use rt_core::dynamic_push_v2::{MAX_FAST, MAX_SLOW};
    if selector.channels.len() > (MAX_FAST + MAX_SLOW) as usize {
        return Err("push v2 transport permits at most 60 channels".into());
    }
    let (mut fast, mut slow) = (0, 0);
    for channel in &selector.channels {
        match channel.hz {
            100 => fast += 1,
            20 => slow += 1,
            _ => return Err("push v2 rate must be 100 or 20 Hz".into()),
        }
    }
    if fast > MAX_FAST || slow > MAX_SLOW {
        return Err("push v2 caps are 12 at 100 Hz and 48 at 20 Hz".into());
    }
    s.configure_dynamic_push_v2(
        selector
            .channels
            .into_iter()
            .map(|v| (v.name, v.hz))
            .collect(),
    )?;
    Ok(json!(s.worker.status.load().dynamic_push_v2))
}

pub(super) fn list_logging_profiles(s: &Session) -> Result<Value, String> {
    let store = s.store()?;
    let profiles: Vec<Value> = store
        .list_profiles()
        .into_iter()
        .map(|pr| json!({"name": pr.name, "notes": pr.notes, "params": pr.params}))
        .collect();
    Ok(json!({"profiles": profiles, "root": store.root().display().to_string()}))
}

pub(super) fn save_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let name = args["name"].as_str().unwrap_or("");
    let mut pr = LogProfile {
        name: name.to_string(),
        params: args["params"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        // Overwriting a profile keeps the Push rates of params it still has.
        push: store.get_profile(name).and_then(|old| old.push),
        notes: args["notes"].as_str().unwrap_or("").to_string(),
        created: 0,
    };
    if let Some(push) = &mut pr.push {
        push.retain(|name, _| pr.params.contains(name));
    }
    let saved = store.save_profile(pr).map_err(|e| e.to_string())?;
    Ok(json!({"saved": saved.name, "params": saved.params}))
}

pub(super) fn apply_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let name = req_str(args, "name")?;
    let pr = store
        .get_profile(name)
        .ok_or_else(|| format!("no profile named {name}"))?;
    let known: Vec<String> = s.column_list().into_iter().map(|(n, _)| n).collect();
    let unknown: Vec<&String> = pr.params.iter().filter(|n| !known.contains(n)).collect();
    // Push first: selecting params keeps every applied Push channel enabled.
    let push = &s.worker.status.load().dynamic_push_v2;
    let can_push = push.capable && !push.catalog_mismatch;
    let rates = pr.push.clone().unwrap_or_default();
    let (pushed, polled): (Vec<_>, Vec<_>) = rates
        .into_iter()
        .partition(|(n, _)| can_push && push.available.iter().any(|(a, _)| a == n));
    if can_push && pr.push.is_some() {
        s.configure_dynamic_push_v2(pushed.clone())?;
    }
    s.command(WorkerCommand::ApplyParamSelection {
        names: pr.params.clone(),
    });
    Ok(json!({
        "profile": name,
        "enabled": pr.params.len(),
        "unknown_to_current_ecu": unknown,
        "push": pushed.len(),
        "push_polled_instead": polled.len(),
    }))
}

pub(super) fn delete_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    store
        .delete_profile(args["name"].as_str().unwrap_or(""))
        .map_err(|e| e.to_string())?;
    Ok(json!({"deleted": args["name"]}))
}

pub(super) fn read_csv_log(args: &Value) -> Result<Value, String> {
    let p = req_str(args, "path")?;
    let ld = read_log_csv(Path::new(p)).map_err(|e| e.to_string())?;
    let duration_s = ld
        .markers
        .iter()
        .map(|m| m.time_ms)
        .fold(ld.times_ms.last().copied().unwrap_or(0.0), f64::max)
        / 1000.0;
    let start_ms = args["start_s"].as_f64().unwrap_or(0.0).max(0.0) * 1000.0;
    let end_ms = args["end_s"]
        .as_f64()
        .map(|s| s * 1000.0)
        .unwrap_or(f64::INFINITY);
    let max_rows = args["max_rows"].as_u64().unwrap_or(80).clamp(1, 500) as usize;

    let col_indices: Vec<usize> = match args["columns"].as_array() {
        Some(req) if !req.is_empty() => {
            let wanted: Vec<String> = req
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_ascii_lowercase()))
                .collect();
            ld.names
                .iter()
                .enumerate()
                .filter(|(_, n)| {
                    let nl = n.to_ascii_lowercase();
                    wanted.iter().any(|w| nl == *w || nl.contains(w))
                })
                .map(|(i, _)| i)
                .collect()
        }
        _ => (0..ld.names.len()).collect(),
    };
    let row_indices: Vec<usize> = ld
        .times_ms
        .iter()
        .enumerate()
        .filter(|&(_, &t)| t >= start_ms && t <= end_ms)
        .map(|(i, _)| i)
        .collect();

    let stats: Vec<Value> = col_indices
        .iter()
        .map(|&ci| {
            let mut min = f64::INFINITY;
            let mut max = f64::NEG_INFINITY;
            let mut sum = 0.0;
            let mut cnt = 0u64;
            for &ri in &row_indices {
                let v = ld.columns[ci][ri];
                if v.is_finite() {
                    if v < min {
                        min = v;
                    }
                    if v > max {
                        max = v;
                    }
                    sum += v;
                    cnt += 1;
                }
            }
            json!({
                "name": ld.names[ci],
                "count": cnt,
                "min": if cnt > 0 { json!(round2(min)) } else { Value::Null },
                "max": if cnt > 0 { json!(round2(max)) } else { Value::Null },
                "mean": if cnt > 0 { json!(round2(sum / cnt as f64)) } else { Value::Null },
            })
        })
        .collect();

    let stride = (row_indices.len() / max_rows).max(1);
    let sel_names: Vec<&str> = col_indices
        .iter()
        .map(|&ci| ld.names[ci].as_str())
        .collect();
    let rows: Vec<Value> = row_indices
        .iter()
        .step_by(stride)
        .take(max_rows)
        .map(|&ri| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "time_s".into(),
                json!((ld.times_ms[ri] / 1000.0 * 1000.0).round() / 1000.0),
            );
            for &ci in &col_indices {
                let v = ld.columns[ci][ri];
                obj.insert(
                    ld.names[ci].clone(),
                    if v.is_finite() {
                        json!(round2(v))
                    } else {
                        Value::Null
                    },
                );
            }
            Value::Object(obj)
        })
        .collect();
    Ok(json!({
        "path": p,
        "total_samples": ld.times_ms.len(),
        "window_samples": row_indices.len(),
        "duration_s": round2(duration_s),
        "markers": ld.markers.iter().filter(|m| m.time_ms >= start_ms && m.time_ms <= end_ms).collect::<Vec<_>>(),
        "all_columns": ld.names,
        "selected_columns": sel_names,
        "stats": stats,
        "rows": rows,
    }))
}
