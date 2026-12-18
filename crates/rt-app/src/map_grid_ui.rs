//! One map table: its grid, controls, edits and live tracing.

use egui::{Color32, Stroke, Ui};
use serde_json::json;

use rt_agent::registry;
use rt_comms::worker::WorkerCommand;
use rt_core::maps::eval_formula;

use super::{RtApp, fmt};
use crate::theme;

/// owned snapshot of everything a map grid needs (see RtApp::grid_snapshot)
pub(super) struct Grid {
    pub(super) ti: usize,
    pub(super) name: String,
    pub(super) addr: String,
    /// 24-bit ECU flash address of the cell block (RAM-tune matching)
    pub(super) ecu_addr: u32,
    pub(super) sizex: usize,
    pub(super) sizey: usize,
    pub(super) scale_names: Vec<String>,
    pub(super) units: String,
    pub(super) x_label: String,
    pub(super) y_label: String,
    pub(super) x_name: String,
    pub(super) y_name: String,
    pub(super) x_eng: Vec<f64>,
    pub(super) y_eng: Vec<f64>,
    pub(super) x_txt: Vec<String>,
    pub(super) y_txt: Vec<String>,
    pub(super) cell_txt: Vec<String>,
    pub(super) cell_eng: Vec<f64>,
    pub(super) cell_edited: Vec<bool>,
    pub(super) heat_min: f64,
    pub(super) heat_max: f64,
    /// table is loaded in the ECU RAM live-tune window (has bytes)
    pub(super) ram_avail: bool,
    /// this grid snapshot was built from the RAM staged copy
    pub(super) from_ram: bool,
    /// ECU is currently executing this table from RAM
    pub(super) ram_active: bool,
}

/// uniform cell size for one map grid: monospace glyph width times the
/// longest text present in the grid (data cells AND both axis headers)
/// plus padding — every cell (including X/Y headers) gets that same
/// width, so nothing like "-12.71" clips mid-glyph.
pub(super) fn cell_metrics(ctx: &egui::Context, gd: &Grid) -> (f32, f32) {
    // egui 0.37: styles are per-theme on the Context (ctx.style() is gone)
    let fid = ctx.style_of(ctx.theme()).text_styles[&egui::TextStyle::Monospace].clone();
    let char_w = ctx.fonts_mut(|f| f.glyph_width(&fid, '0'));
    let line_h = ctx.fonts_mut(|f| f.row_height(&fid));
    // measure the ACTUAL rendered width of every text in this grid
    // (data cells AND both axis headers) instead of char-count x '0'
    // glyph width: '-', '.', digits etc. can render wider than '0' in
    // the mono face's metrics, which silently clipped the last glyph
    // of labels like "-12.76" when padding came from character counts.
    let mut char_cache: std::collections::HashMap<char, f32> = Default::default();
    let mut text_w = 6.0f32 * char_w; // never narrower than a bare "0.000"
    for t in gd
        .x_txt
        .iter()
        .chain(gd.y_txt.iter())
        .chain(gd.cell_txt.iter())
    {
        let w: f32 = t
            .chars()
            .map(|c| {
                *char_cache.entry(c).or_insert_with_key(|c| {
                    let c = *c;
                    ctx.fonts_mut(|f| f.glyph_width(&fid, c))
                })
            })
            .sum();
        text_w = text_w.max(w);
    }
    // +16: TextEdit frame margins + caret slot + centered-align slack —
    // 10 was leaving ~1px per side, so the final glyph of the widest
    // label sat exactly on the cell edge and lost its last column of
    // pixels. 16 keeps cells still compact but never clips.
    let cell_w = (text_w + 16.0).clamp(44.0, 150.0);
    let cell_h = (line_h + 4.0).max(18.0);
    (cell_w, cell_h)
}

/// ideal initial size for a pop-out map window (grid extent from the
/// measured cell metrics + estimated chrome; clamped to the monitor).
pub(super) fn fit_map_window(ctx: &egui::Context, gd: &Grid) -> egui::Vec2 {
    let (cw, ch) = cell_metrics(ctx, gd);
    let grid_w = (gd.sizex + 1) as f32 * cw + gd.sizex as f32 * 2.0;
    let grid_h = (gd.sizey + 1) as f32 * ch + gd.sizey as f32 * 2.0;
    let monitor = crate::window_placement::available_inner(ctx);
    // margins + scrollbar + slack; eframe clamps to the monitor anyway,
    // so cap here and let the chrome math below see the REAL width
    let w = (grid_w + 96.0).max(640.0).min((monitor.x - 30.0).max(1.0));
    let inner_w = (w - 40.0).max(1.0);
    let toolbar_rows = (1150.0 / inner_w).ceil().max(1.0); // natural toolbar width
    let help_rows = (560.0 / inner_w).ceil().max(1.0); // "cells in eng units…" line
    let chrome = 30.0 // heading row
        + 22.0 // axis captions row
        + 16.0 * help_rows
        + 24.0 * toolbar_rows
        + 24.0 // selection/trace status + separators
        + 20.0 // panel margins
        + 12.0; // scrollbar allowance
    egui::vec2(
        w,
        (grid_h + chrome)
            .max(420.0)
            .min((monitor.y - 20.0).max(1.0)),
    )
}

pub(super) fn heat_tint(t: f64) -> Color32 {
    let (a, b, f) = if t < 0.5 {
        ([0x2cu8, 0x6b, 0xb0], [0xdb, 0xb5, 0x3a], (t * 2.0) as f32)
    } else {
        (
            [0xdbu8, 0xb5, 0x3a],
            [0xd6, 0x53, 0x3f],
            ((t - 0.5) * 2.0) as f32,
        )
    };
    let lerp = |x: u8, y: u8| (x as f32 * (1.0 - f) + y as f32 * f) as u8;
    Color32::from_rgb(lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2]))
}

/// readable text color over a heat fill: dark on bright, light on dark
pub(super) fn heat_text(fill: Color32) -> Color32 {
    let (r, g, b, _) = fill.to_tuple();
    let lum = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0;
    if lum > 0.55 {
        Color32::from_rgb(0x14, 0x14, 0x14)
    } else {
        Color32::from_rgb(0xF2, 0xF2, 0xF2)
    }
}

// TextEdit owns cursor state, not the string. Keep only the active draft
// across redraws, and never carry it across a source/scale/value change.
pub(super) fn map_field(
    ui: &mut Ui,
    id: egui::Id,
    value: &str,
    size: [f32; 2],
    style: impl FnOnce(egui::TextEdit<'_>) -> egui::TextEdit<'_>,
) -> (egui::Response, Option<String>) {
    let id = id.with(value);
    let frame = ui.ctx().cumulative_frame_nr();
    let mut text = ui
        .data_mut(|data| data.remove_temp::<(u64, String)>(id))
        .filter(|(last, _)| frame.saturating_sub(*last) <= 1)
        .map_or_else(|| value.to_owned(), |(_, draft)| draft);
    let edit = egui::TextEdit::singleline(&mut text)
        .id(id)
        .font(egui::TextStyle::Monospace)
        .align(egui::Align2::CENTER_CENTER);
    let response = ui.add_sized(size, style(edit));
    if response.gained_focus() && !response.changed() {
        let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::select_all_str(&text)));
        state.store(ui.ctx(), id);
    }
    if response.lost_focus() && text != value && !ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return (response, Some(text));
    }
    if response.has_focus() && text != value {
        ui.data_mut(|data| data.insert_temp(id, (frame, text)));
    }
    (response, None)
}

impl RtApp {
    pub(super) fn open_map(&mut self, ctx: &egui::Context, index: usize) {
        self.table_sel = Some(index);
        if self.open_maps.contains(&index) {
            let id = egui::ViewportId::from_hash_of(("mapwin", index));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
        } else {
            self.open_maps.push(index);
        }
    }

    /// owned snapshot of everything a map grid needs; the rom lock is held
    /// only for the snapshot, commits re-take it. Cells come from the ROM
    /// image, or from the ECU's staged RAM copy when this table's grid is
    /// toggled to RAM view (and the table is loaded in the RAM window).
    pub(super) fn grid_snapshot(&self, ti: usize) -> Option<Grid> {
        let g = self.session.rom.lock().unwrap();
        let rs = g.as_ref()?;
        let rd = &rs.store.roms[rs.rom_def_idx];
        let t = rd.tables.get(ti)?;
        let d = rs.doc.decode(t).ok()?;
        let si = (*self.scale_sel.get(&ti).unwrap_or(&0)).min(t.scalings.len().saturating_sub(1));
        let sc = t.scaling(si);
        let fmtv = |v: f64| -> String {
            if !v.is_finite() {
                "—".into()
            } else if v == v.round() && v.abs() < 1e7 {
                format!("{}", v as i64)
            } else {
                format!("{v:.3}")
            }
        };
        let addr = t.addr.unwrap();
        let ecu_addr = (rs.doc.origin + addr) & 0x00FF_FFFF;
        let n = t.st.size();
        let count = t.sizex * t.sizey;
        // RAM live-tune slot for this table (drives RAM view + buttons)
        let rt = self.session.worker.ramtune.load_full();
        let slot = rt.tables.iter().find(|x| x.rom_addr == ecu_addr);
        let staged = slot.and_then(|s| s.staged.clone().or_else(|| s.live.clone()));
        let ram_avail = staged
            .as_ref()
            .map(|b| b.len() == count * n)
            .unwrap_or(false);
        let from_ram = *self.grid_ram.get(&ti).unwrap_or(&false) && ram_avail;
        let active = slot.map(|s| s.active).unwrap_or(false);
        let (cell_edited, cell_eng): (Vec<bool>, Vec<f64>) = if from_ram {
            let b = staged.unwrap();
            let romb = rs
                .doc
                .get(addr, count * n)
                .map(|v| v.to_vec())
                .unwrap_or_default();
            let edited = (0..count)
                .map(|i| !romb.is_empty() && b[i * n..i * n + n] != romb[i * n..i * n + n])
                .collect();
            let eng = (0..count)
                .map(|i| {
                    let raw = t.st.decode(&b[i * n..i * n + n], t.endian);
                    eval_formula(&sc.expr, raw).unwrap_or(f64::NAN)
                })
                .collect();
            (edited, eng)
        } else {
            let edited = (0..count)
                .map(|i| rs.doc.edited.contains(&(addr + i as u32 * n as u32)))
                .collect();
            let eng = d
                .cells
                .iter()
                .map(|v| eval_formula(&sc.expr, *v).unwrap_or(f64::NAN))
                .collect();
            (edited, eng)
        };
        // axis captions straight from the defs' axis <scaling name= units=>
        let ax_label = |ax: Option<&rt_core::maps::AxisDef>, fallback: &str| -> String {
            match ax {
                Some(a) => {
                    let n = if a.name.trim().is_empty() {
                        fallback
                    } else {
                        a.name.trim()
                    };
                    let u = a.scaling.units.trim();
                    if u.is_empty() {
                        n.to_string()
                    } else {
                        format!("{n} ({u})")
                    }
                }
                None => fallback.to_string(),
            }
        };
        // axis engineering values (map tracing maps live params to cursor)
        let ax_eng = |ax: Option<&rt_core::maps::AxisDef>, vals: &[f64]| -> Vec<f64> {
            vals.iter()
                .map(|v| {
                    ax.and_then(|a| eval_formula(&a.scaling.expr, *v).ok())
                        .unwrap_or(f64::NAN)
                })
                .collect()
        };
        let ax_name = |ax: Option<&rt_core::maps::AxisDef>| -> String {
            ax.map(|a| a.name.trim().to_string()).unwrap_or_default()
        };
        let x_eng = ax_eng(t.x.as_ref(), &d.x);
        let y_eng = ax_eng(t.y.as_ref(), &d.y);
        let mut heat_min = f64::INFINITY;
        let mut heat_max = f64::NEG_INFINITY;
        for v in &cell_eng {
            if v.is_finite() {
                heat_min = heat_min.min(*v);
                heat_max = heat_max.max(*v);
            }
        }
        Some(Grid {
            ti,
            name: t.name.trim().to_string(),
            addr: format!("{addr:#x}"),
            ecu_addr,
            sizex: t.sizex,
            sizey: t.sizey,
            scale_names: t
                .scalings
                .iter()
                .map(|s| format!("{} · {}", s.name, s.units))
                .collect(),
            units: sc.units.clone(),
            x_label: ax_label(t.x.as_ref(), "X axis"),
            y_label: ax_label(t.y.as_ref(), "Y axis"),
            x_name: ax_name(t.x.as_ref()),
            y_name: ax_name(t.y.as_ref()),
            x_eng: x_eng.clone(),
            y_eng: y_eng.clone(),
            x_txt: x_eng.iter().map(|v| fmtv(*v)).collect(),
            y_txt: y_eng.iter().map(|v| fmtv(*v)).collect(),
            cell_txt: cell_eng.iter().map(|v| fmtv(*v)).collect(),
            cell_edited,
            cell_eng,
            heat_min,
            heat_max,
            ram_avail,
            from_ram,
            ram_active: active,
        })
    }

    pub(super) fn map_controls(&mut self, ui: &mut Ui, gd: &Grid, cur_si: usize, surface: bool) {
        ui.horizontal_wrapped(|ui| {
            if gd.sizex > 1 && gd.sizey > 1 {
                let view = self.surfaces.entry(gd.ti).or_default();
                ui.selectable_value(&mut view.enabled, false, "Grid");
                ui.selectable_value(&mut view.enabled, true, "3D Surface")
                    .on_hover_text("Rotate, zoom and inspect this map in 3D");
                ui.separator();
            } else {
                ui.add_enabled(false, egui::Button::new("3D Surface"))
                    .on_disabled_hover_text("Requires at least two rows and two columns");
            }
            ui.heading(&gd.name);
            ui.colored_label(
                theme::MUTED,
                format!("{} · {}x{}", gd.addr, gd.sizex, gd.sizey),
            );
            if gd.scale_names.len() > 1 {
                egui::ComboBox::from_id_salt(("map_scale", gd.ti))
                    .selected_text(
                        gd.scale_names
                            .get(cur_si)
                            .cloned()
                            .unwrap_or_else(|| "?".into()),
                    )
                    .show_ui(ui, |ui| {
                        let cur = self.scale_sel.entry(gd.ti).or_insert(0);
                        for (i, s) in gd.scale_names.iter().enumerate() {
                            ui.selectable_value(cur, i, s);
                        }
                    });
            } else {
                ui.colored_label(theme::MUTED, &gd.units);
            }
            if gd.ram_avail {
                let to_ram = !gd.from_ram;
                let lbl = if gd.from_ram {
                    "view: RAM"
                } else {
                    "view: ROM"
                };
                if ui
                    .button(lbl)
                    .on_hover_text(
                        "toggle this grid between the ROM image and the ECU's live RAM copy\n\
                         (edits in RAM view stage straight to the running ECU)",
                    )
                    .clicked()
                {
                    self.grid_ram.insert(gd.ti, to_ram);
                    self.sel.remove(&gd.ti);
                    self.editor_note = format!(
                        "{}: grid now shows {}",
                        gd.name,
                        if to_ram {
                            "ECU RAM (staged)"
                        } else {
                            "the ROM image"
                        }
                    );
                }
            }
        });
        if surface {
            self.surfaces.get_mut(&gd.ti).unwrap().controls(ui, gd);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            // MerpMod RAM live-tune: state chip + actions for this table
            {
                let rt = self.session.worker.ramtune.load_full();
                let slot = rt.tables.iter().find(|x| x.rom_addr == gd.ecu_addr);
                let (allocated, active) = slot
                    .map(|s| (s.allocated, s.active))
                    .unwrap_or((false, false));
                let loading = self.ram_loading.contains_key(&gd.ecu_addr);
                if loading {
                    // right-to-left: renders visually as [Loading…] [spinner] loading to RAM…
                    // matching the ROM-open spinner look and feel
                    ui.colored_label(theme::MUTED, "loading to RAM…");
                    ui.spinner();
                    ui.add_enabled(false, egui::Button::new("Loading…"));
                } else {
                    if active {
                        ui.colored_label(theme::GOOD, "▶ running from RAM");
                    } else if allocated {
                        ui.colored_label(theme::WARN, "■ in RAM (from ROM)");
                    }
                    if !allocated {
                        if ui.button("Load to RAM").clicked() {
                            match registry::call(
                                &self.session,
                                "ramtune_load_table",
                                &json!({"name": gd.name}),
                                "ui",
                            ) {
                                Ok(_) => {
                                    let (reply, recv) = std::sync::mpsc::channel();
                                    let _ = self
                                        .session
                                        .worker
                                        .send(WorkerCommand::RamTuneBarrier { reply });
                                    self.ram_loading.insert(gd.ecu_addr, recv);
                                    self.editor_note =
                                        format!("{}: register + allocate queued", gd.name);
                                }
                                Err(e) => self.editor_note = format!("load to RAM: {e}"),
                            }
                        }
                    } else {
                        if ui
                            .button(if active {
                                "Stop RAM run"
                            } else {
                                "Run from RAM"
                            })
                            .clicked()
                        {
                            let tool = if active {
                                "ramtune_disable"
                            } else {
                                "ramtune_enable"
                            };
                            match registry::call(
                                &self.session,
                                tool,
                                &json!({"name": gd.name}),
                                "ui",
                            ) {
                                Ok(_) => {
                                    self.editor_note = format!("{}: RAM-run toggle queued", gd.name)
                                }
                                Err(e) => self.editor_note = format!("{tool}: {e}"),
                            }
                        }
                        if !active && ui.button("Release").clicked() {
                            let _ = registry::call(
                                &self.session,
                                "ramtune_release",
                                &json!({"name": gd.name}),
                                "ui",
                            );
                            self.editor_note = format!("{}: slot release queued", gd.name);
                        }
                    }
                    if let Some(err) = rt.last_error.as_deref() {
                        ui.colored_label(theme::BAD, format!("RAM tune: {err}"));
                    }
                }
            }
            if ui.button("Revert table").clicked() {
                let args = json!({"name": gd.name});
                let _ = registry::call(&self.session, "revert_map_table", &args, "ui");
                self.editor_note = format!("reverted {}", gd.name);
            }
        });
        // axis captions (what the row/column headers mean), from the defs
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(theme::GOOD, format!("X → {}", gd.x_label));
            ui.separator();
            ui.colored_label(theme::GOOD, format!("Y ↓ {}", gd.y_label));
        });
        ui.colored_label(
            theme::MUTED,
            "cells in engineering units — type a value, Enter or Tab/click-away commits; axes editable too; shading = low (blue) → mid (yellow) → high (red)",
        );
        // ---- cell-operation toolbar over the current selection ----
        let selyx = self.sel.get(&gd.ti).copied();
        let has_sel = selyx.is_some();
        ui.horizontal_wrapped(|ui| {
            if let Some((y0, x0, y1, x1)) = selyx {
                ui.colored_label(
                    theme::ACCENT,
                    format!(
                        "sel {}x{} @({x0},{y0})–({x1},{y1})",
                        x1 - x0 + 1,
                        y1 - y0 + 1
                    ),
                );
            } else {
                ui.colored_label(theme::MUTED, "no selection — click a cell, shift+click extends");
            }
            ui.separator();
            if ui
                .add_enabled(has_sel, egui::Button::new("Revert"))
                .on_hover_text("restore selected cells from the original file (ROM) or ROM bytes (RAM view)")
                .clicked()
            {
                self.run_op(gd, "revert");
            }
            for (lbl, op, hint) in [
                ("Inc", "increment", "selected cells +1 engineering unit"),
                ("Dec", "decrement", "selected cells -1 engineering unit"),
                ("Inc raw", "increment_raw", "selected cells +1 in raw stored value (1 LSB)"),
                ("Dec raw", "decrement_raw", "selected cells -1 in raw stored value (1 LSB)"),
            ] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            ui.separator();
            ui.add_sized(
                [72.0, 18.0],
                egui::TextEdit::singleline(&mut self.op_value)
                    .hint_text("value")
                    .font(egui::TextStyle::Monospace),
            );
            for (lbl, op) in [("Set", "set"), ("Add", "add"), ("Mul", "multiply")] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(format!("{op} selected cells using the value field"))
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            ui.separator();
            for (lbl, op, hint) in [
                ("Interp ↔", "interp_horizontal", "linear fill across each selected row from the nearest outside cells"),
                ("Interp ↕", "interp_vertical", "linear fill down each selected column from the nearest outside cells"),
                ("Interp 2D", "interp_2d", "2D fill: single cell = mean of its orthogonal neighbours; area = bilinear from the selection corners"),
            ] {
                if ui
                    .add_enabled(has_sel, egui::Button::new(lbl))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.run_op(gd, op);
                }
            }
            if gd.ram_avail {
                ui.separator();
                if ui
                    .button("Copy RAM → ROM")
                    .on_hover_text(
                        "single operation: pull this table's current ECU RAM bytes and write\n\
                         them into the ROM model (Save ROM / new-file commit persists them)",
                    )
                    .clicked()
                {
                    match registry::call(
                        &self.session,
                        "copy_ram_table_to_rom",
                        &json!({"name": gd.name}),
                        "ui",
                    ) {
                        Ok(v) => self.editor_note = format!(
                            "{}: {} byte(s) copied ECU RAM → ROM model — Save ROM to persist",
                            gd.name,
                            v["bytes_changed"].as_u64().unwrap_or(0)
                        ),
                        Err(e) => self.editor_note = format!("copy RAM→ROM: {e}"),
                    }
                }
            }
            ui.separator();
            if ui
                .selectable_label(self.tracing, "Trace")
                .on_hover_text(
                    "map tracing: a cursor cell follows the live axis parameters (e.g. RPM/load);\n\
                     ▲/▼ (or arrow keys when no text box has focus) nudge that cell by the step",
                )
                .clicked()
            {
                self.tracing = !self.tracing;
                if !self.tracing {
                    self.trace_cell = None;
                }
            }
            if self.tracing {
                ui.add_sized(
                    [46.0, 18.0],
                    egui::TextEdit::singleline(&mut self.trace_step)
                        .hint_text("step")
                        .font(egui::TextStyle::Monospace),
                );
                if ui.button("▲").clicked() {
                    self.trace_bump(gd, 1.0);
                }
                if ui.button("▼").clicked() {
                    self.trace_bump(gd, -1.0);
                }
            }
        });
        if gd.from_ram {
            ui.colored_label(
                theme::WARN,
                "cells show the ECU's live RAM (staged) copy — edits go straight to the ECU; Copy RAM → ROM brings them into the ROM image",
            );
        }
        // ---- map tracing status: cursor follows the live axis params ----
        if self.tracing {
            match self.trace_cursor(gd) {
                Some((cx, cy)) => {
                    self.trace_cell = Some((cy, cx));
                    let val = gd
                        .cell_eng
                        .get(cy * gd.sizex + cx)
                        .copied()
                        .unwrap_or(f64::NAN);
                    ui.colored_label(
                        theme::GOOD,
                        format!(
                            "trace cursor: cell [{cx},{cy}] = {} ({} / {} live) — arrow keys or ▲▼ nudge by step",
                            fmt(val),
                            gd.x_label,
                            gd.y_label
                        ),
                    );
                    let (up, dn) = ui.input(|i| {
                        (
                            i.key_pressed(egui::Key::ArrowUp),
                            i.key_pressed(egui::Key::ArrowDown),
                        )
                    });
                    let free = ui.ctx().memory(|m| m.focused().is_none());
                    if free && up {
                        self.trace_bump(gd, 1.0);
                    }
                    if free && dn {
                        self.trace_bump(gd, -1.0);
                    }
                }
                None => {
                    ui.colored_label(
                        theme::WARN,
                        format!(
                            "trace: no live logging parameter matches the axes '{}' / '{}' — start the logger (trace needs those params live)",
                            gd.x_name, gd.y_name
                        ),
                    );
                }
            }
        }
    }

    pub(super) fn map_grid(&mut self, ui: &mut Ui, gd: &Grid) {
        let cur_si =
            (*self.scale_sel.get(&gd.ti).unwrap_or(&0)).min(gd.scale_names.len().saturating_sub(1));
        // Finish the current frame (including pending focus-loss commits)
        // before switching views.
        let surface =
            gd.sizex > 1 && gd.sizey > 1 && self.surfaces.get(&gd.ti).is_some_and(|v| v.enabled);
        // Keep a usable grid even when controls wrap in a short window.
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .id_salt(("map_controls", gd.ti))
            .max_height(ui.available_height() * 0.55)
            .auto_shrink([false, true])
            .show(ui, |ui| self.map_controls(ui, gd, cur_si, surface));

        if surface {
            self.surfaces.get_mut(&gd.ti).unwrap().draw(ui, gd);
            return;
        }
        let (cw, ch) = cell_metrics(ui.ctx(), gd);

        let selyx = self.sel.get(&gd.ti).copied();
        // Preserve readable cell widths. Reserve real space for each needed
        // scrollbar instead of overlaying the final row or column.
        egui::ScrollArea::both()
            .id_salt(("map_scroll", gd.ti))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new(("mapgrid", gd.ti))
                    .num_columns(gd.sizex + 1)
                    .spacing([2.0, 2.0])
                    .show(ui, |ui| {
                        let grid = ui.make_persistent_id((
                            "map_edit",
                            ui.ctx().viewport_id(),
                            gd.ti,
                            gd.ecu_addr,
                            gd.from_ram,
                            cur_si,
                        ));
                        ui.weak("");
                        for x in 0..gd.sizex {
                            let value = gd.x_txt.get(x).map_or("", String::as_str);
                            let (_, commit) =
                                map_field(ui, grid.with(("x", x)), value, [cw, ch], |te| te);
                            if let Some(txt) = commit {
                                self.commit_axis(gd.ti, true, x, &txt);
                            }
                        }
                        ui.end_row();
                        for y in 0..gd.sizey {
                            let value = gd.y_txt.get(y).map_or("", String::as_str);
                            let (_, commit) =
                                map_field(ui, grid.with(("y", y)), value, [cw, ch], |te| te);
                            if let Some(txt) = commit {
                                self.commit_axis(gd.ti, false, y, &txt);
                            }
                            for x in 0..gd.sizex {
                                let idx = y * gd.sizex + x;
                                let value = gd.cell_txt.get(idx).map_or("", String::as_str);
                                let edited = gd.cell_edited.get(idx).copied().unwrap_or(false);
                                // tri-color heat: cold blue -> yellow -> hot red,
                                // full-saturation fill so the gradient pops
                                let v = gd.cell_eng.get(idx).copied().unwrap_or(f64::NAN);
                                let hot = gd.heat_max > gd.heat_min && v.is_finite();
                                let fill = if hot {
                                    let t = ((v - gd.heat_min) / (gd.heat_max - gd.heat_min))
                                        .clamp(0.0, 1.0);
                                    heat_tint(t)
                                } else {
                                    theme::SIDE
                                };
                                let selected = selyx.is_some_and(|(sy0, sx0, sy1, sx1)| {
                                    (sy0..=sy1).contains(&y) && (sx0..=sx1).contains(&x)
                                });
                                let traced = self.tracing && self.trace_cell == Some((y, x));
                                let stroke = if selected {
                                    Stroke::new(1.6, theme::ACCENT)
                                } else if traced {
                                    Stroke::new(1.6, theme::GOOD)
                                } else {
                                    Stroke::NONE
                                };
                                let (re, commit) =
                                    map_field(ui, grid.with((y, x)), value, [cw, ch], |te| {
                                        let mut te = te
                                            // fill via the TextEdit's own frame: a wrapping
                                            // egui::Frame gets covered by TextEdit's default
                                            // rounded background (text_edit_bg_color), which
                                            // hid the heat fill down to 4 corner pixels
                                            .frame(
                                                egui::Frame::new()
                                                    .fill(fill)
                                                    .corner_radius(2.0)
                                                    .inner_margin(0.0)
                                                    .stroke(stroke),
                                            );
                                        if edited {
                                            te = te.text_color(theme::WARN);
                                        } else if hot {
                                            te = te.text_color(heat_text(fill));
                                        }
                                        te
                                    });
                                if re.clicked() {
                                    // select (click also focuses the editor, so
                                    // typing over the value still works as before)
                                    if ui.input(|i| i.modifiers.shift) {
                                        if let Some((ay, ax)) = self.sel_anchor.get(&gd.ti).copied()
                                        {
                                            self.sel.insert(
                                                gd.ti,
                                                (ay.min(y), ax.min(x), ay.max(y), ax.max(x)),
                                            );
                                        } else {
                                            self.sel_anchor.insert(gd.ti, (y, x));
                                            self.sel.insert(gd.ti, (y, x, y, x));
                                        }
                                    } else {
                                        self.sel_anchor.insert(gd.ti, (y, x));
                                        self.sel.insert(gd.ti, (y, x, y, x));
                                    }
                                }
                                if let Some(txt) = commit {
                                    self.commit_cell(gd, y, x, &txt);
                                }
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    /// commit one edited grid cell — routes to the grid's current source:
    /// ROM view edits the ROM model, RAM view stages the live ECU copy
    pub(super) fn commit_cell(&mut self, gd: &Grid, y: usize, x: usize, txt: &str) {
        let Ok(v) = txt.trim().parse::<f64>() else {
            self.editor_note = format!("not a number: {txt:?}");
            return;
        };
        if gd.from_ram {
            let args = json!({
                "name": gd.name, "op": "set", "value": v,
                "target": "ram", "cells": [[x, y]],
            });
            self.editor_note = match registry::call(&self.session, "edit_map_cells", &args, "ui") {
                Ok(_) => format!(
                    "{} [{},{}] = {} {} → staged to ECU RAM{}",
                    gd.name,
                    x,
                    y,
                    fmt(v),
                    gd.units,
                    if gd.ram_active { " (live now)" } else { "" }
                ),
                Err(e) => format!("RAM edit {} [{},{}]: {e}", gd.name, x, y),
            };
            return;
        }
        let mut g = self.session.rom.lock().unwrap();
        if let Some(rs) = g.as_mut() {
            let rd = &rs.store.roms[rs.rom_def_idx];
            if let Some(t) = rd.tables.get(gd.ti) {
                let si = (*self.scale_sel.get(&gd.ti).unwrap_or(&0))
                    .min(t.scalings.len().saturating_sub(1));
                match rs.doc.edit_cell(t, y, x, v, si) {
                    Ok(()) => {
                        let back = rs.doc.decode(t).ok().map(|d| {
                            eval_formula(&t.scaling(si).expr, d.cells[y * t.sizex + x])
                                .unwrap_or(f64::NAN)
                        });
                        self.editor_note = match back {
                            Some(b) if b.is_finite() => format!(
                                "{} [{},{}] = {} {} [ROM]",
                                t.name.trim(),
                                x,
                                y,
                                fmt(b),
                                t.scaling(si).units
                            ),
                            _ => format!("{} [{},{}] edited [ROM]", t.name.trim(), x, y),
                        };
                    }
                    Err(e) => self.editor_note = format!("edit failed: {e}"),
                }
            }
        }
    }

    pub(super) fn commit_axis(&mut self, ti: usize, is_x: bool, idx: usize, txt: &str) {
        let mut g = self.session.rom.lock().unwrap();
        if let Some(rs) = g.as_mut() {
            let rd = &rs.store.roms[rs.rom_def_idx];
            if let Some(t) = rd.tables.get(ti) {
                match txt.trim().parse::<f64>() {
                    Ok(v) => {
                        self.editor_note = match rs.doc.edit_axis(t, is_x, idx, v) {
                            Ok(()) => format!(
                                "{} {} axis[{idx}] = {v}",
                                t.name.trim(),
                                if is_x { "x" } else { "y" }
                            ),
                            Err(e) => format!("axis edit failed: {e}"),
                        };
                    }
                    Err(_) => self.editor_note = format!("not a number: {txt:?}"),
                }
            }
        }
    }

    /// run a toolbar cell operation over the current selection, against the
    /// grid's current source (ROM model, or staged ECU RAM in RAM view)
    pub(super) fn run_op(&mut self, gd: &Grid, op: &str) {
        let Some((y0, x0, y1, x1)) = self.sel.get(&gd.ti).copied() else {
            self.editor_note = "select cells first (click a cell, shift+click to extend)".into();
            return;
        };
        let mut args = json!({
            "name": gd.name,
            "op": op,
            "target": if gd.from_ram { "ram" } else { "rom" },
            "scale_idx": (*self.scale_sel.get(&gd.ti).unwrap_or(&0)) as u64,
            "rect": {"x0": x0, "y0": y0, "x1": x1, "y1": y1},
        });
        if matches!(op, "set" | "add" | "multiply") {
            match self.op_value.trim().parse::<f64>() {
                Ok(v) => args["value"] = json!(v),
                Err(_) => {
                    self.editor_note = format!(
                        "'{op}' needs a number in the value field (got {:?})",
                        self.op_value
                    );
                    return;
                }
            }
        }
        match registry::call(&self.session, "edit_map_cells", &args, "ui") {
            Ok(v) => {
                let n = v["applied"].as_u64().unwrap_or(0);
                let samp = v["sample"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s["new"].as_f64())
                            .map(fmt)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let live = v["live_pushed_to_ram"]
                    .as_bool()
                    .filter(|b| *b)
                    .map(|_| " (also pushed to live RAM)")
                    .unwrap_or("");
                self.editor_note = format!(
                    "{}: {op} applied to {n} cell(s) [{}]{}{}{}",
                    gd.name,
                    if gd.from_ram { "ECU RAM" } else { "ROM" },
                    if samp.is_empty() {
                        String::new()
                    } else {
                        format!(" → new: {samp}")
                    },
                    live,
                    if gd.from_ram {
                        ""
                    } else {
                        " — Save ROM to persist"
                    }
                );
            }
            Err(e) => self.editor_note = format!("{} {op}: {e}", gd.name),
        }
    }

    /// map-tracing cursor: nearest cell to the live values of the grid's
    /// axis parameters (e.g. EngineSpeed / Load) from the logger snapshot
    pub(super) fn trace_cursor(&self, gd: &Grid) -> Option<(usize, usize)> {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        let live = |want: &str| -> Option<f64> {
            if want.trim().is_empty() {
                return None;
            }
            let w = want.trim().to_lowercase();
            cols.iter()
                .enumerate()
                .find(|(_, (n, _))| {
                    let n = n.to_lowercase().replace([' ', '_'], "");
                    let w = w.replace([' ', '_'], "");
                    n == w || n.contains(&w) || w.contains(&n)
                })
                .and_then(|(i, _)| snap.values.get(i).copied())
        };
        let xv = live(&gd.x_name)?;
        let yv = live(&gd.y_name)?;
        let nearest = |xs: &[f64], v: f64| -> Option<usize> {
            xs.iter()
                .enumerate()
                .filter(|(_, a)| a.is_finite())
                .min_by(|a, b| (a.1 - v).abs().partial_cmp(&(b.1 - v).abs()).unwrap())
                .map(|(i, _)| i)
        };
        Some((nearest(&gd.x_eng, xv)?, nearest(&gd.y_eng, yv)?))
    }

    /// nudge the map-tracing cursor cell by +/- step (engineering units)
    pub(super) fn trace_bump(&mut self, gd: &Grid, dir: f64) {
        let Some((cy, cx)) = self.trace_cell else {
            self.editor_note = "trace: no cursor cell yet (axes not live yet)".into();
            return;
        };
        let step = self.trace_step.trim().parse::<f64>().unwrap_or(1.0);
        let args = json!({
            "name": gd.name, "op": "add", "value": step * dir,
            "target": if gd.from_ram { "ram" } else { "rom" },
            "scale_idx": (*self.scale_sel.get(&gd.ti).unwrap_or(&0)) as u64,
            "cells": [[cx, cy]],
        });
        match registry::call(&self.session, "edit_map_cells", &args, "ui") {
            Ok(v) => {
                self.editor_note = format!(
                    "trace {} [{},{}] {} {} → {}",
                    gd.name,
                    cx,
                    cy,
                    if dir > 0.0 { "+" } else { "-" },
                    fmt(step.abs()),
                    v["sample"]
                        .get(0)
                        .and_then(|s| s["new"].as_f64())
                        .map(fmt)
                        .unwrap_or_else(|| "?".into())
                )
            }
            Err(e) => self.editor_note = format!("trace: {e}"),
        }
    }
}
