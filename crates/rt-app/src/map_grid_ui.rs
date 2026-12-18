//! One map table: its grid, controls, edits and live tracing.

use egui::{Color32, Stroke, Ui};
use serde_json::{Value, json};

use rt_agent::registry;
use rt_comms::worker::WorkerCommand;
use rt_core::maps::{ST, eval_formula};

use super::{RtApp, fmt};
use crate::theme;

/// Step that moves each cell by the smallest amount the table can store.
const FINEST: &str = "Finest";
const PLACES: [f64; 6] = [100.0, 10.0, 1.0, 0.1, 0.01, 0.001];
/// toolbar operations: (registry op, label)
const OPS: [(&str, &str); 3] = [
    ("set", "Set to"),
    ("add", "Add"),
    ("multiply", "Multiply by"),
];
/// Older readings no longer place the trace cursor.
const TRACE_MAX_AGE_US: i64 = 1_000_000;
/// Room for the one-line status under the grid.
const FOOTER_H: f32 = 26.0;
/// One height for every toolbar control, so they line up.
const TOOL_H: f32 = 22.0;
const UNCHANGED: &str =
    "changed nothing: the result rounds back to the stored value, or the cell is at its limit";

/// A cell or axis value: whole numbers bare, otherwise three decimals.
fn fmt_cell(v: f64) -> String {
    if !v.is_finite() {
        "—".into()
    } else if v == v.round() && v.abs() < 1e7 {
        format!("{}", v as i64)
    } else {
        format!("{v:.3}")
    }
}

fn nudge_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(label).min_size(egui::vec2(28.0, TOOL_H))
}

/// A toolbar text box with a visible outline.
fn toolbar_field(ui: &mut Ui, width: f32, text: &mut String, hint: &str) -> egui::Response {
    let edit = egui::TextEdit::singleline(text)
        .hint_text(hint)
        .font(egui::TextStyle::Monospace)
        .align(egui::Align2::LEFT_CENTER)
        .frame(
            egui::Frame::new()
                .fill(Color32::from_rgb(0x14, 0x14, 0x14))
                .stroke(Stroke::new(1.0, Color32::from_rgb(0x5A, 0x5A, 0x5A)))
                .corner_radius(3.0)
                .inner_margin(egui::Margin::symmetric(5, 2)),
        );
    ui.add_sized([width, TOOL_H], edit)
}

/// Starting step for a table: the decade near 2% of its largest value, or
/// the finest step when the table cannot store changes that small.
pub(super) fn default_step(gd: &Grid) -> String {
    let max = gd
        .cell_eng
        .iter()
        .filter(|v| v.is_finite())
        .fold(0.0, |m: f64, v| m.max(v.abs()));
    let exp = (max * 0.02).log10().floor(); // -inf for an all-zero table
    let resolution = gd.resolution.unwrap_or(0.0);
    if (-3.0..=2.0).contains(&exp) && 10f64.powi(exp as i32) >= resolution {
        format!("{}", PLACES[(2.0 - exp) as usize])
    } else if exp > 2.0 && 100.0 >= resolution {
        "100".into()
    } else {
        FINEST.into()
    }
}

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
    /// engineering change of one stored count; `None` for float tables
    pub(super) resolution: Option<f64>,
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
    let heading_rows = (900.0 / inner_w).ceil().max(1.0); // with the RAM controls
    let toolbar_rows = (760.0 / inner_w).ceil().max(1.0); // natural toolbar width
    let chrome = 30.0 * heading_rows
        + 22.0 // axis captions row
        + 28.0 * toolbar_rows
        + FOOTER_H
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
        let (cell_edited, raws): (Vec<bool>, Vec<f64>) = if from_ram {
            let b = staged.unwrap();
            let romb = rs
                .doc
                .get(addr, count * n)
                .map(|v| v.to_vec())
                .unwrap_or_default();
            let edited = (0..count)
                .map(|i| !romb.is_empty() && b[i * n..i * n + n] != romb[i * n..i * n + n])
                .collect();
            let raws = (0..count)
                .map(|i| t.st.decode(&b[i * n..i * n + n], t.endian))
                .collect();
            (edited, raws)
        } else {
            let edited = (0..count)
                .map(|i| rs.doc.edited.contains(&(addr + i as u32 * n as u32)))
                .collect();
            (edited, d.cells.clone())
        };
        let eng = |raw: f64| eval_formula(&sc.expr, raw).unwrap_or(f64::NAN);
        let cell_eng: Vec<f64> = raws.iter().map(|v| eng(*v)).collect();
        let resolution = if t.st == ST::F32 {
            None
        } else {
            raws.iter()
                .map(|v| (eng(v + 1.0) - eng(*v)).abs())
                .find(|v| v.is_finite() && *v > 0.0)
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
            x_txt: x_eng.iter().map(|v| fmt_cell(*v)).collect(),
            y_txt: y_eng.iter().map(|v| fmt_cell(*v)).collect(),
            cell_txt: cell_eng.iter().map(|v| fmt_cell(*v)).collect(),
            cell_edited,
            cell_eng,
            resolution,
            heat_min,
            heat_max,
            ram_avail,
            from_ram,
            ram_active: active,
        })
    }

    fn map_controls(&mut self, ui: &mut Ui, gd: &Grid, cur_si: usize, surface: bool) {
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
            ui.separator();
            self.ram_controls(ui, gd);
        });
        if surface {
            self.surfaces.get_mut(&gd.ti).unwrap().controls(ui, gd);
            return;
        }
        self.edit_bar(ui, gd, cur_si);
        // axis captions (what the row/column headers mean), from the defs
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(theme::GOOD, format!("X → {}", gd.x_label));
            ui.separator();
            ui.colored_label(theme::GOOD, format!("Y ↓ {}", gd.y_label));
        });
    }

    /// Which copy is shown, which one the ECU runs, and the actions between
    /// them (MerpMod RAM live tuning).
    fn ram_controls(&mut self, ui: &mut Ui, gd: &Grid) {
        let rt = self.session.worker.ramtune.load_full();
        if self.ram_loading.contains_key(&gd.ecu_addr) {
            ui.colored_label(theme::MUTED, "loading to RAM…");
            ui.spinner();
            ui.add_enabled(false, egui::Button::new("Loading…"));
            return;
        }
        let slot = rt.tables.iter().find(|x| x.rom_addr == gd.ecu_addr);
        if !slot.is_some_and(|s| s.allocated) {
            if ui
                .button("Load to RAM")
                .on_hover_text("copy this table into the ECU's RAM and show that copy here")
                .clicked()
            {
                self.load_to_ram(gd);
            }
        } else {
            if gd.ram_avail {
                for (ram, label) in [(false, "ROM"), (true, "ECU RAM")] {
                    let label = if ram == gd.ram_active {
                        format!("▶ {label}")
                    } else {
                        label.to_owned()
                    };
                    if ui
                        .selectable_label(gd.from_ram == ram, label)
                        .on_hover_text(
                            "choose which copy to show and edit; ▶ marks the copy the ECU is using",
                        )
                        .clicked()
                        && gd.from_ram != ram
                    {
                        self.grid_ram.insert(gd.ti, ram);
                        self.sel.remove(&gd.ti);
                    }
                }
            }
            // green when the copy on screen is the one the ECU is using
            let color = if gd.from_ram == gd.ram_active {
                theme::GOOD
            } else {
                theme::WARN
            };
            ui.colored_label(
                color,
                if gd.ram_active {
                    "▶ ECU is using RAM"
                } else {
                    "▶ ECU is using ROM"
                },
            );
            let (label, tool) = if gd.ram_active {
                ("Stop RAM run", "ramtune_disable")
            } else {
                ("Run from RAM", "ramtune_enable")
            };
            if ui.button(label).clicked() {
                self.editor_note =
                    match registry::call(&self.session, tool, &json!({"name": gd.name}), "ui") {
                        Ok(_) => format!("{}: {label} queued", gd.name),
                        Err(e) => format!("{label}: {e}"),
                    };
            }
            ui.menu_button("RAM ▼", |ui| {
                if ui
                    .add_enabled(gd.ram_avail, egui::Button::new("Copy RAM → ROM"))
                    .on_hover_text(
                        "copy this table's current ECU RAM values into the open ROM; Save ROM keeps them",
                    )
                    .clicked()
                {
                    self.copy_ram_to_rom(gd);
                    ui.close();
                }
                if ui
                    .add_enabled(!gd.ram_active, egui::Button::new("Release"))
                    .on_hover_text("remove this table from ECU RAM; RAM edits not copied to the ROM are lost")
                    .on_disabled_hover_text("choose Stop RAM run first")
                    .clicked()
                {
                    let args = json!({"name": gd.name});
                    self.editor_note =
                        match registry::call(&self.session, "ramtune_release", &args, "ui") {
                            Ok(_) => {
                                self.grid_ram.remove(&gd.ti);
                                self.sel.remove(&gd.ti);
                                format!("{}: slot release queued", gd.name)
                            }
                            Err(e) => format!("release: {e}"),
                        };
                    ui.close();
                }
            });
        }
        if let Some(err) = rt.last_error.as_deref() {
            ui.colored_label(theme::BAD, format!("RAM tune: {err}"));
        }
    }

    fn load_to_ram(&mut self, gd: &Grid) {
        let args = json!({"name": gd.name});
        self.editor_note = match registry::call(&self.session, "ramtune_load_table", &args, "ui") {
            Ok(_) => {
                let (reply, recv) = std::sync::mpsc::channel();
                let _ = self
                    .session
                    .worker
                    .send(WorkerCommand::RamTuneBarrier { reply });
                self.ram_loading.insert(gd.ecu_addr, (gd.ti, recv));
                format!("{}: register + allocate queued", gd.name)
            }
            Err(e) => format!("load to RAM: {e}"),
        };
    }

    fn copy_ram_to_rom(&mut self, gd: &Grid) {
        let args = json!({"name": gd.name});
        self.editor_note = match registry::call(&self.session, "copy_ram_table_to_rom", &args, "ui")
        {
            Ok(v) => format!(
                "{}: {} byte(s) copied ECU RAM → ROM model — Save ROM to persist",
                gd.name,
                v["bytes_changed"].as_u64().unwrap_or(0)
            ),
            Err(e) => format!("copy RAM→ROM: {e}"),
        };
    }

    /// The editing toolbar: step, enter a value, blend, revert, trace.
    fn edit_bar(&mut self, ui: &mut Ui, gd: &Grid, cur_si: usize) {
        let has_sel = self.sel.contains_key(&gd.ti);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().interact_size.y = TOOL_H;
            // pinned on first use, so the step never jumps while tuning
            let step = self
                .edit_step
                .entry((gd.ti, cur_si))
                .or_insert_with(|| default_step(gd));
            let mut nudge = 0.0;
            if ui
                .add_enabled(has_sel, nudge_button("−"))
                .on_hover_text("lower the selected cells by one step")
                .clicked()
            {
                nudge = -1.0;
            }
            toolbar_field(ui, 60.0, step, "")
            .on_hover_text("step for − / + and Trace ▲▼, in the table's units");
            ui.menu_button("Step ▼", |ui| {
                // places the table cannot store would change nothing
                let places = PLACES
                    .iter()
                    .filter(|p| **p >= gd.resolution.unwrap_or(0.0))
                    .map(|p| p.to_string());
                for place in places.chain([FINEST.to_owned()]) {
                    let item = ui.selectable_label(*step == place, &place);
                    let item = if place == FINEST {
                        item.on_hover_text("the smallest change this table can store")
                    } else {
                        item
                    };
                    if item.clicked() {
                        *step = place;
                        ui.close();
                    }
                }
            });
            if ui
                .add_enabled(has_sel, nudge_button("+"))
                .on_hover_text("raise the selected cells by one step")
                .clicked()
            {
                nudge = 1.0;
            }
            if nudge != 0.0 {
                self.step_selection(gd, nudge);
            }
            ui.separator();
            let label = OPS.iter().find(|o| o.0 == self.op).map_or("", |o| o.1);
            egui::ComboBox::from_id_salt(("map_op", gd.ti))
                .selected_text(label)
                .width(96.0)
                .show_ui(ui, |ui| {
                    for (op, label) in OPS {
                        ui.selectable_value(&mut self.op, op, label);
                    }
                });
            let value = toolbar_field(ui, 72.0, &mut self.op_value, "value");
            let enter = value.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let apply = ui
                .add_enabled(has_sel, egui::Button::new("Apply"))
                .on_hover_text("apply to the selected cells (Enter in the value box does the same)")
                .clicked();
            if apply || (enter && has_sel) {
                self.run_op(gd, self.op);
            }
            ui.separator();
            ui.add_enabled_ui(has_sel, |ui| {
                ui.menu_button("Blend ▼", |ui| {
                    for (label, op, hint) in [
                        ("Row ↔", "interp_horizontal", "straight line across each selected row, between the cells on either side"),
                        ("Column ↕", "interp_vertical", "straight line down each selected column, between the cells above and below"),
                        ("Area", "interp_2d", "smooth an area from its corners; a single cell becomes the average of its neighbours"),
                    ] {
                        if ui.button(label).on_hover_text(hint).clicked() {
                            self.run_op(gd, op);
                            ui.close();
                        }
                    }
                });
            });
            ui.menu_button("Revert ▼", |ui| {
                let hint = if gd.from_ram {
                    "put the open ROM's values back into ECU RAM"
                } else {
                    "restore the values from the original file"
                };
                if ui
                    .add_enabled(has_sel, egui::Button::new("Selected cells"))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.run_op(gd, "revert");
                    ui.close();
                }
                if ui.button("Whole table").on_hover_text(hint).clicked() {
                    self.revert_table(gd);
                    ui.close();
                }
            });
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
                self.trace_cells.clear();
            }
            if self.tracing {
                self.trace_controls(ui, gd);
            }
            ui.colored_label(theme::MUTED, "?").on_hover_text(
                "Click a cell and type a value; Enter, Tab or clicking away keeps it, Esc cancels.\n\
                 Shift+click selects an area. Row and column headers can be edited too.\n\
                 Colors run from low (blue) through yellow to high (red).",
            );
        });
    }

    fn trace_controls(&mut self, ui: &mut Ui, gd: &Grid) {
        // refreshed before the buttons, so a click edits the cell
        // under this table's current cursor or nothing at all
        match self.trace_cursor(gd) {
            Some((cx, cy)) => self.trace_cells.insert(gd.ti, (cy, cx)),
            None => self.trace_cells.remove(&gd.ti),
        };
        let live = self.trace_cells.contains_key(&gd.ti);
        let keys = live && ui.ctx().memory(|m| m.focused().is_none());
        for (label, key, dir) in [
            ("▲", egui::Key::ArrowUp, 1.0),
            ("▼", egui::Key::ArrowDown, -1.0),
        ] {
            let clicked = ui.add_enabled(live, egui::Button::new(label)).clicked();
            if clicked || (keys && ui.input(|i| i.key_pressed(key))) {
                self.trace_bump(gd, dir);
            }
        }
    }

    /// Restore the whole table in the copy on screen.
    fn revert_table(&mut self, gd: &Grid) {
        let result = if gd.from_ram {
            let all = json!({"x0": 0, "y0": 0, "x1": gd.sizex - 1, "y1": gd.sizey - 1});
            self.edit_cells(gd, "revert", None, ("rect", all))
        } else {
            let args = json!({"name": gd.name});
            registry::call(&self.session, "revert_map_table", &args, "ui")
        };
        self.editor_note = match result {
            Ok(_) => format!("reverted {}", gd.name),
            Err(e) => format!("revert {}: {e}", gd.name),
        };
    }

    /// One status line under the grid: selection, edit target and trace.
    fn map_footer(&self, ui: &mut Ui, gd: &Grid) {
        ui.horizontal(|ui| {
            if let Some((y0, x0, y1, x1)) = self.sel.get(&gd.ti).copied() {
                let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
                let cells = if w * h == 1 { "cell" } else { "cells" };
                ui.colored_label(
                    theme::FG,
                    format!("{} {cells} selected ({w}x{h})", w * h),
                );
            } else {
                ui.colored_label(theme::MUTED, "Click a cell; Shift+click selects an area");
            }
            let mut notes = Vec::new();
            if gd.from_ram {
                notes.push(if gd.ram_active {
                    (theme::WARN, "Editing ECU RAM: changes take effect immediately".to_owned())
                } else {
                    (theme::WARN, "Editing ECU RAM: the ECU uses it after Run from RAM".to_owned())
                });
            } else if gd.ram_avail {
                notes.push((
                    theme::WARN,
                    "Editing ROM: toolbar changes also replace the ECU RAM copy".to_owned(),
                ));
            }
            if self.tracing {
                notes.push(match self.trace_cells.get(&gd.ti) {
                    Some((cy, cx)) => {
                        let text = |v: &[String], i: usize| v.get(i).cloned().unwrap_or_default();
                        (
                            theme::GOOD,
                            format!(
                                "Trace: {} at {} / {}",
                                text(&gd.cell_txt, cy * gd.sizex + cx),
                                text(&gd.x_txt, *cx),
                                text(&gd.y_txt, *cy)
                            ),
                        )
                    }
                    None => (
                        theme::WARN,
                        format!(
                            "Trace: no live reading for '{}' and '{}'. Log both to follow the engine",
                            gd.x_name, gd.y_name
                        ),
                    ),
                });
            }
            for (color, text) in notes {
                ui.separator();
                ui.add(egui::Label::new(egui::RichText::new(text).color(color)).truncate());
            }
        });
    }

    pub(super) fn map_grid(&mut self, ui: &mut Ui, gd: &Grid) {
        let cur_si = self.scale(gd);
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

        // RAM view gets a frame, so the copy being edited is clear at a glance:
        // green while the ECU runs it, amber while the ECU still uses the ROM
        let frame_color = match (gd.from_ram, gd.ram_active) {
            (true, true) => theme::GOOD,
            (true, false) => theme::WARN,
            (false, _) => Color32::TRANSPARENT,
        };
        let selyx = self.sel.get(&gd.ti).copied();
        // Preserve readable cell widths. Reserve real space for each needed
        // scrollbar instead of overlaying the final row or column.
        let grid_h = (ui.available_height() - FOOTER_H).max(60.0);
        egui::Frame::new()
            .stroke(Stroke::new(2.0, frame_color))
            .inner_margin(3.0)
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt(("map_scroll", gd.ti))
                    .max_height(grid_h - 10.0)
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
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
                                        map_field(ui, grid.with(("x", x)), value, [cw, ch], |te| {
                                            te
                                        });
                                    if let Some(txt) = commit {
                                        self.commit_axis(gd.ti, true, x, &txt);
                                    }
                                }
                                ui.end_row();
                                for y in 0..gd.sizey {
                                    let value = gd.y_txt.get(y).map_or("", String::as_str);
                                    let (_, commit) =
                                        map_field(ui, grid.with(("y", y)), value, [cw, ch], |te| {
                                            te
                                        });
                                    if let Some(txt) = commit {
                                        self.commit_axis(gd.ti, false, y, &txt);
                                    }
                                    for x in 0..gd.sizex {
                                        let idx = y * gd.sizex + x;
                                        let value = gd.cell_txt.get(idx).map_or("", String::as_str);
                                        let edited =
                                            gd.cell_edited.get(idx).copied().unwrap_or(false);
                                        // tri-color heat: cold blue -> yellow -> hot red,
                                        // full-saturation fill so the gradient pops
                                        let v = gd.cell_eng.get(idx).copied().unwrap_or(f64::NAN);
                                        let hot = gd.heat_max > gd.heat_min && v.is_finite();
                                        let fill = if hot {
                                            let t = ((v - gd.heat_min)
                                                / (gd.heat_max - gd.heat_min))
                                                .clamp(0.0, 1.0);
                                            heat_tint(t)
                                        } else {
                                            theme::SIDE
                                        };
                                        let selected = selyx.is_some_and(|(sy0, sx0, sy1, sx1)| {
                                            (sy0..=sy1).contains(&y) && (sx0..=sx1).contains(&x)
                                        });
                                        let traced = self.tracing
                                            && self.trace_cells.get(&gd.ti) == Some(&(y, x));
                                        let stroke = if selected {
                                            Stroke::new(1.6, theme::ACCENT)
                                        } else if traced {
                                            Stroke::new(1.6, theme::GOOD)
                                        } else {
                                            Stroke::NONE
                                        };
                                        let (re, commit) = map_field(
                                            ui,
                                            grid.with((y, x)),
                                            value,
                                            [cw, ch],
                                            |te| {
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
                                            },
                                        );
                                        if re.clicked() {
                                            // select (click also focuses the editor, so
                                            // typing over the value still works as before)
                                            if ui.input(|i| i.modifiers.shift) {
                                                if let Some((ay, ax)) =
                                                    self.sel_anchor.get(&gd.ti).copied()
                                                {
                                                    self.sel.insert(
                                                        gd.ti,
                                                        (
                                                            ay.min(y),
                                                            ax.min(x),
                                                            ay.max(y),
                                                            ax.max(x),
                                                        ),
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
            });
        self.map_footer(ui, gd);
    }

    /// commit one edited grid cell — routes to the grid's current source:
    /// ROM view edits the ROM model, RAM view stages the live ECU copy
    pub(super) fn commit_cell(&mut self, gd: &Grid, y: usize, x: usize, txt: &str) {
        let Ok(v) = txt.trim().parse::<f64>() else {
            self.editor_note = format!("not a number: {txt:?}");
            return;
        };
        if gd.from_ram {
            let cell = ("cells", json!([[x, y]]));
            self.editor_note = match self.edit_cells(gd, "set", Some(v), cell) {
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
        let mut value = None;
        if matches!(op, "set" | "add" | "multiply") {
            match self.op_value.trim().parse::<f64>() {
                Ok(v) => value = Some(v),
                Err(_) => {
                    self.editor_note = format!(
                        "'{op}' needs a number in the value field (got {:?})",
                        self.op_value
                    );
                    return;
                }
            }
        }
        self.edit_selection(gd, op, value);
    }

    /// − / +: move the selected cells by one step
    pub(super) fn step_selection(&mut self, gd: &Grid, dir: f64) {
        match self.step(gd, dir) {
            Ok((op, value)) => self.edit_selection(gd, op, value),
            Err(e) => self.editor_note = e,
        }
    }

    /// The edit that moves cells one step in direction `dir`.
    fn step(&self, gd: &Grid, dir: f64) -> Result<(&'static str, Option<f64>), String> {
        let text = self
            .edit_step
            .get(&(gd.ti, self.scale(gd)))
            .map_or_else(|| default_step(gd), |s| s.trim().to_owned());
        if text.eq_ignore_ascii_case(FINEST) {
            let op = if dir > 0.0 {
                "increment_finest"
            } else {
                "decrement_finest"
            };
            return Ok((op, None));
        }
        text.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| ("add", Some(v * dir)))
            .ok_or_else(|| {
                format!("step must be {FINEST} or a number above 0 (got {text:?}); nothing changed")
            })
    }

    fn scale(&self, gd: &Grid) -> usize {
        (*self.scale_sel.get(&gd.ti).unwrap_or(&0)).min(gd.scale_names.len().saturating_sub(1))
    }

    /// Edit `cells` (a `rect` or `cells` selection) in the grid's current source.
    fn edit_cells(
        &self,
        gd: &Grid,
        op: &str,
        value: Option<f64>,
        (key, cells): (&str, Value),
    ) -> Result<Value, String> {
        let mut args = json!({
            "name": gd.name,
            "op": op,
            "target": if gd.from_ram { "ram" } else { "rom" },
            "scale_idx": (*self.scale_sel.get(&gd.ti).unwrap_or(&0)) as u64,
        });
        args[key] = cells;
        if let Some(value) = value {
            args["value"] = json!(value);
        }
        registry::call(&self.session, "edit_map_cells", &args, "ui")
    }

    fn edit_selection(&mut self, gd: &Grid, op: &str, value: Option<f64>) {
        let Some((y0, x0, y1, x1)) = self.sel.get(&gd.ti).copied() else {
            self.editor_note = "select cells first (click a cell, shift+click to extend)".into();
            return;
        };
        let rect = json!({"x0": x0, "y0": y0, "x1": x1, "y1": y1});
        match self.edit_cells(gd, op, value, ("rect", rect)) {
            Ok(v) if v["changed"] == 0 => {
                self.editor_note = format!("{}: {op} {UNCHANGED}", gd.name);
            }
            Ok(v) => {
                let n = v["applied"].as_u64().unwrap_or(0);
                let samp = v["sample"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s["new"].as_f64())
                            .map(fmt_cell)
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
        let worker = &self.session.worker;
        let snap = worker.latest.load_full();
        // the last sample stays published after logging stops
        if worker.markers.now_micros() - snap.t_micros > TRACE_MAX_AGE_US {
            return None;
        }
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
                // a column that is not being logged reads NaN
                .filter(|v| v.is_finite())
        };
        let xv = live(&gd.x_name)?;
        let yv = live(&gd.y_name)?;
        let nearest = |xs: &[f64], v: f64| -> Option<usize> {
            xs.iter()
                .enumerate()
                .filter(|(_, a)| a.is_finite())
                .min_by(|a, b| (a.1 - v).abs().total_cmp(&(b.1 - v).abs()))
                .map(|(i, _)| i)
        };
        Some((nearest(&gd.x_eng, xv)?, nearest(&gd.y_eng, yv)?))
    }

    /// nudge the map-tracing cursor cell by +/- step (engineering units)
    pub(super) fn trace_bump(&mut self, gd: &Grid, dir: f64) {
        let Some((cy, cx)) = self.trace_cells.get(&gd.ti).copied() else {
            self.editor_note = "trace: no cursor cell (axes not live)".into();
            return;
        };
        let (op, value) = match self.step(gd, dir) {
            Ok(step) => step,
            Err(e) => {
                self.editor_note = format!("trace: {e}");
                return;
            }
        };
        let cell = ("cells", json!([[cx, cy]]));
        match self.edit_cells(gd, op, value, cell) {
            Ok(v) if v["changed"] == 0 => {
                self.editor_note = format!("trace {} [{cx},{cy}] {UNCHANGED}", gd.name);
            }
            Ok(v) => {
                self.editor_note = format!(
                    "trace {} [{},{}] {}{} → {}",
                    gd.name,
                    cx,
                    cy,
                    if dir > 0.0 { "+" } else { "-" },
                    value.map_or_else(|| " finest".into(), |v| format!(" {}", v.abs())),
                    v["sample"]
                        .get(0)
                        .and_then(|s| s["new"].as_f64())
                        .map(fmt_cell)
                        .unwrap_or_else(|| "?".into())
                )
            }
            Err(e) => self.editor_note = format!("trace: {e}"),
        }
    }
}
