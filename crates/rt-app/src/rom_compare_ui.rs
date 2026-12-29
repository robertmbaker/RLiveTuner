//! The Editor comparison window uses the same tools as the copilot/MCP.
use super::map_grid_ui::heat_text;
use super::{RtApp, Session, theme};
use crate::window_placement::{Placement, available_inner, initial_position};
use crossbeam_channel::{Receiver, unbounded};
use egui::{Color32, Context, RichText, Ui};
use rt_core::tunestore::TuneRev;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Default)]
struct Source {
    path: String,
    defs: String,
    archive: Option<(String, String, String)>, // vehicle ID, revision ID, label
}

impl Source {
    fn draw(&mut self, ui: &mut Ui, label: &str, default: &str) {
        if let Some((_, _, revision)) = &self.archive {
            let mut clear = false;
            ui.horizontal_wrapped(|ui| {
                clear = ui.button("Clear archive").clicked();
                ui.label(format!("{label}: {revision} (archive)"));
            });
            if clear {
                self.archive = None;
            }
        } else {
            ui.horizontal(|ui| {
                ui.label(label);
                ui.add(
                    egui::TextEdit::singleline(&mut self.path)
                        .hint_text(default)
                        .desired_width((ui.available_width() - 88.0).max(40.0)),
                );
                if ui.button("Browse…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("ROM image", &["hex", "bin", "smw", "sgen"])
                        .pick_file()
                {
                    self.path = path.display().to_string();
                }
            });
        }
        if self.archive.is_some() || !self.path.trim().is_empty() {
            ui.add(
                egui::TextEdit::singleline(&mut self.defs)
                    .hint_text("Definitions XML/folder (blank = Editor defs path)")
                    .desired_width(f32::INFINITY),
            );
        }
    }

    fn args(&self, default_defs: &str) -> Option<Value> {
        let path = self.path.trim();
        let defs = self.defs.trim();
        let defs = if defs.is_empty() {
            default_defs.trim()
        } else {
            defs
        };
        if let Some((vid, revision, _)) = &self.archive {
            Some(json!({"vehicle_id":vid,"revision_id":revision,"defs_path":defs}))
        } else {
            (!path.is_empty()).then(|| json!({"rom_path":path,"defs_path":defs}))
        }
    }
}

#[derive(Default)]
pub(super) struct ComparePanel {
    open: bool,
    ecu: bool,
    byte_range: bool,
    before: Source,
    after: Source,
    /// Table and scale for the ECU flash check.
    table: String,
    scale: usize,
    offset: String,
    length: String,
    /// Revision sources of the last comparison. Picking a table reuses them,
    /// even if the form has been edited since.
    request: Value,
    /// Table picked from the revision results, and the scale to show it in.
    picked: Option<String>,
    picked_scale: usize,
    filter: String,
    rx: Option<Receiver<Result<Value, String>>>,
    output: Option<Value>,
    error: Option<String>,
    /// None until the window has been given its first size and position.
    placement: Option<Placement>,
    focus: bool,
}

impl ComparePanel {
    pub(super) fn open_archived(&mut self, vid: &str, a: &TuneRev, b: &TuneRev) {
        *self = Self {
            open: true,
            focus: self.open,
            placement: self.placement.take(),
            before: Source {
                archive: Some((vid.into(), a.id.clone(), a.label.clone())),
                ..Default::default()
            },
            after: Source {
                archive: Some((vid.into(), b.id.clone(), b.label.clone())),
                ..Default::default()
            },
            ..Default::default()
        };
    }

    /// Pick up a finished comparison.
    fn poll(&mut self) {
        use crossbeam_channel::TryRecvError;
        let Some(rx) = &self.rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("comparison worker exited without a result".into())
            }
        };
        match result {
            Ok(v) => {
                self.output = Some(v);
                self.error = None;
            }
            // A failed table load keeps the list, so another can be picked.
            Err(e) => self.error = Some(e),
        }
        self.rx = None;
    }

    /// What to compare. True when the user starts it.
    fn form(
        &mut self,
        ui: &mut Ui,
        selection: Option<&(String, usize)>,
        have_rom: bool,
        connected: bool,
    ) -> bool {
        let mode = self.ecu;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.ecu, false, "ROM revisions / definitions");
            ui.selectable_value(&mut self.ecu, true, "Open ROM vs ECU flash");
        });
        if self.ecu != mode {
            self.clear_result();
        }
        if self.ecu {
            ui.label(
                "Read-only A8 check of the chosen span, not a flash operation. A match does not \
                 verify the entire ROM.",
            );
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.byte_range, false, "Table (cells + axes)");
                ui.selectable_value(&mut self.byte_range, true, "Byte span");
            });
            if self.byte_range {
                ui.horizontal_wrapped(|ui| {
                    ui.label("File offset");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.offset)
                            .hint_text("e.g. 0x2000")
                            .desired_width(115.0),
                    );
                    ui.label("Length (1–4096 bytes)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.length)
                            .hint_text("e.g. 8")
                            .desired_width(70.0),
                    );
                });
            }
            if !have_rom || !connected {
                ui.label("Open a ROM and connect the ECU to run a flash comparison.");
            }
        } else {
            self.before.draw(ui, "Before", "Opened baseline");
            self.after
                .draw(ui, "After", "Current open ROM (including edits)");
        }
        if self.ecu && !self.byte_range {
            ui.horizontal_wrapped(|ui| {
                ui.label("Exact table name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.table)
                        .hint_text("Required")
                        .desired_width(260.0),
                );
                if ui
                    .add_enabled(
                        selection.is_some(),
                        egui::Button::new("Use Editor selection"),
                    )
                    .clicked()
                    && let Some((name, scale)) = selection
                {
                    self.table.clone_from(name);
                    self.scale = *scale;
                }
                ui.label("Scale index");
                ui.add(
                    egui::DragValue::new(&mut self.scale)
                        .range(0..=99)
                        .speed(0.1),
                );
            });
        }
        let (enabled, label) = if self.ecu {
            (have_rom && connected, "Read and compare flash")
        } else {
            (true, "Compare revisions")
        };
        ui.add_enabled(enabled, egui::Button::new(label)).clicked()
    }

    fn clear_result(&mut self) {
        self.rx = None;
        self.output = None;
        self.error = None;
        self.picked = None;
    }

    fn start(&mut self, session: Arc<Session>, ctx: &Context, defs: &str) {
        self.clear_result();
        let mut args = json!({});
        let tool = if self.ecu {
            args["scale_idx"] = json!(self.scale);
            if self.byte_range {
                let offset = self.offset.trim();
                let offset = match offset
                    .strip_prefix("0x")
                    .or_else(|| offset.strip_prefix("0X"))
                {
                    Some(hex) => u64::from_str_radix(hex, 16),
                    None => offset.parse(),
                };
                match (offset, self.length.trim().parse::<u64>()) {
                    (Ok(offset), Ok(length)) => {
                        args["offset"] = json!(offset);
                        args["length"] = json!(length);
                    }
                    _ => {
                        self.error = Some(
                            "Enter a decimal or 0x-prefixed file offset and a decimal byte length."
                                .into(),
                        );
                        return;
                    }
                }
            } else {
                args["table"] = json!(self.table.trim());
            }
            "compare_rom_to_ecu_flash"
        } else {
            if let Some(before) = self.before.args(defs) {
                args["before"] = before;
            }
            if let Some(after) = self.after.args(defs) {
                args["after"] = after;
            }
            self.request = args.clone();
            "compare_rom_revisions"
        };
        self.call(session, ctx, tool, args);
    }

    /// Load the picked table's cells.
    fn load_picked(&mut self, session: Arc<Session>, ctx: &Context) {
        let mut args = self.request.clone();
        args["table"] = json!(self.picked);
        args["scale_idx"] = json!(self.picked_scale);
        self.error = None;
        self.call(session, ctx, "compare_rom_revisions", args);
    }

    fn call(&mut self, session: Arc<Session>, ctx: &Context, tool: &'static str, args: Value) {
        let (tx, rx) = unbounded();
        let ctx = ctx.clone();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(rt_agent::registry::call(&session, tool, &args, "ui"));
            ctx.request_repaint();
        });
    }
}

impl RtApp {
    fn selected_comparison_table(&self) -> Option<(String, usize)> {
        let i = self.table_sel?;
        let rom = self.session.rom.lock().unwrap();
        let rs = rom.as_ref()?;
        let table = rs.store.roms[rs.rom_def_idx].tables.get(i)?;
        Some((
            table.name.trim().to_string(),
            self.scale_sel.get(&i).copied().unwrap_or_default(),
        ))
    }

    pub(super) fn open_rom_compare(&mut self) {
        if self.rom_compare.open {
            self.rom_compare.focus = true;
            return;
        }
        if let Some((table, scale)) = self.selected_comparison_table() {
            self.rom_compare.table = table;
            self.rom_compare.scale = scale;
        }
        self.rom_compare.open = true;
    }

    pub(super) fn draw_rom_compare(&mut self, ctx: &Context) {
        if !self.rom_compare.open {
            return;
        }
        let selection = self.selected_comparison_table();
        let connected = self.session.worker.status.load().connected;
        let have_rom = self.session.rom.lock().unwrap().is_some();
        let session = &self.session;
        let defs = &self.defs_path_text;
        let p = &mut self.rom_compare;
        p.poll();

        // A native window, so it can be maximized, moved to another monitor
        // and made larger than the main window.
        let id = egui::ViewportId::from_hash_of("rom-compare");
        let mut builder = egui::ViewportBuilder::default()
            .with_title("ROM comparison — RLiveTuner")
            .with_min_inner_size([640.0, 420.0]);
        // Only seed geometry when opening. Windows owns it from then on.
        if p.placement.is_none() {
            let size = egui::vec2(1180.0, 820.0)
                .min(available_inner(ctx) - egui::vec2(30.0, 20.0))
                .max(egui::vec2(640.0, 420.0));
            builder = builder.with_inner_size(size);
            if let Some(pos) = initial_position(ctx, size) {
                builder = builder.with_position(pos);
            }
        }
        if std::mem::take(&mut p.focus) {
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
        }
        let mut closed = false;
        ctx.show_viewport_immediate(id, builder, |ui, class| {
            let placement = p.placement.get_or_insert_default();
            if class == egui::ViewportClass::Immediate {
                placement.on_open(ui);
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(10.0))
                .show(ui, |ui| {
                    p.contents(ui, session, defs, selection.as_ref(), have_rom, connected);
                });
            closed |= ui.input(|i| i.viewport().close_requested());
        });
        if closed {
            p.open = false;
            p.placement = None;
        }
    }
}

impl ComparePanel {
    fn contents(
        &mut self,
        ui: &mut Ui,
        session: &Arc<Session>,
        defs: &str,
        selection: Option<&(String, usize)>,
        have_rom: bool,
        connected: bool,
    ) {
        egui::Panel::top("rom_compare_form").show(ui, |ui| {
            // Loading a picked table leaves the form usable.
            let busy = self.rx.is_some() && self.picked.is_none();
            let run = ui
                .add_enabled_ui(!busy, |ui| self.form(ui, selection, have_rom, connected))
                .inner;
            if run {
                self.start(session.clone(), ui.ctx(), defs);
            }
            if !self.ecu
                && let Some(v) = &self.output
            {
                for (role, key) in [("Before", "before"), ("After", "after")] {
                    let src = &v[key];
                    let line = format!("{role}: {} · {}", text(&src["label"]), text(&src["xmlid"]));
                    ui.add(egui::Label::new(RichText::new(line).weak()).truncate());
                }
            }
            ui.add_space(4.0);
        });
        if self.output.is_none() {
            egui::CentralPanel::default().show(ui, |ui| {
                if self.rx.is_some() {
                    ui.spinner();
                    ui.label("Comparing…");
                } else if let Some(e) = &self.error {
                    ui.colored_label(theme::BAD, e);
                }
            });
        } else if self.ecu {
            egui::CentralPanel::default().show(ui, |ui| {
                if let Some(v) = &self.output {
                    flash_result(ui, v);
                }
            });
        } else {
            let mut load = egui::Panel::left("rom_compare_tables")
                .default_size(360.0)
                .size_range(200.0..=700.0)
                .show(ui, |ui| self.table_list(ui))
                .inner;
            egui::CentralPanel::default().show(ui, |ui| load |= self.table_detail(ui));
            if load {
                self.load_picked(session.clone(), ui.ctx());
            }
        }
    }

    /// The tables that differ. True when one was picked.
    fn table_list(&mut self, ui: &mut Ui) -> bool {
        let Some(tables) = self.output.as_ref().and_then(|v| v["tables"].as_array()) else {
            return false;
        };
        if tables.is_empty() {
            ui.label("No table or definition differences found.");
            return false;
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Filter tables")
                .desired_width(f32::INFINITY),
        );
        let filter = self.filter.trim().to_lowercase();
        let shown: Vec<&Value> = tables
            .iter()
            .filter(|t| text(&t["name"]).to_lowercase().contains(&filter))
            .collect();
        ui.weak(if shown.len() == tables.len() {
            format!("{} tables differ", tables.len())
        } else {
            format!("{} of {} tables that differ", shown.len(), tables.len())
        });
        let mut pick = None;
        let row = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("rom_compare_table_rows")
            .auto_shrink(false)
            .show_rows(ui, row, shown.len(), |ui, rows| {
                for t in &shown[rows] {
                    let name = text(&t["name"]);
                    let changes = changes(t);
                    let button =
                        egui::Button::selectable(self.picked.as_deref() == Some(name), name)
                            .right_text(RichText::new(&changes).weak())
                            .truncate()
                            .min_size(egui::vec2(ui.available_width(), row));
                    if ui
                        .add(button)
                        .on_hover_text(format!("{name}\n{changes}"))
                        .clicked()
                    {
                        pick = Some(name.to_owned());
                    }
                }
            });
        let picked = pick.is_some();
        if picked {
            self.picked = pick;
            self.picked_scale = 0;
        }
        picked
    }

    /// The picked table's cells. True when they must be loaded again.
    fn table_detail(&mut self, ui: &mut Ui) -> bool {
        let Some(name) = &self.picked else {
            if self.output.as_ref().is_some_and(|v| v["table_count"] != 0) {
                ui.weak("Select a table to see its data.");
            }
            return false;
        };
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            ui.strong(name);
            ui.label("Scale index");
            reload = ui
                .add(
                    egui::DragValue::new(&mut self.picked_scale)
                        .range(0..=99)
                        .speed(0.1),
                )
                .changed();
        });
        let detail = self.output.as_ref().map(|v| &v["detail"]);
        if let Some(e) = &self.error {
            ui.colored_label(theme::BAD, e);
        } else if let Some(d) = detail.filter(|d| d["table"] == name.as_str()) {
            definition_changes(ui, d);
            heat_grid(ui, d, name, "After − before");
        } else {
            ui.spinner();
        }
        reload
    }
}

/// What differs in one table of the revision summary.
fn changes(t: &Value) -> String {
    let mut parts = Vec::new();
    match t["changed_cells"].as_u64() {
        Some(0) => {}
        Some(1) => parts.push("1 cell".to_owned()),
        Some(n) => parts.push(format!("{n} cells")),
        None => parts.push(text(&t["status"]).replace('_', " ")),
    }
    for (key, label) in [
        ("axes_changed", "axes"),
        ("definition_changed", "definition"),
    ] {
        if t[key] == true {
            parts.push(label.to_owned());
        }
    }
    if parts.is_empty() {
        parts.push("bytes".to_owned());
    }
    parts.join(" · ")
}

fn definition_changes(ui: &mut Ui, detail: &Value) {
    if detail["definition_changed"] != true {
        return;
    }
    for (label, key) in [
        ("Before def", "before_definition"),
        ("After def", "after_definition"),
    ] {
        let d = &detail[key];
        if !d.is_null() {
            ui.label(format!(
                "{label}: {}×{} · {} · {} · {} · offset {}",
                number(&d["width"]),
                number(&d["height"]),
                text(&d["storage"]),
                text(&d["units"]),
                text(&d["formula"]),
                d["offset"]
                    .as_u64()
                    .map_or("–".into(), |n| format!("{n:#x}"))
            ));
        }
    }
}

fn flash_result(ui: &mut Ui, v: &Value) {
    let different = number(&v["different_bytes"]);
    ui.colored_label(
        if different == 0 {
            theme::GOOD
        } else {
            theme::BAD
        },
        format!(
            "{different} of {} compared bytes differ · ECU calibration {}",
            number(&v["bytes_compared"]),
            text(&v["calibration_id"])
        ),
    );
    if let Some(path) = v["rom_path"].as_str() {
        ui.label(path);
    }
    ui.label("Snapshot only. Compare again after editing the ROM or changing the ECU link.");
    if let Some(spans) = v["spans"].as_array() {
        for span in spans {
            ui.label(format!(
                "File offset {:#x} · ECU address {:#x} · {} bytes",
                number(&span["offset"]),
                number(&span["address"]),
                number(&span["length"])
            ));
        }
    }
    if different > 0 {
        ui.collapsing(
            if v["sample_truncated"] == true {
                "First 128 byte differences"
            } else {
                "Byte differences"
            },
            |ui| {
                let Some(items) = v["mismatches"].as_array() else {
                    return;
                };
                // Leave room for the table grid below.
                let share = if v["detail"].is_null() { 1.0 } else { 0.4 };
                egui::ScrollArea::vertical()
                    .id_salt("rom_compare_bytes")
                    .max_height(ui.available_height() * share)
                    .show(ui, |ui| {
                        for b in items {
                            ui.monospace(format!(
                                "{:#08x}: {:02X} ROM → {:02X} ECU",
                                number(&b["address"]),
                                number(&b["rom"]),
                                number(&b["ecu"])
                            ));
                        }
                    });
            },
        );
    }
    if !v["detail"].is_null() {
        ui.strong(text(&v["table"]));
        heat_grid(ui, &v["detail"], text(&v["table"]), "ECU flash − open ROM");
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("–")
}
fn number(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn heat_grid(ui: &mut Ui, d: &Value, table: &str, label: &str) {
    let Some(cells) = d["cells"].as_array() else {
        ui.label(text(&d["status"]).replace('_', " "));
        return;
    };
    ui.label(format!(
        "{label} · {} · {} changed cells · {} unavailable",
        text(&d["units"]),
        number(&d["changed_cells"]),
        number(&d["unavailable_cells"])
    ));
    ui.label("Blue = decrease; red = increase. Darker cells are closer to zero.");
    if d["axes_changed"] == true {
        ui.colored_label(
            theme::WARN,
            "Axes differ: deltas compare cell positions, not matching breakpoints.",
        );
    }
    let axes = &d["axes"];
    let fmt_axis = |role: &str, axis: &str, i: usize| {
        let val = axes[role][axis]
            .get(i)
            .and_then(Value::as_f64)
            .map_or("–".into(), |n| format!("{n:.4}"));
        let units = axes[role]["units"][usize::from(axis == "y")]
            .as_str()
            .unwrap_or("");
        format!("{val} {units}")
    };
    let max = d["max_abs_delta"].as_f64().unwrap_or(0.0);
    let width = (number(&d["width"]) as usize).max(1);
    egui::ScrollArea::both()
        .id_salt((label, table))
        .auto_shrink(false)
        .show(ui, |ui| {
            egui::Grid::new((label, table, "grid"))
                .min_col_width(63.0)
                .show(ui, |ui| {
                    ui.weak("Y / X");
                    for x in 0..width {
                        ui.monospace(format!("{x}")).on_hover_text(format!(
                            "X before: {}\nX after: {}",
                            fmt_axis("before", "x", x),
                            fmt_axis("after", "x", x)
                        ));
                    }
                    ui.end_row();
                    for (y, row) in cells.chunks(width).enumerate() {
                        ui.monospace(format!("{y}")).on_hover_text(format!(
                            "Y before: {}\nY after: {}",
                            fmt_axis("before", "y", y),
                            fmt_axis("after", "y", y)
                        ));
                        for c in row {
                            let value = c["delta"].as_f64();
                            let neutral = Color32::from_rgb(43, 46, 51);
                            let fill = if let Some(delta) = value.filter(|&v| v != 0.0 && max > 0.0)
                            {
                                let target = if delta < 0.0 {
                                    Color32::from_rgb(56, 133, 240)
                                } else {
                                    Color32::from_rgb(245, 101, 70)
                                };
                                neutral
                                    .lerp_to_gamma(target, (0.18 + 0.82 * delta.abs() / max) as f32)
                            } else {
                                neutral
                            };
                            let caption = match value {
                                None => "–".to_owned(),
                                Some(0.0) => "0".to_owned(),
                                Some(v) if v.abs() < 0.001 || v.abs() >= 10000.0 => {
                                    format!("{v:+.2e}")
                                }
                                Some(v) => format!("{v:+.3}"),
                            };
                            let cell = egui::Frame::new()
                                .fill(fill)
                                .corner_radius(2)
                                .inner_margin(3)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(caption).monospace().color(heat_text(fill)),
                                    )
                                });
                            cell.response.on_hover_text(format!(
                                "Before: {}\nAfter: {}\nDelta: {} {}",
                                c["before"],
                                c["after"],
                                c["delta"],
                                text(&d["units"])
                            ));
                        }
                        ui.end_row();
                    }
                });
        });
}
