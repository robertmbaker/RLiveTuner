//! Batch cell-grid operations over a selection (the map editor's toolbar).
//!
//! Target "rom" (default) edits the ROM model and auto-syncs a loaded RAM
//! table. Target "ram" patches only the ECU's staged copy: the ROM is
//! untouched until copy_ram_table_to_rom / commit_live_tune_to_rom.
//! New values come from `new_raws` for both targets, so they cannot differ.

use std::collections::HashSet;

use rt_comms::worker::WorkerCommand;
use rt_core::mapops::{self, Op, Rect};
use rt_core::maps::{TableDef, eval_formula};
use serde_json::{Value, json};

use crate::args::req_str;
use crate::hub::Session;
use crate::registry::{ecu_cell_addr, find_table, maybe_live_push, round2};

enum Edit {
    /// operation on engineering values
    Grid(Op, f64),
    /// step the raw stored value
    StepRaw(f64),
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
            "revert" => Edit::Revert,
            _ => return Err(format!("unknown op: {name}")),
        };
        Ok((name, edit))
    }
}

/// Explicit [[x,y],...] cells and/or a rect. A rect alone selects its whole
/// area; cells alone use their bounding box for interpolation.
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

/// New raw values as (cell index, raw) pairs, computed before anything is
/// written so a bad conversion formula cannot leave a half-applied edit.
/// Cells without a finite result are skipped. Revert has no new values:
/// each target restores its own original bytes.
fn new_raws(
    edit: &Edit,
    sel: &Selection,
    t: &TableDef,
    scale: usize,
    raws: &[f64],
) -> Result<Vec<(usize, f64)>, String> {
    let cells = sel.cells(t.sizex, t.sizey);
    let mut out = match edit {
        Edit::Revert => Vec::new(),
        Edit::StepRaw(step) => cells.iter().map(|&i| (i, raws[i] + step)).collect(),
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
    out.retain(|(_, raw)| raw.is_finite());
    Ok(out)
}

/// First few resulting cells, in engineering units as they read back.
fn sample(t: &TableDef, scale: usize, stored: impl Iterator<Item = (usize, f64)>) -> Vec<Value> {
    stored
        .take(4)
        .map(|(i, raw)| {
            let eng = eval_formula(&t.scaling(scale).expr, raw).unwrap_or(f64::NAN);
            json!({"x": i % t.sizex, "y": i / t.sizex, "new": round2(eng)})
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
    let live_pushed = maybe_live_push(s, &*rs, t);
    let after = rs.doc.decode(t).map_err(|e| e.to_string())?;
    Ok(json!({"op": op, "target": "rom", "table": t.name.trim(),
              "applied": applied, "live_pushed_to_ram": live_pushed,
              "sample": sample(t, scale, cells.iter().map(|&i| (i, after.cells[i]))),
              "note": "in-memory; call save_rom to persist"}))
}

/// Patch the ECU's staged copy in place. The read-modify-write happens on
/// the bus thread; this call queues the deltas.
fn edit_ram(
    s: &Session,
    name: &str,
    op: &str,
    edit: &Edit,
    sel: &Selection,
    scale: usize,
) -> Result<Value, String> {
    let (t, ecu_addr, rom_bytes) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
        let tables = &rs.store.roms[rs.rom_def_idx].tables;
        let t = &tables[find_table(tables, name)?];
        let (ecu_addr, len) = ecu_cell_addr(rs, t)?;
        let rom_bytes = t.addr.and_then(|a| rs.doc.get(a, len)).map(|b| b.to_vec());
        (t.clone(), ecu_addr, rom_bytes)
    };
    let tname = t.name.trim();
    let scale = scale.min(t.scalings.len().saturating_sub(1));
    let rt = s.worker.ramtune.load_full();
    let entry = rt
        .tables
        .iter()
        .find(|x| x.rom_addr == ecu_addr)
        .ok_or_else(|| format!("{tname} is not registered in the RAM live-tune window"))?;
    if !entry.allocated {
        return Err(format!(
            "{tname} has no RAM slot (ramtune_load_table first)"
        ));
    }
    let base = entry
        .staged
        .as_ref()
        .or(entry.live.as_ref())
        .ok_or_else(|| format!("{tname} has no staged/live bytes on the ECU"))?;
    let (sx, sy, n) = (t.sizex, t.sizey, t.st.size());
    if base.len() != sx * sy * n {
        return Err(format!("staged bytes {} != {sx}x{sy}x{n}", base.len()));
    }
    let cells: Vec<(usize, Vec<u8>)> = if matches!(edit, Edit::Revert) {
        let rom = rom_bytes.ok_or("table not addressable in the ROM; cannot revert")?;
        sel.cells(sx, sy)
            .into_iter()
            .map(|i| (i, rom[i * n..i * n + n].to_vec()))
            .collect()
    } else {
        let raws: Vec<f64> = base
            .chunks_exact(n)
            .map(|b| t.st.decode(b, t.endian))
            .collect();
        new_raws(edit, sel, &t, scale, &raws)?
            .into_iter()
            .map(|(i, raw)| (i, t.st.encode(raw, t.endian)))
            .collect()
    };
    if cells.is_empty() {
        return Err("op produced no writable cells (check value / scale conversion)".into());
    }
    let applied = cells.len();
    let sample = sample(
        &t,
        scale,
        cells.iter().map(|(i, b)| (*i, t.st.decode(b, t.endian))),
    );
    s.command(WorkerCommand::RamTunePatchCells {
        rom_addr: ecu_addr,
        patches: cells.into_iter().map(|(i, b)| (i * n, b)).collect(),
    });
    Ok(json!({"op": op, "target": "ram", "table": tname,
              "applied": applied, "queued": true, "sample": sample,
              "note": "staged on the ECU next bus cycle; ROM not changed (copy_ram_table_to_rom to bring back)"}))
}
