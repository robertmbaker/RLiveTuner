//! Shared Editor/MCP ROM comparison; never mutates the live ROM or writes the ECU.
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use rt_comms::worker::{FLASH_COMPARE_END, FLASH_COMPARE_MAX_BYTES, WorkerCommand};
use rt_core::{
    maps::{AxisDef, RomDef, RomDoc, TableData, TableDef, eval_formula, load_defs_for_rom},
    tunestore::Store,
};
use serde_json::{Value, json};

use crate::hub::Session;

struct Revision {
    doc: RomDoc,
    def: RomDef,
    label: String,
}

fn revision(
    s: &Session,
    source: &Value,
    base: bool,
    open: Option<&(RomDoc, RomDef)>,
) -> Result<Revision, String> {
    if source.is_null() {
        let (mut doc, def) = open
            .cloned()
            .ok_or("no ROM open; specify both comparison sources")?;
        let role = if base {
            "opened baseline"
        } else {
            "open ROM (current)"
        };
        let label = format!(
            "{role}: {}",
            doc.path
                .as_deref()
                .map_or_else(|| "<in-memory>".into(), |p| p.display().to_string())
        );
        if base {
            doc.image.clone_from(&doc.orig);
        }
        return Ok(Revision { doc, def, label });
    }
    let defs = source["defs_path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("defs_path required for a file or archive source")?;
    let (path, archived_label) = match (
        source["rom_path"].as_str(),
        source["vehicle_id"].as_str(),
        source["revision_id"].as_str(),
    ) {
        (Some(path), None, None) if !path.is_empty() => (path.into(), None),
        (None, Some(vehicle), Some(revision)) => {
            if vehicle.is_empty()
                || !vehicle
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err("invalid vehicle_id".into());
            }
            let root = s.store_root.lock().unwrap().clone();
            let store = Store::open_existing(&root).map_err(|e| e.to_string())?;
            let rev = store
                .list_tunes(vehicle)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|r| r.id == revision)
                .ok_or_else(|| format!("no archived revision {revision} for {vehicle}"))?;
            let path = store.tune_path(vehicle, &rev);
            if Store::hash_file(&path) != (rev.sha256, rev.size) {
                return Err(format!(
                    "archived revision {revision} is missing or its stored hash/size does not match"
                ));
            }
            (
                path,
                Some(format!("{} (archived revision {})", rev.label, rev.id)),
            )
        }
        _ => return Err("give either rom_path or both vehicle_id and revision_id".into()),
    };
    let doc = RomDoc::load(&path).map_err(|e| e.to_string())?;
    let store = load_defs_for_rom(Path::new(defs), &doc).map_err(|e| e.to_string())?;
    let idx = store
        .match_rom(&doc)
        .ok_or("no definitions match the ROM")?;
    let def = store
        .roms
        .into_iter()
        .nth(idx)
        .ok_or("missing matched definition")?;
    if let (Some(addr), Some(id)) = (def.id_addr, def.id_string.as_deref())
        && !id.is_empty()
        && doc.get(addr, id.len()) != Some(id.as_bytes())
    {
        return Err(format!(
            "definition {} does not match the ROM calibration ID in {}",
            def.xmlid,
            path.display()
        ));
    }
    Ok(Revision {
        doc,
        def,
        label: archived_label.unwrap_or_else(|| path.display().to_string()),
    })
}

pub fn revisions(s: &Session, args: &Value) -> Result<Value, String> {
    let open = if args["before"].is_null() || args["after"].is_null() {
        s.rom
            .lock()
            .unwrap()
            .as_ref()
            .map(|rs| (rs.doc.clone(), rs.store.roms[rs.rom_def_idx].clone()))
    } else {
        None
    };
    let a = revision(s, &args["before"], true, open.as_ref())?;
    let b = revision(s, &args["after"], false, open.as_ref())?;
    let selected = optional_table(args)?;
    let scale = scale_index(args)?;
    let mut names = BTreeMap::<String, (Option<&TableDef>, Option<&TableDef>)>::new();
    for t in &a.def.tables {
        names.entry(t.name.trim().to_lowercase()).or_default().0 = Some(t);
    }
    for t in &b.def.tables {
        names.entry(t.name.trim().to_lowercase()).or_default().1 = Some(t);
    }
    let mut tables = Vec::new();
    let mut detail = None;
    for (key, (ta, tb)) in names {
        let wanted = selected.as_ref().is_some_and(|name| *name == key);
        let definition_changed = ta != tb;
        let usable = |t: &&TableDef, doc| usable_table(t, doc);
        let ra = ta.filter(|t| usable(t, &a.doc));
        let rb = tb.filter(|t| usable(t, &b.doc));
        let raw_equal = match (ra, rb) {
            (Some(ta), Some(tb)) => {
                let spans_a = RomDoc::table_span(ta);
                let spans_b = RomDoc::table_span(tb);
                spans_a.len() == spans_b.len()
                    && spans_a
                        .iter()
                        .zip(&spans_b)
                        .all(|(&(aa, al), &(ba, bl))| a.doc.get(aa, al) == b.doc.get(ba, bl))
            }
            (None, None) => true,
            _ => false,
        };
        if !wanted && !definition_changed && raw_equal {
            continue;
        }
        let name = ta.or(tb).unwrap().name.trim();
        let comparison = match (ra, rb) {
            (Some(ta), Some(tb)) => table_delta(&a.doc, ta, &b.doc, tb, scale, wanted)?,
            _ => json!({"status": match (ta, tb) {
                (None, _) => "added",
                (_, None) => "removed",
                _ => "unavailable",
            }}),
        };
        tables.push(json!({"name":name,"definition_changed":definition_changed,"raw_changed":!raw_equal,
            "status":comparison["status"],"changed_cells":comparison["changed_cells"],"axes_changed":comparison["axes_changed"]}));
        if wanted {
            let describe = |t: &TableDef| {
                json!({"offset":t.addr,"width":t.sizex,"height":t.sizey,
                "category":t.category,"units":t.scaling(scale).units,"formula":t.scaling(scale).expr,
                "storage":format!("{:?} {:?}", t.st, t.endian)})
            };
            detail = Some(json!({"table":name,"definition_changed":definition_changed,
                "before_definition":ta.map(describe),"after_definition":tb.map(describe)}));
            detail
                .as_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .extend(comparison.as_object().unwrap().clone());
        }
    }
    if selected.is_some() && detail.is_none() {
        return Err("no exact matching table name in either definition".into());
    }
    let image = |r: &Revision| {
        json!({"label":r.label,"xmlid":r.def.xmlid,"calibration_id":r.def.id_string,
        "origin":r.doc.origin,"length":r.doc.image.len()})
    };
    Ok(
        json!({"before":image(&a),"after":image(&b),"table_count":tables.len(),"tables":tables,"detail":detail}),
    )
}

fn optional_table(args: &Value) -> Result<Option<String>, String> {
    args.get("table")
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_lowercase)
                .ok_or_else(|| "table must be a non-empty exact table name".into())
        })
        .transpose()
}

fn scale_index(args: &Value) -> Result<usize, String> {
    match args.get("scale_idx") {
        None => Ok(0),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "scale_idx must be a non-negative integer".into()),
    }
}

fn usable_table(t: &TableDef, doc: &RomDoc) -> bool {
    t.sizex
        .checked_mul(t.sizey)
        .is_some_and(|n| (1..=16_384).contains(&n))
        && t.complete()
        && t.fits(doc)
}

fn engineering(raw: f64, expr: &str) -> Option<f64> {
    let value = if expr.trim().is_empty() {
        raw
    } else {
        eval_formula(expr, raw).ok()?
    };
    value.is_finite().then_some(value)
}

fn difference(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    a.zip(b).map(|(a, b)| b - a).filter(|v| v.is_finite())
}

fn axis(values: &[f64], def: Option<&AxisDef>) -> Vec<Option<f64>> {
    let expression = def.map_or("", |d| d.scaling.expr.as_str());
    values.iter().map(|&v| engineering(v, expression)).collect()
}

fn table_delta(
    a: &RomDoc,
    ta: &TableDef,
    b: &RomDoc,
    tb: &TableDef,
    scale: usize,
    detail: bool,
) -> Result<Value, String> {
    if (ta.sizex, ta.sizey, ta.kind) != (tb.sizex, tb.sizey, tb.kind) {
        return Ok(json!({"status":"shape_mismatch"}));
    }
    let sa = ta.scaling(scale);
    let sb = tb.scaling(scale);
    if sa.units.trim() != sb.units.trim() {
        return Ok(
            json!({"status":"unit_mismatch","before_units":sa.units,"after_units":sb.units}),
        );
    }
    let TableData {
        cells: ac,
        x: ax,
        y: ay,
    } = a.decode(ta).map_err(|e| e.to_string())?;
    let TableData {
        cells: bc,
        x: bx,
        y: by,
    } = b.decode(tb).map_err(|e| e.to_string())?;
    let (ax, ay, bx, by) = (
        axis(&ax, ta.x.as_ref()),
        axis(&ay, ta.y.as_ref()),
        axis(&bx, tb.x.as_ref()),
        axis(&by, tb.y.as_ref()),
    );
    let axis_units = |t: &TableDef| {
        [
            t.x.as_ref().map(|a| a.scaling.units.clone()),
            t.y.as_ref().map(|a| a.scaling.units.clone()),
        ]
    };
    let (au, bu) = (axis_units(ta), axis_units(tb));
    let axes_changed = ax != bx || ay != by || au != bu;
    let (mut changed, mut unavailable, mut max_abs_delta) = (0, 0, 0.0_f64);
    let mut cells = Vec::new();
    for (i, (a, b)) in ac.into_iter().zip(bc).enumerate() {
        let (a, b) = (engineering(a, &sa.expr), engineering(b, &sb.expr));
        let delta = difference(a, b);
        match delta {
            Some(d) if d != 0.0 => {
                changed += 1;
                max_abs_delta = max_abs_delta.max(d.abs());
            }
            None => unavailable += 1,
            _ => {}
        }
        if detail {
            cells.push(json!({"x":i%ta.sizex,"y":i/ta.sizex,"before":a,"after":b,"delta":delta}));
        }
    }
    let mut out = json!({"status":"comparable","units":sa.units,"width":ta.sizex,"height":ta.sizey,
        "changed_cells":changed,"unavailable_cells":unavailable,"max_abs_delta":max_abs_delta,"axes_changed":axes_changed});
    if detail {
        out["cells"] = json!(cells);
        out["axes"] =
            json!({"before":{"x":ax,"y":ay,"units":au},"after":{"x":bx,"y":by,"units":bu}});
    }
    Ok(out)
}

/// What `ecu_flash` compares: the open ROM, and where to look in it.
struct FlashTarget {
    doc: RomDoc,
    /// The calibration ID the ECU must report: its flash address and bytes.
    id: (u32, Vec<u8>),
    table: Option<TableDef>,
    /// File offset and length of each stretch.
    spans: Vec<(u32, usize)>,
}

impl FlashTarget {
    /// The table named `selected`, or the byte range in `args`.
    fn in_open_rom(s: &Session, selected: Option<&str>, args: &Value) -> Result<Self, String> {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open")?;
        let rd = &rs.store.roms[rs.rom_def_idx];
        let (addr, token) = rd
            .id_addr
            .zip(rd.id_string.as_deref())
            .ok_or("open ROM definition has no internal calibration ID")?;
        if !(1..=56).contains(&token.len())
            || rs.doc.get(addr, token.len()) != Some(token.as_bytes())
        {
            return Err(
                "open ROM does not contain the definition's internal calibration ID".into(),
            );
        }
        let id = (
            rs.doc
                .origin
                .checked_add(addr)
                .ok_or("calibration address overflow")?,
            token.as_bytes().to_vec(),
        );
        let (table, spans) = if let Some(name) = selected {
            if args.get("offset").is_some() || args.get("length").is_some() {
                return Err("choose table or offset and length, not both".into());
            }
            let t = rd
                .tables
                .iter()
                .find(|t| t.name.trim().to_lowercase() == name)
                .ok_or("no exact matching table name in the open ROM")?;
            if !usable_table(t, &rs.doc) {
                return Err("table is not fully defined inside the open ROM".into());
            }
            (Some(t.clone()), RomDoc::table_span(t))
        } else {
            let offset = args["offset"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("offset must be a non-negative integer file offset")?;
            let len = args["length"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("length must be a positive integer")?;
            (None, vec![(offset, len)])
        };
        Ok(Self {
            doc: rs.doc.clone(),
            id,
            table,
            spans: merge_spans(spans)?,
        })
    }

    /// Each span's flash address, checked against the ROM and the range the
    /// comparison may read.
    fn flash_spans(&self) -> Result<Vec<(u32, usize)>, String> {
        self.spans
            .iter()
            .map(|&(offset, len)| {
                let addr = self
                    .doc
                    .origin
                    .checked_add(offset)
                    .ok_or("flash address overflow")?;
                if addr
                    .checked_add(len as u32)
                    .is_none_or(|end| end > FLASH_COMPARE_END)
                    || self.doc.get(offset, len).is_none()
                {
                    return Err(
                        "comparison span outside the open ROM or supported low flash range".into(),
                    );
                }
                Ok((addr, len))
            })
            .collect()
    }
}

/// Some definitions alias cells/axes. Count/read each address once without
/// touching the gap between distinct table components.
fn merge_spans(mut spans: Vec<(u32, usize)>) -> Result<Vec<(u32, usize)>, String> {
    let size_error = || format!("comparison must cover 1–{FLASH_COMPARE_MAX_BYTES} bytes");
    if spans.iter().any(|&(offset, len)| {
        !(1..=FLASH_COMPARE_MAX_BYTES).contains(&len) || offset.checked_add(len as u32).is_none()
    }) {
        return Err(size_error());
    }
    spans.sort_unstable();
    let mut unique: Vec<(u32, usize)> = Vec::new();
    for (offset, len) in spans {
        if let Some((last, count)) = unique.last_mut() {
            let end = *last + *count as u32;
            if offset <= end {
                *count = (end.max(offset + len as u32) - *last) as usize;
                continue;
            }
        }
        unique.push((offset, len));
    }
    if unique.iter().map(|&(_, len)| len).sum::<usize>() > FLASH_COMPARE_MAX_BYTES {
        return Err(size_error());
    }
    Ok(unique)
}

/// Read `spans` from the connected ECU, which must report `rom_id`.
fn read_flash(
    s: &Session,
    rom_id: (u32, Vec<u8>),
    spans: Vec<(u32, usize)>,
) -> Result<Vec<Vec<u8>>, String> {
    if !s.worker.status.load().connected {
        return Err("no ECU connected".into());
    }
    let (reply, recv) = std::sync::mpsc::channel();
    let budget = Duration::from_secs(12);
    s.worker
        .send(WorkerCommand::ReadFlashSpans {
            expected_rom_id: rom_id,
            spans,
            deadline: Instant::now() + budget,
            reply,
        })
        .map_err(|e| e.to_string())?;
    recv.recv_timeout(budget)
        .map_err(|e| format!("ECU flash comparison did not complete: {e}"))?
        .map_err(|e| e.to_string())
}

pub fn ecu_flash(s: &Session, args: &Value) -> Result<Value, String> {
    const MAX_SAMPLES: usize = 128;
    let selected = optional_table(args)?;
    let scale = scale_index(args)?;
    let target = FlashTarget::in_open_rom(s, selected.as_deref(), args)?;
    let FlashTarget { doc, table, .. } = &target;
    let flash = target.flash_spans()?;
    let readback = read_flash(s, target.id.clone(), flash.clone())?;
    // the open ROM with the ECU's bytes in the table, to compare as a table
    let mut ecu = table.as_ref().map(|_| doc.clone());
    let mut mismatches = Vec::new();
    let (mut count, mut bytes_compared) = (0, 0);
    for ((&(offset, len), (addr, _)), bytes) in target.spans.iter().zip(&flash).zip(readback) {
        bytes_compared += len;
        let pairs = doc.get(offset, len).unwrap().iter().zip(&bytes);
        for (i, (&before, &after)) in pairs.enumerate().filter(|(_, (a, b))| a != b) {
            count += 1;
            if mismatches.len() < MAX_SAMPLES {
                let i = i as u32;
                mismatches.push(json!({
                    "offset": offset + i, "address": addr + i, "rom": before, "ecu": after,
                }));
            }
        }
        if let Some(ecu) = &mut ecu {
            ecu.image[offset as usize..offset as usize + len].copy_from_slice(&bytes);
        }
    }
    let detail = match (table, ecu) {
        (Some(t), Some(ecu)) => Some(table_delta(doc, t, &ecu, t, scale, true)?),
        _ => None,
    };
    let spans: Vec<_> = target
        .spans
        .iter()
        .zip(&flash)
        .map(|((offset, len), (address, _))| json!({"offset": offset, "address": address, "length": len}))
        .collect();
    Ok(json!({
        "status": if count == 0 { "match" } else { "different" },
        "rom_path": doc.path,
        "calibration_id": String::from_utf8_lossy(&target.id.1),
        "table": table.as_ref().map(|t| t.name.trim()),
        "spans": spans,
        "bytes_compared": bytes_compared,
        "different_bytes": count,
        "sample_truncated": count > MAX_SAMPLES,
        "mismatches": mismatches,
        "detail": detail,
    }))
}
