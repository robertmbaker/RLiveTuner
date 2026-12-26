//! Live logging: parameters, gauges, markers, Push v2, profiles and takes.

use std::path::Path;

use serde_json::{Value, json};

use rt_comms::worker::{WorkerCommand, read_log_csv};
use rt_core::assist::{self, Layout, Stage};
use rt_core::tunestore::LogProfile;

use super::round2;
use crate::args::{req_bool, req_str};
use crate::hub::Session;

pub(super) fn parameters(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    let snap = s.worker.latest.load_full();
    let mut out = Vec::new();
    for (i, (n, u)) in s.column_list().iter().enumerate() {
        if name == "get_parameter" && args["name"].as_str().is_none_or(|q| q != n) {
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
    let secs = args["seconds"].as_f64().unwrap_or(30.0).max(1.0);
    let mut colnames: Vec<String> = vec!["t_us".into()];
    colnames.extend(s.column_list().into_iter().map(|(n, _)| n));
    // downsample to <= 240 rows so tool payloads stay model-sized
    let recent = s
        .history
        .lock()
        .unwrap()
        .rows((secs * 1_000_000.0) as i64, 240);
    let rows: Vec<Value> = recent
        .iter()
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
    use rt_core::dynamic_push_v2::{MAX_CHANNELS, MAX_FAST, MAX_SLOW};
    let status = s.worker.status.load();
    let max_fast = match status.dynamic_push_v2.max_fast {
        0 => MAX_FAST,
        n => n,
    };
    if selector.channels.len() > MAX_CHANNELS {
        return Err(format!("Push takes at most {MAX_CHANNELS} channels"));
    }
    let (mut fast, mut slow) = (0, 0);
    for channel in &selector.channels {
        match channel.hz {
            100 => fast += 1,
            20 => slow += 1,
            _ => return Err("push v2 rate must be 100 or 20 Hz".into()),
        }
    }
    if fast > max_fast || slow > MAX_SLOW {
        return Err(format!(
            "this ECU's Push limits are {max_fast} at 100 Hz and {MAX_SLOW} at 20 Hz"
        ));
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

/// A derived measurement also needs its physical input enabled. Resolving
/// the calibrated binding itself remains the wideband worker's job.
fn include_wideband(s: &Session, columns: &[(String, String)], profile: &mut assist::Profile) {
    use rt_comms::wideband_analysis::{Input, Target};
    let Some(run) = s.worker.analysis.active.load_full() else {
        return;
    };
    if run.scenario.is_some() || run.epoch != s.worker.status.load().connection_epoch {
        return;
    }
    let mut include = |name: &'static str| {
        if columns.iter().any(|(c, _)| c == name) {
            if !profile.params.iter().any(|n| n == name) {
                profile.params.push(name.into());
            }
        } else if !profile.missing.contains(&name) {
            profile.missing.push(name);
        }
    };
    match run.setup.input {
        Input::Off => {}
        Input::Left => include("Tumble Valve Position Sensor Left"),
        Input::Right => include("Tumble Valve Position Sensor Right"),
        Input::MerpLeft => include("MerpMod TGV Volts Left"),
        Input::MerpRight => include("MerpMod TGV Volts Right"),
        Input::MerpLambda => include("Merpmod Wideband"),
    }
    if run.setup.target == Target::ClosedLoop {
        include("Closed Loop Fueling Target (4-byte)*");
    }
}

pub(super) fn list_logging_profiles(s: &Session) -> Result<Value, String> {
    let status = s.worker.status.load();
    let store = s.store().ok();
    let mut profiles: Vec<Value> = store
        .as_ref()
        .map(|s| s.list_profiles())
        .unwrap_or_default()
        .into_iter()
        .filter(|pr| status.push_available() || pr.push.as_ref().is_none_or(|p| p.is_empty()))
        .map(|pr| json!({"name": pr.name, "notes": pr.notes, "params": pr.params, "push": pr.push}))
        .collect();
    let columns = s.column_list();
    let mut push_profiles = Vec::new();
    for mut pr in assist::profiles(&columns) {
        include_wideband(s, &columns, &mut pr);
        profiles.push(
            json!({"name":pr.name,"stage":pr.stage,"built_in":true,"notes":pr.notes,
            "params":pr.params,"unavailable":pr.missing}),
        );
        if status.push_available() {
            let (pr, rates) = {
                let push = &status.dynamic_push_v2;
                pr.into_push(&push.available, push.max_fast)
            };
            push_profiles.push(
                json!({"name":pr.name,"stage":pr.stage,"built_in":true,"notes":pr.notes,
                "params":pr.params,"unavailable":pr.missing,"push":rates}),
            );
        }
    }
    profiles.extend(push_profiles);
    Ok(json!({"profiles": profiles, "root": store.as_ref().map(|s|s.root().display().to_string())}))
}

pub(super) fn save_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let name = args["name"].as_str().unwrap_or("");
    if Stage::builtin(name).is_some() {
        return Err(
            "Built-in tuning profiles are read-only. Save a copy under another name.".into(),
        );
    }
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

/// An ECU may send fewer channels at 100 Hz than a profile asks for. The
/// first ones listed in the profile keep 100 Hz; returns how many got 20 Hz.
fn fit_100_hz(pushed: &mut [(String, u8)], params: &[String], max_fast: usize) -> usize {
    pushed.sort_by_key(|(n, _)| params.iter().position(|p| p == n));
    let mut slowed = 0;
    for (_, hz) in pushed.iter_mut().filter(|c| c.1 == 100).skip(max_fast) {
        *hz = 20;
        slowed += 1;
    }
    slowed
}

pub(super) fn apply_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    let name = req_str(args, "name")?;
    let columns = s.column_list();
    let status = s.worker.status.load();
    let push = &status.dynamic_push_v2;
    let can_push = status.push_available();
    let (pr, unknown) = if let Some(stage) = Stage::builtin(name) {
        let mut p = stage.profile(&Layout::new(&columns), &columns);
        include_wideband(s, &columns, &mut p);
        let (p, rates) = if Stage::push_named(name).is_some() {
            if !can_push {
                return Err("Connect a compatible Push ECU to use this profile.".into());
            }
            p.into_push(&push.available, push.max_fast)
        } else {
            // Poll stages clear a previous Push selection.
            (p, Default::default())
        };
        if p.params.is_empty() {
            return Err("No compatible channels for this profile".into());
        }
        (
            LogProfile {
                name: p.name,
                notes: p.notes.into(),
                params: p.params,
                push: Some(rates),
                created: 0,
            },
            p.missing.into_iter().map(String::from).collect::<Vec<_>>(),
        )
    } else {
        let pr = s
            .store()?
            .get_profile(name)
            .ok_or_else(|| format!("no profile named {name}"))?;
        let unknown = pr
            .params
            .iter()
            .filter(|n| !columns.iter().any(|(c, _)| c == *n))
            .cloned()
            .collect();
        (pr, unknown)
    };
    // Push first: selecting params keeps every applied Push channel enabled.
    let rates = pr.push.clone().unwrap_or_default();
    let (mut pushed, polled): (Vec<_>, Vec<_>) = rates
        .into_iter()
        .partition(|(n, _)| can_push && push.available.iter().any(|(a, _)| a == n));
    let slowed = fit_100_hz(&mut pushed, &pr.params, push.max_fast as usize);
    if (can_push || !push.selected.is_empty() && Stage::builtin(name).is_some())
        && pr.push.is_some()
    {
        s.configure_dynamic_push_v2(pushed.clone())?;
    }
    s.command(WorkerCommand::ApplyParamSelection {
        names: pr.params.clone(),
    });
    Ok(json!({
        "profile": name,
        "enabled": pr.params.iter().filter(|n|columns.iter().any(|(c,_)|c==*n)).count(),
        "unknown_to_current_ecu": unknown,
        "push": pushed.len(),
        "push_100_hz": pushed.iter().filter(|(_, hz)| *hz == 100).count(),
        "push_20_hz": pushed.iter().filter(|(_, hz)| *hz == 20).count(),
        "push_slowed_to_20_hz": slowed,
        "push_polled_instead": polled.len(),
    }))
}

pub(super) fn delete_logging_profile(s: &Session, args: &Value) -> Result<Value, String> {
    if Stage::builtin(req_str(args, "name")?).is_some() {
        return Err("Built-in tuning profiles are read-only".into());
    }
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

#[cfg(test)]
mod tests {
    #[test]
    fn profile_over_the_100_hz_limit_keeps_its_first_channels_fast() {
        let params: Vec<String> = ["z", "y", "b", "a"].map(String::from).into();
        let rates = || {
            vec![
                ("a".into(), 100),
                ("b".into(), 20),
                ("y".into(), 100),
                ("z".into(), 100),
            ]
        };
        let mut pushed: Vec<(String, u8)> = rates();
        assert_eq!(super::fit_100_hz(&mut pushed, &params, 2), 1);
        let hz: Vec<_> = pushed.iter().map(|(n, hz)| (n.as_str(), *hz)).collect();
        assert_eq!(hz, [("z", 100), ("y", 100), ("b", 20), ("a", 20)]);
        assert_eq!(super::fit_100_hz(&mut rates(), &params, 3), 0);
    }
}
