//! Vehicle store: vehicles and the logs filed to them.

use std::path::Path;

use serde_json::{Value, json};

use crate::args::req_str;
use crate::hub::Session;

pub(super) fn list_vehicles(s: &Session) -> Result<Value, String> {
    let store = s.store()?;
    let vehicles: Vec<Value> = store
        .list_vehicles()
        .into_iter()
        .map(|v| {
            // null when the list is damaged
            let tunes = store.list_tunes(&v.id).ok().map(|t| t.len());
            let logs = store.list_logs(&v.id).ok().map(|l| l.len());
            json!({
                "id": v.id, "make": v.make, "model": v.model, "year": v.year,
                "owner": v.owner, "ecu_id": v.ecu_id, "rom_id": v.rom_id,
                "vin": v.vin, "mileage": v.mileage, "mods": v.mods,
                "notes": v.notes, "tunes_count": tunes, "logs_count": logs,
            })
        })
        .collect();
    Ok(json!({"root": store.root().display().to_string(), "vehicles": vehicles}))
}

pub(super) fn get_vehicle(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let vid = req_str(args, "vehicle_id")?;
    let v = store
        .get_vehicle(vid)
        .ok_or_else(|| format!("no vehicle with id {vid}"))?;
    let tunes: Vec<Value> = store
        .list_tunes(vid)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| {
            let p = store.tune_path(vid, &r);
            json!({
                "id": r.id, "label": r.label, "rom_id": r.rom_id,
                "sha256": r.sha256, "size": r.size, "notes": r.notes,
                "created": r.created, "path": p.display().to_string(),
            })
        })
        .collect();
    let logs: Vec<Value> = store
        .list_logs(vid)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|l| {
            let p = store.log_path(vid, &l);
            json!({
                "id": l.id, "file": l.file, "ecu_id": l.ecu_id,
                "note": l.note, "size": l.size, "created": l.created,
                "path": p.display().to_string(),
            })
        })
        .collect();
    Ok(json!({
        "vehicle": {
            "id": v.id, "make": v.make, "model": v.model, "year": v.year,
            "owner": v.owner, "ecu_id": v.ecu_id, "rom_id": v.rom_id,
            "vin": v.vin, "mileage": v.mileage, "mods": v.mods, "notes": v.notes,
        },
        "tunes": tunes,
        "logs": logs,
    }))
}

pub(super) fn create_vehicle(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let make = req_str(args, "make")?;
    let model = req_str(args, "model")?;
    let year = req_str(args, "year")?;
    let mut v = store
        .create_vehicle(make, model, year)
        .map_err(|e| e.to_string())?;
    set_vehicle_fields(&mut v, args);
    let saved = store.update_vehicle(v).map_err(|e| e.to_string())?;
    Ok(
        json!({"created": true, "id": saved.id, "make": saved.make, "model": saved.model, "year": saved.year}),
    )
}

pub(super) fn update_vehicle(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let vid = req_str(args, "vehicle_id")?;
    let mut v = store
        .get_vehicle(vid)
        .ok_or_else(|| format!("no vehicle with id {vid}"))?;
    if let Some(x) = args["make"].as_str() {
        v.make = x.into();
    }
    if let Some(x) = args["model"].as_str() {
        v.model = x.into();
    }
    if let Some(x) = args["year"].as_str() {
        v.year = x.into();
    }
    set_vehicle_fields(&mut v, args);
    let saved = store.update_vehicle(v).map_err(|e| e.to_string())?;
    Ok(json!({"updated": true, "id": saved.id}))
}

pub(super) fn file_log_to_vehicle(s: &Session, args: &Value) -> Result<Value, String> {
    let store = s.store()?;
    let vid = req_str(args, "vehicle_id")?;
    let csv_path = req_str(args, "csv_path")?;
    let note = args["note"].as_str().unwrap_or("");
    let status = s.worker.status.load_full();
    if store
        .get_vehicle(vid)
        .is_some_and(|v| status.vin_conflict(&v.vin))
    {
        return Err("ECU-reported VIN differs from the saved vehicle".into());
    }
    let ecu_id = args["ecu_id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| status.ecu_id.clone());
    let entry = store
        .add_log(vid, Path::new(csv_path), note, &ecu_id)
        .map_err(|e| e.to_string())?;
    let dest = store.log_path(vid, &entry);
    Ok(json!({
        "filed": true,
        "id": entry.id,
        "path": dest.display().to_string(),
        "ecu_id": entry.ecu_id,
        "size": entry.size,
    }))
}

/// Optional vehicle fields shared by create_vehicle and update_vehicle.
fn set_vehicle_fields(v: &mut rt_core::tunestore::Vehicle, args: &Value) {
    if let Some(x) = args["owner"].as_str() {
        v.owner = x.into();
    }
    if let Some(x) = args["ecu_id"].as_str() {
        v.ecu_id = x.into();
    }
    if let Some(x) = args["rom_id"].as_str() {
        v.rom_id = x.into();
    }
    if let Some(x) = args["vin"].as_str() {
        v.vin = x.trim().to_ascii_uppercase();
    }
    if let Some(x) = args["mileage"].as_str() {
        v.mileage = x.into();
    }
    if let Some(x) = args["notes"].as_str() {
        v.notes = x.into();
    }
    if let Some(arr) = args["mods"].as_array() {
        v.mods = arr
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
    }
}
