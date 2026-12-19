//! The Editor comparison window uses the same tools as the copilot/MCP.
use super::map_grid_ui::heat_text;
use super::{RtApp, Session, theme};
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
    table: String,
    scale: usize,
    offset: String,
    length: String,
    rx: Option<Receiver<Result<Value, String>>>,
    output: Option<Result<Value, String>>,
}

impl ComparePanel {
    pub(super) fn open_archived(&mut self, vid: &str, a: &TuneRev, b: &TuneRev) {
        *self = Self {
            open: true,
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
        self.output = Some(result);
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
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.ecu, false, "ROM revisions / definitions");
            ui.selectable_value(&mut self.ecu, true, "Open ROM vs ECU flash");
        });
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
        if !self.ecu || !self.byte_range {
            ui.horizontal_wrapped(|ui| {
                ui.label("Exact table name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.table)
                        .hint_text(if self.ecu {
                            "Required"
                        } else {
                            "Blank = summary only"
                        })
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

    fn start(&mut self, session: Arc<Session>, ctx: &Context, defs: &str) {
        let table = self.table.trim();
        let mut args = json!({"scale_idx":self.scale});
        let tool = if self.ecu {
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
                        self.output = Some(Err(
                            "Enter a decimal or 0x-prefixed file offset and a decimal byte length."
                                .into(),
                        ));
                        return;
                    }
                }
            } else {
                args["table"] = json!(table);
            }
            "compare_rom_to_ecu_flash"
        } else {
            if let Some(before) = self.before.args(defs) {
                args["before"] = before;
            }
            if let Some(after) = self.after.args(defs) {
                args["after"] = after;
            }
            if !table.is_empty() {
                args["table"] = json!(table);
            }
            "compare_rom_revisions"
        };
        let (tx, rx) = unbounded();
        let ctx = ctx.clone();
        self.output = None;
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
        let p = &mut self.rom_compare;
        p.poll();
        let mut open = p.open;
        egui::Window::new("ROM comparison")
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .open(&mut open)
            .default_width(730.0)
            .vscroll(true)
            .show(ctx, |ui| {
                let busy = p.rx.is_some();
                let run = ui
                    .add_enabled_ui(!busy, |ui| {
                        p.form(ui, selection.as_ref(), have_rom, connected)
                    })
                    .inner;
                if busy {
                    ui.spinner();
                    ui.label("Comparing…");
                }
                if run {
                    p.start(self.session.clone(), ctx, &self.defs_path_text);
                }
                let Some(output) = &p.output else {
                    return;
                };
                ui.separator();
                let table = match output {
                    Err(e) => {
                        ui.colored_label(theme::BAD, e);
                        None
                    }
                    Ok(v) if v["bytes_compared"].is_number() => {
                        flash_result(ui, v);
                        None
                    }
                    Ok(v) => revision_result(ui, v),
                };
                if let Some(table) = table
                    && !busy
                {
                    p.table = table;
                    p.ecu = false;
                    p.start(self.session.clone(), ctx, &self.defs_path_text);
                }
            });
        p.open = open;
    }
}

fn revision_result(ui: &mut Ui, v: &Value) -> Option<String> {
    for (role, key) in [("Before", "before"), ("After", "after")] {
        let src = &v[key];
        ui.label(format!(
            "{role}: {} · {}",
            text(&src["label"]),
            text(&src["xmlid"])
        ));
    }
    if !v["detail"].is_null() {
        ui.strong(text(&v["detail"]["table"]));
        if v["detail"]["definition_changed"] == true {
            for (label, key) in [
                ("Before def", "before_definition"),
                ("After def", "after_definition"),
            ] {
                let d = &v["detail"][key];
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
        heat_grid(ui, &v["detail"], "After − before");
    }
    let mut pick = None;
    if let Some(tables) = v["tables"].as_array() {
        if tables.is_empty() {
            ui.label("No table or definition differences found.");
        } else {
            ui.strong("Table summary — click a table for the full grid");
            egui::ScrollArea::vertical()
                .id_salt("revision-table-summary")
                .max_height(170.0)
                .show(ui, |ui| {
                    for t in tables {
                        let name = text(&t["name"]);
                        let status = if let Some(n) = t["changed_cells"].as_u64() {
                            format!("{n} changed cells")
                        } else {
                            text(&t["status"]).replace('_', " ")
                        };
                        let def = if t["definition_changed"] == true {
                            " · definition"
                        } else {
                            ""
                        };
                        let axes = if t["axes_changed"] == true {
                            " · axes"
                        } else {
                            ""
                        };
                        let raw = if t["raw_changed"] == true {
                            " · bytes"
                        } else {
                            ""
                        };
                        if ui
                            .button(format!("{name} — {status}{def}{axes}{raw}"))
                            .clicked()
                        {
                            pick = Some(name.to_owned());
                        }
                    }
                });
        }
    }
    pick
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
    if !v["detail"].is_null() {
        ui.strong(text(&v["table"]));
        heat_grid(ui, &v["detail"], "ECU flash − open ROM");
    }
    if different > 0 {
        ui.collapsing(
            if v["sample_truncated"] == true {
                "First 128 byte differences"
            } else {
                "Byte differences"
            },
            |ui| {
                if let Some(items) = v["mismatches"].as_array() {
                    for b in items {
                        ui.monospace(format!(
                            "{:#08x}: {:02X} ROM → {:02X} ECU",
                            number(&b["address"]),
                            number(&b["rom"]),
                            number(&b["ecu"])
                        ));
                    }
                }
            },
        );
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("–")
}
fn number(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn heat_grid(ui: &mut Ui, d: &Value, label: &str) {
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
        .id_salt(label)
        .max_height(310.0)
        .show(ui, |ui| {
            egui::Grid::new((label, "grid"))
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
