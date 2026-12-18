//! OpenPort standalone logcfg.txt generator.

use std::path::Path;

use serde_json::{Value, json};

use rt_core::logcfg::{
    LogCfgOptions, LogCfgParamSelection, LogCfgProtocol, LogCfgTrigger, OP2_MAX_PARAMS,
    generate_logcfg,
};
use rt_core::loggerdef::LoggerDef;

use crate::args::req_str;
use crate::hub::Session;

pub(super) fn list_logcfg_params(s: &Session, args: &Value) -> Result<Value, String> {
    let def = resolve_logger_def(s, args)?;
    let ecu_id = args["ecu_id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| s.worker.status.load().ecu_id.clone());
    let ecu_lower = ecu_id.trim().to_ascii_lowercase();
    let filt = args["filter"].as_str().unwrap_or("").to_ascii_lowercase();
    let inc_calc = args["include_calc"].as_bool().unwrap_or(true);
    let inc_sw = args["include_switches"].as_bool().unwrap_or(true);

    let mut params: Vec<Value> = Vec::new();
    for p in &def.params {
        if p.depends && !inc_calc {
            continue;
        }
        if !p.ecu_addresses.is_empty()
            && (ecu_lower.is_empty()
                || !p
                    .ecu_addresses
                    .iter()
                    .any(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower)))
        {
            continue;
        }
        if !filt.is_empty()
            && !p.name.to_ascii_lowercase().contains(&filt)
            && !p.id.to_ascii_lowercase().contains(&filt)
        {
            continue;
        }
        let units: Vec<&str> = p.conversions.iter().map(|c| c.units.as_str()).collect();
        params.push(json!({
            "id": p.id,
            "name": p.name,
            "kind": if p.depends { "calc" } else if !p.ecu_addresses.is_empty() { "ecu" } else { "protocol" },
            "units": units,
        }));
    }
    if inc_sw {
        for sw in &def.switches {
            if !filt.is_empty()
                && !sw.name.to_ascii_lowercase().contains(&filt)
                && !sw.id.to_ascii_lowercase().contains(&filt)
            {
                continue;
            }
            params.push(json!({
                "id": sw.id,
                "name": sw.name,
                "kind": "switch",
                "units": [],
            }));
        }
    }
    Ok(json!({
        "version": def.version,
        "ecu_id": ecu_id,
        "ecu_ids_count": def.ecu_ids().len(),
        "max_params": OP2_MAX_PARAMS,
        "matching": params.len(),
        "params": params,
    }))
}

pub(super) fn build(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    let def = resolve_logger_def(s, args)?;
    let opts = parse_logcfg_args(s, args)?;
    let out = generate_logcfg(&def, &opts);
    if name == "save_logcfg" {
        let path = req_str(args, "path")?;
        std::fs::write(path, &out.text).map_err(|e| format!("write {path}: {e}"))?;
        Ok(json!({
            "saved": path,
            "param_count": out.param_count,
            "max_params": OP2_MAX_PARAMS,
            "warnings": out.warnings,
        }))
    } else {
        Ok(json!({
            "param_count": out.param_count,
            "max_params": OP2_MAX_PARAMS,
            "warnings": out.warnings,
            "text": out.text,
        }))
    }
}

fn resolve_logger_def(s: &Session, args: &Value) -> Result<std::sync::Arc<LoggerDef>, String> {
    if let Some(p) = args["logger_xml"].as_str().filter(|p| !p.trim().is_empty()) {
        let def = LoggerDef::load(Path::new(p)).map_err(|e| format!("load logger_xml: {e}"))?;
        return Ok(std::sync::Arc::new(def));
    }
    s.logger_def
        .clone()
        .ok_or_else(|| "no logger definitions loaded in session (pass logger_xml path)".into())
}

fn parse_logcfg_args(s: &Session, args: &Value) -> Result<LogCfgOptions, String> {
    let ecu_id = args["ecu_id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| s.worker.status.load().ecu_id.clone());
    let protocol = match args["protocol"].as_str().unwrap_or("ssmcan") {
        "ssmcan" => LogCfgProtocol::SsmCan,
        "ssmk" => LogCfgProtocol::SsmK,
        other => {
            return Err(format!(
                "unknown protocol '{other}' (expected ssmcan or ssmk)"
            ));
        }
    };
    let trigger = match args["trigger"].as_str().unwrap_or("defogger") {
        "defogger" => LogCfgTrigger::Defogger,
        "engine_running" => LogCfgTrigger::EngineRunning,
        "always_on" => LogCfgTrigger::AlwaysOn,
        other => {
            return Err(format!(
                "unknown trigger '{other}' (expected defogger, engine_running, or always_on)"
            ));
        }
    };
    let arr = args["params"].as_array().ok_or("params array required")?;
    let mut selected = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or("each params entry requires an 'id'")?
            .trim()
            .to_string();
        let units = item
            .get("units")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|u| !u.is_empty());
        let sampgroup = item
            .get("sampgroup")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(15) as u8;
        selected.push(LogCfgParamSelection {
            id,
            units,
            sampgroup,
        });
    }
    Ok(LogCfgOptions {
        ecu_id,
        protocol,
        trigger,
        zero_sample_count: args["zero_sample_count"].as_bool().unwrap_or(true),
        zero_time_count: args["zero_time_count"].as_bool().unwrap_or(true),
        debug_noout: args["debug_noout"].as_bool().unwrap_or(false),
        selected,
    })
}
