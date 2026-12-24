//! ROM / map editor.

use std::path::Path;

use serde_json::{Value, json};

use rt_core::maps::{RomDoc, eval_formula, load_defs_for_rom};

use crate::args::{req_f64, req_str, req_u64};
use crate::hub::{RomState, Session};

/// Opening or closing must not silently drop edits that are in no file.
fn check_unsaved(open: &Option<RomState>, discard: bool) -> Result<(), String> {
    if !discard && open.as_ref().is_some_and(|rs| rs.doc.unsaved()) {
        return Err(
            "The open ROM has unsaved edits. Save them with save_rom first, or ask the \
                    user and pass discard_unsaved: true to drop them."
                .into(),
        );
    }
    Ok(())
}

pub(super) fn close_rom(s: &Session, args: &Value) -> Result<Value, String> {
    let mut open = s.rom.lock().unwrap();
    check_unsaved(&open, args["discard_unsaved"].as_bool().unwrap_or(false))?;
    *open = None;
    Ok(json!({"closed": true}))
}

pub(super) fn open_rom(s: &Session, args: &Value) -> Result<Value, String> {
    let rp = req_str(args, "rom_path")?;
    let dp = req_str(args, "defs_path")?;
    let discard = args["discard_unsaved"].as_bool().unwrap_or(false);
    check_unsaved(&s.rom.lock().unwrap(), discard)?;
    // IO happens outside the session lock
    let doc = RomDoc::load(Path::new(rp)).map_err(|e| e.to_string())?;
    let store = load_defs_for_rom(Path::new(dp), &doc).map_err(|e| e.to_string())?;
    let idx = store.match_rom(&doc).ok_or_else(|| {
        "no definition block in these defs matches the ROM's internal id".to_string()
    })?;
    let rd = &store.roms[idx];
    let editable = rd
        .tables
        .iter()
        .filter(|t| t.complete() && t.fits(&doc))
        .count();
    let total = rd.tables.len();
    let xmlid = rd.xmlid.clone();
    let warns: Vec<String> = store.warns.iter().take(5).cloned().collect();
    let mut open = s.rom.lock().unwrap();
    // edited while the files were loading
    check_unsaved(&open, discard)?;
    *open = Some(RomState {
        doc,
        store,
        rom_def_idx: idx,
    });
    drop(open);
    Ok(
        json!({"opened": true, "xmlid": xmlid, "total_tables": total,
              "editable": editable, "def_warnings": warns}),
    )
}

pub(super) fn list_rom_tables(s: &Session, args: &Value) -> Result<Value, String> {
    let g = s.rom.lock().unwrap();
    let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
    let rd = &rs.store.roms[rs.rom_def_idx];
    let filt = args["filter"].as_str().unwrap_or("").to_lowercase();
    let tables: Vec<Value> = rd
        .tables
        .iter()
        .enumerate()
        .filter(|(_, t)| filt.is_empty() || t.name.to_lowercase().contains(&filt))
        .map(|(i, t)| {
            let modified = RomDoc::table_span(t).iter().any(|(a, len)| {
                rs.doc
                    .edited
                    .iter()
                    .any(|e| *e >= *a && *e < *a + *len as u32)
            });
            json!({
                "idx": i, "name": t.name.trim(), "category": t.category,
                "kind": if t.kind == rt_core::maps::Kind::D3 { "3D" } else { "2D" },
                "addr": t.addr.map(|a| format!("{a:#x}")),
                "sizex": t.sizex, "sizey": t.sizey,
                "supports_ram": t.supports_ram(),
                "editable": t.complete() && t.fits(&rs.doc),
                "modified": modified,
                "units": t.scalings.first().map(|sc| sc.units.clone()),
            })
        })
        .collect();
    Ok(json!({"xmlid": rd.xmlid, "total_tables": rd.tables.len(),
              "matching": tables.len(), "tables": tables}))
}

pub(super) fn get_rom_table(s: &Session, args: &Value) -> Result<Value, String> {
    let g = s.rom.lock().unwrap();
    let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
    let ti = rom_table(rs, args)?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    let si = args["scale_idx"].as_u64().unwrap_or(0) as usize;
    let sc = t.scaling(si);
    let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
    let cell_eng = |v: f64| eval_formula(&sc.expr, v).unwrap_or(f64::NAN);
    let axis_eng = |ax: &rt_core::maps::AxisDef, raw: f64| {
        eval_formula(&ax.scaling.expr, raw).unwrap_or(f64::NAN)
    };
    let rows: Vec<Value> = (0..t.sizey)
        .map(|y| {
            let row: Vec<Value> = (0..t.sizex)
                .map(|x| json!(cell_eng(d.cells[y * t.sizex + x])))
                .collect();
            Value::Array(row)
        })
        .collect();
    Ok(json!({
        "name": t.name.trim(), "category": t.category, "addr": format!("{:#x}", t.addr.unwrap()),
        "sizex": t.sizex, "sizey": t.sizey,
        "scales": t.scalings.iter().map(|s| format!("{} ({})", s.name, s.units)).collect::<Vec<_>>(),
        "scale_idx": si, "units": sc.units,
        "x_axis": t.x.as_ref().map(|ax| d.x.iter().map(|v| axis_eng(ax, *v)).collect::<Vec<f64>>()),
        "y_axis": t.y.as_ref().map(|ax| d.y.iter().map(|v| axis_eng(ax, *v)).collect::<Vec<f64>>()),
        "x_labels": t.static_x, "y_labels": t.static_y, "choices": sc.choices, "supports_ram": t.supports_ram(),
        "cells": rows,
    }))
}

pub(super) fn edit_map_cell(s: &Session, args: &Value) -> Result<Value, String> {
    let mut g = s.rom.lock().unwrap();
    let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
    let ti = rom_table(rs, args)?;
    let x = req_u64(args, "x")? as usize;
    let y = req_u64(args, "y")? as usize;
    let eng = req_f64(args, "value")?;
    let si = args["scale_idx"].as_u64().unwrap_or(0) as usize;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    if x >= t.sizex || y >= t.sizey {
        return Err(format!("cell ({x},{y}) outside {}x{}", t.sizex, t.sizey));
    }
    rs.doc
        .edit_cell(t, y, x, eng, si)
        .map_err(|e| e.to_string())?;
    let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
    let back = eval_formula(&t.scaling(si).expr, d.cells[y * t.sizex + x]).unwrap_or(f64::NAN);
    Ok(
        json!({"edited": true, "name": t.name.trim(), "x": x, "y": y,
              "written_back_as": back, "units": t.scaling(si).units,
              "note": "in-memory; call save_rom to persist"}),
    )
}

pub(super) fn revert_map_table(s: &Session, args: &Value) -> Result<Value, String> {
    let mut g = s.rom.lock().unwrap();
    let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
    let ti = rom_table(rs, args)?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    rs.doc.revert_table(t);
    Ok(json!({"reverted": t.name.trim()}))
}

pub(super) fn save_rom(s: &Session, args: &Value) -> Result<Value, String> {
    let mut g = s.rom.lock().unwrap();
    let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
    let path: std::path::PathBuf = match args["path"].as_str() {
        Some(p) => p.into(),
        None => rs.doc.path.clone().ok_or("ROM has no path; supply one")?,
    };
    if path
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".ecu-flash.bin")
        && path.exists()
    {
        return Err("Preserve the original ECU backup. Use Save as with a new filename.".into());
    }
    // reverting after a save leaves no edits, but the file still has them
    if rs.doc.edited.is_empty() && !rs.doc.unsaved() {
        return Err("nothing edited to save".into());
    }
    rs.doc.save_as(&path).map_err(|e| e.to_string())?;
    let edited = rs.doc.edited.len();
    let rom_id = rs.confirmed_id();
    drop(g);
    let mut saved = json!({"saved": path.display().to_string(), "edited_cells": edited});
    // The save itself worked, so a copy that fails is only reported.
    match s.keep_saved_rom(&path, rom_id.as_deref().unwrap_or_default()) {
        Ok(None) => {}
        Ok(Some(copy)) => {
            saved["vehicle_copy"] = json!(copy.path.display().to_string());
            if copy.adopted_id {
                saved["vehicle_rom_id_set"] = json!(rom_id);
            }
        }
        Err(e) => saved["vehicle_copy_error"] = json!(e),
    }
    Ok(saved)
}

pub(super) fn edit_map_axis(s: &Session, args: &Value) -> Result<Value, String> {
    let mut g = s.rom.lock().unwrap();
    let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
    let ti = rom_table(rs, args)?;
    let axis_s = req_str(args, "axis")?;
    let is_x = match axis_s.to_ascii_lowercase().as_str() {
        "x" => true,
        "y" => false,
        _ => return Err("axis must be 'x' or 'y'".into()),
    };
    let idx = req_u64(args, "index")? as usize;
    let eng = req_f64(args, "value")?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    rs.doc
        .edit_axis(t, is_x, idx, eng)
        .map_err(|e| e.to_string())?;
    let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
    let (raw_back, expr, units) = if is_x {
        let ax = t.x.as_ref().ok_or("X axis missing")?;
        (
            d.x[idx],
            ax.scaling.expr.as_str(),
            ax.scaling.units.as_str(),
        )
    } else {
        let ax = t.y.as_ref().ok_or("Y axis missing")?;
        (
            d.y[idx],
            ax.scaling.expr.as_str(),
            ax.scaling.units.as_str(),
        )
    };
    let back = eval_formula(expr, raw_back).unwrap_or(f64::NAN);
    Ok(json!({
        "edited": true,
        "name": t.name.trim(),
        "axis": axis_s,
        "index": idx,
        "written_back_as": back,
        "units": units,
        "note": "in-memory; call save_rom to persist",
    }))
}

/// Index of the opened ROM's table named by the call's `name` argument.
pub(super) fn rom_table(rs: &crate::hub::RomState, args: &Value) -> Result<usize, String> {
    find_table(
        &rs.store.roms[rs.rom_def_idx].tables,
        req_str(args, "name")?,
    )
}

/// Table lookup by its full name, ignoring case and outer spaces. A partial
/// name is refused with suggestions: an edit must never land on a guess.
pub(crate) fn find_table(tables: &[rt_core::maps::TableDef], q: &str) -> Result<usize, String> {
    let ql = q.trim().to_lowercase();
    tables
        .iter()
        .position(|t| t.name.trim().to_lowercase() == ql)
        .ok_or_else(|| {
            let close: Vec<_> = tables
                .iter()
                .map(|t| t.name.trim())
                .filter(|name| !ql.is_empty() && name.to_lowercase().contains(&ql))
                .take(8)
                .collect();
            if close.is_empty() {
                format!("no such table: {q}")
            } else {
                format!(
                    "no such table: {q}; use a full name, such as: {}",
                    close.join(" | ")
                )
            }
        })
}

/// ECU flash address + byte length of a table's *cell block* (defs store
/// file offsets; the MerpMod header needs the 24-bit flash address).
pub(crate) fn ecu_cell_addr(
    rs: &crate::hub::RomState,
    t: &rt_core::maps::TableDef,
) -> Result<(u32, usize), String> {
    let a = t
        .addr
        .ok_or_else(|| format!("table {} has no address in these defs", t.name.trim()))?;
    Ok((
        rs.doc.origin.wrapping_add(a) & 0x00FF_FFFF,
        t.sizex * t.sizey * t.st.size(),
    ))
}
