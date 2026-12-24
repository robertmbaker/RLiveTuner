//! Batch cell-grid operations over a selection (the map editor's toolbar).
//!
//! Target "rom" (default) edits only the ROM model, never a copy loaded in
//! ECU RAM. Target "ram" patches only the ECU's staged copy: the ROM is
//! untouched until copy_ram_table_to_rom / commit_live_tune_to_rom.
//! New values come from `new_raws` for both targets, so they cannot differ.

use std::collections::HashSet;

use rt_comms::worker::WorkerCommand;
use rt_core::mapops::{self, Op, Rect};
use rt_core::maps::{ST, TableDef, eval_formula};
use serde_json::{Value, json};

use crate::args::req_str;
use crate::hub::Session;
use crate::registry::{
    allocated_table, ecu_cell_addr, find_table, open_rom_identity, ram_of_open_rom,
};

#[derive(Clone)]
enum Edit {
    /// operation on engineering values
    Grid(Op, f64),
    /// step the raw stored value
    StepRaw(f64),
    /// move the engineering value up (+1) or down (-1) by the smallest
    /// amount the table can store
    Finest(f64),
    Revert,
}

impl Edit {
    fn parse(args: &Value) -> Result<(&str, Self), String> {
        let name = req_str(args, "op")?;
        let value = || {
            args["value"]
                .as_f64()
                .ok_or_else(|| format!("value required for op {name}"))
        };
        let edit = match name {
            "set" => Edit::Grid(Op::Set, value()?),
            "add" => Edit::Grid(Op::Add, value()?),
            "multiply" => Edit::Grid(Op::Multiply, value()?),
            "increment" => Edit::Grid(Op::Add, 1.0),
            "decrement" => Edit::Grid(Op::Add, -1.0),
            "interp_horizontal" => Edit::Grid(Op::InterpH, 0.0),
            "interp_vertical" => Edit::Grid(Op::InterpV, 0.0),
            "interp_2d" => Edit::Grid(Op::Interp2D, 0.0),
            "increment_raw" => Edit::StepRaw(1.0),
            "decrement_raw" => Edit::StepRaw(-1.0),
            "increment_finest" => Edit::Finest(1.0),
            "decrement_finest" => Edit::Finest(-1.0),
            "revert" => Edit::Revert,
            _ => return Err(format!("unknown op: {name}")),
        };
        Ok((name, edit))
    }
}

/// Explicit [[x,y],...] cells and/or a rect. A rect alone selects its whole
/// area; cells alone use their bounding box for interpolation.
#[derive(Clone)]
struct Selection {
    rect: Rect,
    points: Option<Vec<(usize, usize)>>,
}

impl Selection {
    fn parse(args: &Value) -> Result<Self, String> {
        let points: Option<Vec<(usize, usize)>> = args["cells"].as_array().map(|cells| {
            cells
                .iter()
                .filter_map(|c| Some((c[0].as_u64()? as usize, c[1].as_u64()? as usize)))
                .collect()
        });
        let rect = if let Some(r) = args.get("rect") {
            let g = |k: &str| {
                r[k].as_u64()
                    .map(|v| v as usize)
                    .ok_or_else(|| format!("rect.{k} required"))
            };
            Rect::norm((g("y0")?, g("x0")?), (g("y1")?, g("x1")?))
        } else {
            points
                .iter()
                .flatten()
                .map(|&(x, y)| Rect {
                    x0: x,
                    y0: y,
                    x1: x,
                    y1: y,
                })
                .reduce(|a, b| Rect {
                    x0: a.x0.min(b.x0),
                    y0: a.y0.min(b.y0),
                    x1: a.x1.max(b.x1),
                    y1: a.y1.max(b.y1),
                })
                .ok_or("rect or cells selection required")?
        };
        Ok(Self { rect, points })
    }

    /// Selected row-major cell indexes: in range, without duplicates.
    fn cells(&self, sx: usize, sy: usize) -> Vec<usize> {
        match &self.points {
            Some(points) => {
                let mut seen = HashSet::new();
                points
                    .iter()
                    .filter(|(x, y)| *x < sx && *y < sy)
                    .map(|(x, y)| y * sx + x)
                    .filter(|i| seen.insert(*i))
                    .collect()
            }
            None => {
                let r = self.rect.clamp(sx, sy);
                (r.y0..=r.y1)
                    .flat_map(|y| (r.x0..=r.x1).map(move |x| y * sx + x))
                    .collect()
            }
        }
    }
}

/// Raw value for cell `i` moved one finest step in direction `dir` of its
/// engineering value, which can run opposite to the raw value. `None` when
/// no neighbouring raw value moves it that way.
fn finest(t: &TableDef, scale: usize, raws: &[f64], i: usize, dir: f64) -> Option<f64> {
    let sc = t.scaling(scale);
    let eng = |raw: f64| eval_formula(&sc.expr, raw).ok().filter(|v| v.is_finite());
    let now = eng(raws[i])?;
    if t.st == ST::F32 {
        // a float's own resolution is far below anything visible: use the
        // third decimal, or finer when the whole table holds tiny values
        let max = raws
            .iter()
            .filter_map(|r| eng(*r))
            .fold(0.0, |m: f64, v| m.max(v.abs()));
        let step = if max > 0.0 {
            10f64.powf(max.log10().floor() - 2.0).min(0.001)
        } else {
            0.001
        };
        return eval_formula(&sc.to_byte, now + step * dir).ok();
    }
    [raws[i] + 1.0, raws[i] - 1.0]
        .into_iter()
        .find(|raw| eng(*raw).is_some_and(|v| (v - now) * dir > 0.0))
}

/// New raw values as (cell index, raw) pairs, computed before anything is
/// written so a bad conversion formula cannot leave a half-applied edit.
/// Invalid storage conversions reject the whole edit. Revert has no new values:
/// each target restores its own original bytes.
fn new_raws(
    edit: &Edit,
    sel: &Selection,
    t: &TableDef,
    scale: usize,
    raws: &[f64],
) -> Result<Vec<(usize, f64)>, String> {
    let cells = sel.cells(t.sizex, t.sizey);
    let out: Vec<(usize, f64)> = match edit {
        Edit::Revert => Vec::new(),
        Edit::StepRaw(step) => cells.iter().map(|&i| (i, raws[i] + step)).collect(),
        Edit::Finest(dir) => cells
            .iter()
            .filter_map(|&i| Some((i, finest(t, scale, raws, i, *dir)?)))
            .collect(),
        Edit::Grid(op, value) => {
            let engs: Vec<f64> = raws
                .iter()
                .map(|r| eval_formula(&t.scaling(scale).expr, *r).unwrap_or(f64::NAN))
                .collect();
            let keep: HashSet<usize> = cells.into_iter().collect();
            mapops::apply(*op, *value, &engs, t.sizex, t.sizey, sel.rect)
                .into_iter()
                .filter(|(i, _)| keep.contains(i))
                .map(|(i, eng)| Ok((i, eval_formula(&t.scaling(scale).to_byte, eng)?)))
                .collect::<rt_core::Result<_>>()
                .map_err(|e| e.to_string())?
        }
    };
    for &(_, raw) in &out {
        t.validate_raw(raw).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// First few resulting cells, in engineering units as they read back.
fn sample(t: &TableDef, scale: usize, stored: impl Iterator<Item = (usize, f64)>) -> Vec<Value> {
    stored
        .take(4)
        .map(|(i, raw)| {
            let eng = eval_formula(&t.scaling(scale).expr, raw).unwrap_or(f64::NAN);
            json!({"x": i % t.sizex, "y": i / t.sizex, "new": (eng * 1e4).round() / 1e4})
        })
        .collect()
}

pub(crate) fn execute(s: &Session, args: &Value) -> Result<Value, String> {
    let name = req_str(args, "name")?;
    let (op, edit) = Edit::parse(args)?;
    let sel = Selection::parse(args)?;
    let scale = args["scale_idx"].as_u64().unwrap_or(0) as usize;
    if args["target"].as_str() == Some("ram") {
        edit_ram(s, name, op, &edit, &sel, scale)
    } else {
        edit_rom(s, name, op, &edit, &sel, scale)
    }
}

fn edit_rom(
    s: &Session,
    name: &str,
    op: &str,
    edit: &Edit,
    sel: &Selection,
    scale: usize,
) -> Result<Value, String> {
    let mut g = s.rom.lock().unwrap();
    let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
    let tables = &rs.store.roms[rs.rom_def_idx].tables;
    let t = &tables[find_table(tables, name)?];
    let scale = scale.min(t.scalings.len().saturating_sub(1));
    let sx = t.sizex;
    let before = rs.doc.decode(t).map_err(|e| e.to_string())?;
    let cells = sel.cells(sx, t.sizey);
    let mut applied = 0usize;
    if matches!(edit, Edit::Revert) {
        for &i in &cells {
            applied += usize::from(rs.doc.revert_cell(t, i / sx, i % sx));
        }
    } else {
        for (i, raw) in new_raws(edit, sel, t, scale, &before.cells)? {
            rs.doc
                .edit_cell_raw(t, i / sx, i % sx, raw)
                .map_err(|e| e.to_string())?;
            applied += 1;
        }
    }
    let after = rs.doc.decode(t).map_err(|e| e.to_string())?;
    let changed = cells
        .iter()
        .filter(|&&i| before.cells[i] != after.cells[i])
        .count();
    Ok(json!({"op": op, "target": "rom", "table": t.name.trim(),
              "applied": applied, "changed": changed,
              "sample": sample(t, scale, cells.iter().map(|&i| (i, after.cells[i]))),
              "note": "in-memory; call save_rom to persist"}))
}

/// New bytes as (cell index, bytes) pairs for a table's RAM copy.
fn ram_cells(
    edit: &Edit,
    sel: &Selection,
    t: &TableDef,
    scale: usize,
    rom_bytes: Option<&[u8]>,
    base: &[u8],
) -> Result<Vec<(usize, Vec<u8>)>, String> {
    let (sx, sy, n) = (t.sizex, t.sizey, t.st.size());
    if base.len() != sx * sy * n {
        return Err(format!("staged bytes {} != {sx}x{sy}x{n}", base.len()));
    }
    if matches!(edit, Edit::Revert) {
        let rom = rom_bytes.ok_or("table not addressable in the ROM; cannot revert")?;
        return Ok(sel
            .cells(sx, sy)
            .into_iter()
            .map(|i| (i, rom[i * n..i * n + n].to_vec()))
            .collect());
    }
    let raws: Vec<f64> = base
        .chunks_exact(n)
        .map(|b| t.st.decode(b, t.endian))
        .collect();
    Ok(new_raws(edit, sel, t, scale, &raws)?
        .into_iter()
        .map(|(i, raw)| (i, t.st.encode(raw, t.endian)))
        .collect())
}

/// Edit the ECU's staged copy in place. The bus thread computes the new
/// cells from the copy it holds when the command runs, so quick edits add
/// up. The returned sample and counts are a preview from the last published
/// copy: they can lag behind edits that are still queued.
fn edit_ram(
    s: &Session,
    name: &str,
    op: &str,
    edit: &Edit,
    sel: &Selection,
    scale: usize,
) -> Result<Value, String> {
    let (t, ecu_addr, rom_bytes, rom, rt) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
        let tables = &rs.store.roms[rs.rom_def_idx].tables;
        let t = &tables[find_table(tables, name)?];
        if !t.supports_ram() {
            return Err("RAM tuning requires an ECU lookup axis".into());
        }
        let (ecu_addr, len) = ecu_cell_addr(rs, t)?;
        let rom_bytes = t.addr.and_then(|a| rs.doc.get(a, len)).map(|b| b.to_vec());
        let rom = open_rom_identity(rs)?;
        let rt = ram_of_open_rom(s, rs)
            .ok_or("no RAM copies of the open ROM's tables (ramtune_load_table first)")?;
        (t.clone(), ecu_addr, rom_bytes, rom, rt)
    };
    let tname = t.name.trim().to_string();
    let scale = scale.min(t.scalings.len().saturating_sub(1));
    let entry = allocated_table(&rt, ecu_addr, &tname)?;
    let base = entry
        .staged
        .as_ref()
        .or(entry.live.as_ref())
        .ok_or_else(|| format!("{tname} has no staged/live bytes on the ECU"))?;
    if !entry.modified {
        // remember which ROM edits this copy already carries, before it moves on
        if let Some(rs) = s.rom.lock().unwrap().as_mut() {
            rs.doc.note_ram_copy(&t, base);
        }
    }
    let cells = ram_cells(edit, sel, &t, scale, rom_bytes.as_deref(), base)?;
    if cells.is_empty() {
        return Err("op produced no writable cells (check value / scale conversion)".into());
    }
    let n = t.st.size();
    let applied = cells.len();
    let changed = cells
        .iter()
        .filter(|(i, b)| base[i * n..i * n + n] != b[..])
        .count();
    let sample = sample(
        &t,
        scale,
        cells.iter().map(|(i, b)| (*i, t.st.decode(b, t.endian))),
    );
    let (edit, sel) = (edit.clone(), sel.clone());
    let command = WorkerCommand::RamTuneEditCells {
        rom_addr: ecu_addr,
        edit: Box::new(move |base| {
            let cells = ram_cells(&edit, &sel, &t, scale, rom_bytes.as_deref(), base)
                .map_err(rt_core::Error::Other)?;
            Ok(cells.into_iter().map(|(i, b)| (i * n, b)).collect())
        }),
    };
    s.command(WorkerCommand::RamTuneForRom {
        rom,
        commands: vec![command],
    });
    Ok(json!({"op": op, "target": "ram", "table": tname,
              "applied": applied, "changed": changed, "queued": true, "sample": sample,
              "note": "staged on the ECU next bus cycle; ROM not changed (copy_ram_table_to_rom to bring back)"}))
}
