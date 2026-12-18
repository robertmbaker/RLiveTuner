//! Telemetry tab: stacked graphs, live or from a saved log, and the scrub strip.

use egui::{Color32, FontId, Pos2, Rect, Sense, Shape, Stroke, Ui};

use rt_comms::worker::{LogData, read_log_csv};

use super::{RtApp, Tab, fmt};
use crate::theme;

/// telemetry windows: view scaling caps at 30 s — live mode always
/// trails the live edge, file mode scrubs; neither ever stretches a
/// graph across a multi-hour log where one pixel = tens of seconds
pub(super) const MAX_TELEM_WINDOW_S: f64 = 30.0;

pub(super) const DEFAULT_TELEM_WINDOW_S: f64 = 30.0;

/// fixed resolution of the scrub strip activity overview
pub(super) const ACTIVITY_BUCKETS: usize = 480;

/// stacked-graph palette: distinct hues on the VSCode dark background
pub(super) const SERIES_COLORS: [Color32; 8] = [
    theme::GOOD,
    Color32::from_rgb(0x56, 0xB6, 0xE6),
    Color32::from_rgb(0xC5, 0x86, 0xC0),
    theme::WARN,
    theme::BAD,
    Color32::from_rgb(0xDC, 0xD8, 0x67),
    Color32::from_rgb(0x8A, 0xC9, 0x8F),
    Color32::from_rgb(0xD4, 0xA0, 0x6A),
];

/// first index with `t[i] >= x` (t sorted ascending; ms for file logs)
pub(super) fn lower_idx(t: &[f64], x: f64) -> usize {
    let (mut lo, mut hi) = (0usize, t.len());
    while lo < hi {
        let m = (lo + hi) / 2;
        if t[m] < x {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    lo
}

/// first index with `t[i] > x`
pub(super) fn upper_idx(t: &[f64], x: f64) -> usize {
    let (mut lo, mut hi) = (0usize, t.len());
    while lo < hi {
        let m = (lo + hi) / 2;
        if t[m] <= x {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    lo
}

/// tri-color heat: cold blue -> yellow -> hot red at full saturation
/// (min/max are the current view's); pair with heat_text() for contrast
/// bucketed activity overview of a whole log, one score in 0..=1
/// per strip column: the mean of per-parameter normalized |v|
/// across every logged column (each param min-max normalized over
/// the file, so quiet and loud signals both light up). Buckets
/// containing a knock EVENT are pinned to 1.0 so they always read
/// red — that is the point: zero in on pulls/knock at a glance.
/// Knock CORRECTION/ADVANCE params are normal signal, not events
/// (advance is nonzero in normal operation), so they contribute
/// to activity but never force red.
/// activity color ramp: deep blue (quiet) -> teal -> amber (busy).
/// never red -- red belongs to knock alone
pub(super) fn scrub_tint(s: f32) -> Color32 {
    let (a, b, f) = if s < 0.5 {
        ([0x2cu8, 0x6b, 0xb0], [0x3c, 0xb4, 0xa0], (s * 2.0))
    } else {
        ([0x3cu8, 0xb4, 0xa0], [0xdb, 0xb5, 0x3a], (s - 0.5) * 2.0)
    };
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f) as u8;
    Color32::from_rgb(m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]))
}

/// one scrub-strip column: 0..1 contrast-normalized activity plus the
/// knock-event flag (knock is the ONLY thing that paints red)
#[derive(Clone, Copy, Default, PartialEq)]
pub struct ActivityBucket {
    pub score: f32,
    pub knock: bool,
}

pub fn log_activity_overview(
    ld: &LogData,
    buckets: usize,
    include: Option<&std::collections::HashSet<String>>,
) -> Vec<ActivityBucket> {
    let mut raw = vec![0f64; buckets];
    let mut seen = vec![false; buckets];
    let mut knock_hit = vec![false; buckets];
    let empty = || (0..buckets).map(|_| ActivityBucket::default()).collect();
    if ld.times_ms.is_empty() || buckets == 0 {
        return empty();
    }
    let t_lo = ld.times_ms[0];
    let t_hi = ld.times_ms[ld.times_ms.len() - 1];
    let span = (t_hi - t_lo).max(1.0);
    let bucket_of = |t: f64| -> usize {
        (((t - t_lo) / span) * buckets as f64).clamp(0.0, (buckets - 1) as f64) as usize
    };
    let is_knock_event = |name: &str| -> bool {
        let n = name.to_lowercase();
        n.contains("knock") && !n.contains("correction") && !n.contains("advance")
    };
    // "activity" = how much each parameter MOVED in this bucket, as a
    // fraction of its own full-log swing. Steady signals (cruise RPM,
    // coolant) contribute ~0; pulls, tip-ins, gear snaps and throttle
    // stabs light up. Mean |value| would just report "engine on".
    let mut bmin = vec![0f64; buckets];
    let mut bmax = vec![0f64; buckets];
    for (ci, col) in ld.columns.iter().enumerate() {
        let (vmin, vmax) = col
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |mut a, &v| {
                if v.is_finite() {
                    a.0 = a.0.min(v);
                    a.1 = a.1.max(v);
                }
                a
            });
        if !vmin.is_finite() || vmax - vmin < 1e-12 {
            continue; // constant column carries no signal
        }
        let range = vmax - vmin;
        if let Some(inc) = include {
            match ld.names.get(ci) {
                Some(n) if inc.contains(n) => {}
                _ => continue, // not graphed in the telemetry tab: ignore
            }
        }
        let knock = ld.names.get(ci).map(|n| is_knock_event(n)).unwrap_or(false);
        bmin.fill(f64::INFINITY);
        bmax.fill(f64::NEG_INFINITY);
        for (j, &t) in ld.times_ms.iter().enumerate() {
            let v = match col.get(j).copied() {
                Some(v) if v.is_finite() => v,
                _ => continue,
            };
            let b = bucket_of(t);
            if knock {
                // Subaru knock sensor raw: -1 is the NO-EVENT sentinel
                // and 0 is equally quiescent. Only values past the
                // sentinel (retard magnitude, e.g. -8) are real hits --
                // abs()>0 flagged every sample and painted the strip
                // solid red on any car logging its knock columns.
                if v < -1.0 {
                    knock_hit[b] = true; // knock event: always red
                }
                continue;
            }
            if v < bmin[b] {
                bmin[b] = v;
            }
            if v > bmax[b] {
                bmax[b] = v;
            }
            seen[b] = true;
        }
        for b in 0..buckets {
            if bmin[b].is_finite() {
                raw[b] += (bmax[b] - bmin[b]) / range;
            }
        }
    }
    // contrast normalization against THIS log's own baseline: hundreds
    // of columns all wiggle a little, so absolute scores saturate.
    // p60 -> black, p95 -> brightest. A perfectly uniform log has no
    // standout moments and reads as one quiet neutral band instead of
    // a wall of red.
    let mut sorted: Vec<f64> = raw
        .iter()
        .enumerate()
        .filter(|(b, _)| seen[*b])
        .map(|(_, s)| *s)
        .collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |q: f64| -> f64 {
        if sorted.is_empty() {
            0.0
        } else {
            let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
            sorted[i]
        }
    };
    // p10/p99 (not p60/p95): sparse single-column events still reach
    // full brightness because a handful of hot buckets never move p99
    let (lo, hi) = (pct(0.10), pct(0.99));
    let flat = hi - lo < 1e-9;
    (0..buckets)
        .map(|b| {
            if knock_hit[b] {
                ActivityBucket {
                    score: 1.0,
                    knock: true,
                }
            } else if !seen[b] {
                ActivityBucket::default()
            } else if flat {
                // uniform activity everywhere: nothing stands out
                ActivityBucket {
                    score: 0.4,
                    knock: false,
                }
            } else {
                ActivityBucket {
                    score: (((raw[b] - lo) / (hi - lo)).clamp(0.0, 1.0)) as f32,
                    knock: false,
                }
            }
        })
        .collect()
}

pub(super) fn border(painter: &egui::Painter, rect: Rect) {
    let s = Stroke::new(1.0, Color32::from_rgb(0x3F, 0x3F, 0x46));
    for [a, b] in [
        [rect.left_top(), rect.right_top()],
        [rect.right_top(), rect.right_bottom()],
        [rect.right_bottom(), rect.left_bottom()],
        [rect.left_bottom(), rect.left_top()],
    ] {
        painter.line_segment([a, b], s);
    }
}

impl RtApp {
    /// Telemetry parameter list: one row per LOGGED parameter; the
    /// checkbox toggles its graph. Parameters the Logger does not
    /// collect cannot be graphed, so they do not appear at all — the
    /// way to graph more is to log more (Logger tab).
    pub(super) fn telemetry_sidebar(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        // graph ticks are UI state over the current column set; a
        // republished column list (defs swap at connect) restarts them
        if self.telem_show.len() != cols.len() {
            self.telem_show = vec![false; cols.len()];
        }
        ui.heading("Parameters");
        // file mode: the list is the FILE's own columns -- viewing a
        // log needs no adapter, no logging session, nothing live
        if self.telem_source_file {
            let file_cols: Vec<(String, String, f64)> = self
                .log_data
                .as_ref()
                .map(|ld| {
                    let cols = self.session.column_list();
                    ld.names
                        .iter()
                        .enumerate()
                        .map(|(j, n)| {
                            let unit = cols
                                .iter()
                                .find(|c| &c.0 == n)
                                .map(|c| c.1.clone())
                                .unwrap_or_default();
                            let last = ld
                                .columns
                                .get(j)
                                .and_then(|c| c.iter().rev().find(|v| v.is_finite()))
                                .copied()
                                .unwrap_or(f64::NAN);
                            (n.clone(), unit, last)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if file_cols.is_empty() {
                ui.label(
                    egui::RichText::new("no log loaded \u{2014} use Open log\u{2026}")
                        .color(theme::MUTED),
                );
                return;
            }
            ui.label(
                egui::RichText::new(format!(
                    "\u{2610} tick row or name = graph \u{b7} {} columns in {}",
                    file_cols.len(),
                    self.log_data
                        .as_ref()
                        .map(|ld| {
                            ld.path
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        })
                        .unwrap_or_default(),
                ))
                .small()
                .color(theme::MUTED),
            );
            ui.horizontal(|ui| {
                if ui
                    .button("All")
                    .on_hover_text("graph every column in the file")
                    .clicked()
                {
                    self.telem_show_file
                        .extend(file_cols.iter().cloned().map(|c| c.0));
                }
                if ui
                    .button("None")
                    .on_hover_text("clear all graphs")
                    .clicked()
                {
                    self.telem_show_file.clear();
                }
            });
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, unit, v) in &file_cols {
                        let on = self.telem_show_file.contains(name);
                        let frame = egui::Frame::new()
                            .fill(if on {
                                Color32::from_rgb(0x09, 0x47, 0x70)
                            } else {
                                theme::SIDE
                            })
                            .inner_margin(egui::Margin::symmetric(4, 2));
                        frame.show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let mut graph = on;
                                if ui
                                    .checkbox(&mut graph, "")
                                    .on_hover_text("graph this column from the file")
                                    .changed()
                                {
                                    if graph {
                                        self.telem_show_file.insert(name.clone());
                                    } else {
                                        self.telem_show_file.remove(name);
                                    }
                                }
                                let has_unit = !unit.is_empty();
                                let unit_w = if has_unit {
                                    46.0f32.min(ui.available_width())
                                } else {
                                    0.0
                                };
                                let value_w = 120.0f32.min(ui.available_width() - unit_w);
                                let name_w =
                                    (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                                let name_btn =
                                    egui::Button::selectable(on, name.as_str()).truncate();
                                if ui
                                    .add_sized([name_w, 16.0], name_btn)
                                    .on_hover_text("click to graph this column")
                                    .clicked()
                                {
                                    if on {
                                        self.telem_show_file.remove(name);
                                    } else {
                                        self.telem_show_file.insert(name.clone());
                                    }
                                }
                                if has_unit {
                                    ui.add_sized(
                                        [unit_w, 14.0],
                                        egui::Label::new(
                                            egui::RichText::new(unit.clone())
                                                .color(theme::MUTED)
                                                .size(11.0),
                                        )
                                        .truncate()
                                        .halign(egui::Align::RIGHT),
                                    );
                                }
                                ui.add_sized(
                                    [value_w, 14.0],
                                    egui::Label::new(egui::RichText::new(fmt(*v)).monospace())
                                        .truncate()
                                        .halign(egui::Align::RIGHT),
                                );
                            });
                        });
                    }
                });
            return;
        }
        ui.label(
            egui::RichText::new("\u{2610} tick row or name = graph \u{b7} only logged params")
                .small()
                .color(theme::MUTED),
        );
        let st = self.session.worker.status.load_full();
        if !st.params_source.is_empty() {
            ui.label(egui::RichText::new(st.params_source.clone()).weak().small());
        }
        let logged: Vec<usize> = (0..cols.len())
            .filter(|i| snap.enabled.get(*i).copied().unwrap_or(false))
            .collect();
        if !logged.is_empty() {
            // select/deselect graphs in bulk: "all" means every LOGGED
            // param (unlogged ones cannot be graphed at all)
            ui.horizontal(|ui| {
                if ui
                    .button("All")
                    .on_hover_text(format!(
                        "graph every logged parameter ({} total)",
                        logged.len()
                    ))
                    .clicked()
                {
                    for &i in &logged {
                        self.telem_show[i] = true;
                    }
                }
                if ui
                    .button("None")
                    .on_hover_text("clear all graphs")
                    .clicked()
                {
                    for &i in &logged {
                        self.telem_show[i] = false;
                    }
                }
            });
        }
        if logged.is_empty() {
            ui.label(
                egui::RichText::new(
                    "nothing is being logged \u{2014} tick parameters on the Logger tab first",
                )
                .color(theme::MUTED),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for &i in &logged {
                    let (name, unit) = &cols[i];
                    let v = snap.values.get(i).copied().unwrap_or(f64::NAN);
                    let frame = egui::Frame::new()
                        .fill(if self.telem_show[i] {
                            Color32::from_rgb(0x09, 0x47, 0x70)
                        } else {
                            theme::SIDE
                        })
                        .inner_margin(egui::Margin::symmetric(4, 2));
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let mut graph = self.telem_show[i];
                            if ui
                                .checkbox(&mut graph, "")
                                .on_hover_text("graph this parameter on the Telemetry tab")
                                .changed()
                            {
                                self.telem_show[i] = graph;
                            }
                            let has_unit = !unit.is_empty();
                            let unit_w = if has_unit {
                                46.0f32.min(ui.available_width())
                            } else {
                                0.0
                            };
                            let value_w = 120.0f32.min(ui.available_width() - unit_w);
                            let name_w = (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                            // the name is a second toggle target so the
                            // whole row responds, not just the tiny box
                            let name_btn =
                                egui::Button::selectable(self.telem_show[i], name.as_str())
                                    .truncate();
                            if ui
                                .add_sized([name_w, 16.0], name_btn)
                                .on_hover_text("click to graph this parameter")
                                .clicked()
                            {
                                self.telem_show[i] = !self.telem_show[i];
                            }
                            if has_unit {
                                ui.add_sized(
                                    [unit_w, 14.0],
                                    egui::Label::new(
                                        egui::RichText::new(unit.clone())
                                            .color(theme::MUTED)
                                            .size(11.0),
                                    )
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                                );
                            }
                            ui.add_sized(
                                [value_w, 14.0],
                                egui::Label::new(egui::RichText::new(fmt(v)).monospace())
                                    .truncate()
                                    .halign(egui::Align::RIGHT),
                            );
                        });
                    });
                }
            });
    }

    pub(super) fn telemetry_tab(&mut self, ui: &mut Ui) {
        if self.log_comparison.active {
            if let Some(draft) = self.log_comparison.show(ui) {
                self.set_ai_open(true);
                self.chat_input = draft;
            }
            return;
        }
        // graphing list: only parameters the Logger collects appear here,
        // and the checkbox ticks the GRAPH (not the collection)
        egui::Panel::left("telem_params")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| self.telemetry_sidebar(ui));

        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(!self.telem_source_file, "Live")
                .on_hover_text("trace the running session")
                .clicked()
            {
                self.telem_source_file = false;
            }
            let file_label = self
                .log_data
                .as_ref()
                .and_then(|ld| {
                    ld.path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "no log loaded".into());
            if ui
                .selectable_label(self.telem_source_file, format!("File: {file_label}"))
                .on_hover_text("view a saved log; disabled until one is loaded")
                .clicked()
            {
                if self.log_data.is_some() {
                    self.telem_source_file = true;
                }
            }
            if ui.button("Open log\u{2026}").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Log files", &["csv", "log", "rlt"])
                    .set_title("View log in telemetry")
                    .pick_file()
                {
                    self.start_log_load(path);
                }
            }
            if ui.button("Compare logs…").clicked() {
                let paths = if self.telem_source_file {
                    self.log_data.iter().map(|log| log.path.clone()).collect()
                } else {
                    Vec::new()
                };
                self.start_log_overlay(paths);
            }
            ui.add_space(12.0);
            ui.label("window");
            ui.add(
                egui::DragValue::new(&mut self.telem_window_s)
                    .speed(0.5)
                    .suffix(" s")
                    .range(1.0..=MAX_TELEM_WINDOW_S),
            );
            if ui
                .button(if self.telem_legend {
                    "legend \u{25be}"
                } else {
                    "legend \u{25b8}"
                })
                .on_hover_text("show/hide the graph legend")
                .clicked()
            {
                self.telem_legend = !self.telem_legend;
            }
            if self.log_loading {
                ui.spinner();
            }
            if !self.log_note.is_empty() {
                ui.colored_label(theme::MUTED, &self.log_note);
            }
        });
        ui.separator();
        self.telemetry_charts(ui);
    }

    /// Enter comparison mode and asynchronously add saved recordings.
    pub fn start_log_overlay(&mut self, paths: Vec<std::path::PathBuf>) {
        self.tab = Tab::Telemetry;
        self.log_comparison.load(paths);
    }

    /// harvest one finished parse (what draw_frame's loop drains;
    /// exposed so tests can assert the channel wiring itself)
    pub fn poll_log_load(&mut self) -> Option<Result<rt_comms::worker::LogData, String>> {
        self.log_rx.try_recv().ok()
    }

    /// spawn a background CSV parse; the result lands in log_rx and
    /// draw_frame's harvest loop clears the spinner (seam so the
    /// wiring is testable without the modal file dialog)
    pub fn start_log_load(&mut self, path: std::path::PathBuf) {
        self.log_loading = true;
        self.log_note = "parsing\u{2026}".into();
        let tx = self.log_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_log_csv(&path).map_err(|e| e.to_string()));
        });
    }

    /// stacked graphs: one relative-scale strip per shown parameter,
    /// all strips sharing the same time window; only parameters the
    /// Logger collects can be shown
    pub(super) fn telemetry_charts(&mut self, ui: &mut Ui) {
        let cols = self.session.column_list();
        let vis: Vec<usize> = (0..cols.len())
            .filter(|i| self.telem_show.get(*i).copied().unwrap_or(false))
            .collect();
        let live_markers = if self.telem_source_file {
            Vec::new()
        } else {
            self.session.worker.markers.events()
        };
        let markers: Vec<(f64, &str)> = if self.telem_source_file {
            self.log_data
                .iter()
                .flat_map(|ld| ld.markers.iter())
                .map(|m| (m.time_ms / 1000.0, m.label.as_str()))
                .collect()
        } else {
            live_markers
                .iter()
                .map(|m| (m.t_micros as f64 / 1e6, m.label.as_str()))
                .collect()
        };
        if vis.is_empty()
            && markers.is_empty()
            && !(self.telem_source_file && !self.telem_show_file.is_empty())
        {
            ui.colored_label(
                theme::MUTED,
                if self.telem_source_file {
                    "No graphs \u{2014} tick the file's columns in the list (left) to plot them."
                } else {
                    "No graphs \u{2014} tick parameters in the list (left) to graph them. \
                     Only logged parameters appear there \u{2014} enable more on the Logger tab."
                },
            );
            return;
        }
        // time bounds of the active source
        let (mut t_lo, mut t_hi) = if self.telem_source_file {
            match self.log_data.as_ref() {
                Some(ld) if !ld.times_ms.is_empty() => (
                    ld.times_ms[0] / 1e3,
                    ld.times_ms[ld.times_ms.len() - 1] / 1e3,
                ),
                Some(ld) if !ld.markers.is_empty() => (
                    ld.markers[0].time_ms / 1000.0,
                    ld.markers[0].time_ms / 1000.0,
                ),
                _ => {
                    ui.colored_label(theme::MUTED, "no log loaded \u{2014} open one or pick Live");
                    (0.0, 0.0)
                }
            }
        } else {
            let h = self.session.history.lock().unwrap();
            match (h.front(), h.back()) {
                (Some(a), Some(b)) => (a.t_micros as f64 / 1e6, b.t_micros as f64 / 1e6),
                _ => markers.first().map_or((0.0, 0.0), |&(t, _)| (t, t)),
            }
        };
        // File markers extend the scrub strip even when no sample was
        // taken at the marker time. Live markers also advance the tail.
        for &(t, _) in &markers {
            if self.telem_source_file {
                t_lo = t_lo.min(t);
            }
            t_hi = t_hi.max(t);
        }
        let span = (t_hi - t_lo).max(0.0);
        let win = self
            .telem_window_s
            .clamp(1.0, MAX_TELEM_WINDOW_S)
            .min(span.max(0.001));
        let max_left = (t_hi - win).max(t_lo);
        self.telem_scrub = self.telem_scrub.clamp(t_lo, max_left);
        let (w0, w1) = if self.telem_source_file {
            (self.telem_scrub, self.telem_scrub + win)
        } else {
            (t_hi - win, t_hi)
        };

        // overview tracks the CURRENT graph selection: recompute when
        // the file or the ticked column set changes (deferred assignment
        // so the ld borrow ends first)
        if self.telem_source_file {
            let mut refresh: Option<(u64, Vec<ActivityBucket>)> = None;
            if let Some(ld) = self.log_data.as_ref() {
                if !ld.times_ms.is_empty() {
                    use std::hash::{Hash, Hasher};
                    let mut names: Vec<&String> = self.telem_show_file.iter().collect();
                    names.sort();
                    let mut h = std::hash::DefaultHasher::new();
                    ld.path.hash(&mut h);
                    ld.times_ms.len().hash(&mut h);
                    names.hash(&mut h);
                    let sig = h.finish();
                    if sig != self.log_activity_sig {
                        refresh = Some((
                            sig,
                            log_activity_overview(
                                ld,
                                ACTIVITY_BUCKETS,
                                Some(&self.telem_show_file),
                            ),
                        ));
                    }
                }
            }
            if let Some((sig, act)) = refresh {
                self.log_activity_sig = sig;
                self.log_activity = act;
            }
        }

        // decimated series, window-aligned across all strips
        let mut series: Vec<(String, Color32, Vec<(f64, f64)>)> = Vec::new();
        if self.telem_source_file {
            if let Some(ld) = self.log_data.as_ref() {
                let a = lower_idx(&ld.times_ms, w0 * 1e3);
                let b = upper_idx(&ld.times_ms, w1 * 1e3);
                let stride = ((b - a) / 2000).max(1);
                // the FILE's columns drive the strips: names, order and
                // data all come from the CSV header, never the live
                // session column set (which may have changed since)
                let mut k = 0usize;
                for (j, name) in ld.names.iter().enumerate() {
                    if !self.telem_show_file.contains(name) {
                        continue;
                    }
                    let Some(col) = ld.columns.get(j) else {
                        continue;
                    };
                    let pts: Vec<(f64, f64)> = (a..b)
                        .step_by(stride)
                        .filter_map(|j2| {
                            let v = col[j2];
                            v.is_finite().then(|| (ld.times_ms[j2] / 1e3, v))
                        })
                        .collect();
                    series.push((name.clone(), SERIES_COLORS[k % SERIES_COLORS.len()], pts));
                    k += 1;
                }
            }
        } else {
            let h = self.session.history.lock().unwrap();
            let stride = (h.len() / 2000).max(1);
            for (k, &i) in vis.iter().enumerate() {
                let pts: Vec<(f64, f64)> = h
                    .iter()
                    .step_by(stride)
                    .filter_map(|f| {
                        let t = f.t_micros as f64 / 1e6;
                        if t < w0 {
                            return None;
                        }
                        let v = f.values.get(i).copied()?;
                        v.is_finite().then(|| (t, v))
                    })
                    .collect();
                series.push((
                    cols.get(i).map(|c| c.0.clone()).unwrap_or_default(),
                    SERIES_COLORS[k % SERIES_COLORS.len()],
                    pts,
                ));
            }
        }

        // collapsible legend: name + latest in-window value per strip
        if self.telem_legend {
            ui.horizontal_wrapped(|ui| {
                for (name, color, pts) in &series {
                    ui.colored_label(*color, format!("\u{25a0} {name}"));
                    if let Some(p) = pts.last() {
                        ui.label(egui::RichText::new(fmt(p.1)).monospace().size(11.0));
                    }
                    ui.label("   ");
                }
            });
            ui.separator();
        }

        // scrubbable timeline with an activity overview of the whole
        // log: every strip column = one time bucket, blue->teal->amber by
        // contrast-normalized signal MOVEMENT; knock-event buckets red.
        ui.separator();
        if self.telem_source_file && (t_hi > t_lo || !markers.is_empty()) {
            let w0v = w0;
            let w1v = w1;
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{:.1}s", w0v))
                        .monospace()
                        .size(11.0),
                );
                let wide = (ui.available_width() - 170.0).max(80.0);
                let (srect, sres) =
                    ui.allocate_exact_size(egui::vec2(wide, 26.0), egui::Sense::click_and_drag());
                let painter = ui.painter();
                painter.rect_filled(srect, 2.0, theme::BG);
                border(painter, srect);
                // Keep movement bars over the numeric sample span when
                // a leading or trailing marker extends this strip.
                let map_t = |tv: f64| -> f32 {
                    srect.left()
                        + (((tv - t_lo) / (t_hi - t_lo).max(1e-9)) * srect.width() as f64) as f32
                };
                let sample_span = self.log_data.as_ref().and_then(|ld| {
                    Some((
                        map_t(*ld.times_ms.first()? / 1e3),
                        map_t(*ld.times_ms.last()? / 1e3),
                    ))
                });
                if !self.log_activity.is_empty()
                    && let Some((left, right)) = sample_span
                {
                    let nb = self.log_activity.len();
                    let bw = (right - left) / nb as f32;
                    let mid = srect.center().y;
                    for (j, cell) in self.log_activity.iter().enumerate() {
                        let s = cell.score.clamp(0.0, 1.0);
                        let x0 = left + j as f32 * bw;
                        let half = srect.height() * (0.06 + 0.44 * s);
                        let bar = Rect::from_min_max(
                            egui::pos2(x0, mid - half),
                            egui::pos2(x0 + bw + 0.5, mid + half),
                        );
                        // red is RESERVED for knock; ordinary activity runs
                        // blue -> teal -> amber so a busy log never reads as
                        // a wall of knock
                        let col = if cell.knock {
                            Color32::from_rgb(0xE0, 0x30, 0x30)
                        } else {
                            scrub_tint(s)
                        };
                        painter.rect_filled(bar, 0.0, col);
                    }
                }
                // dim outside the visible window, outline the window
                let dim = Color32::from_rgba_unmultiplied(10, 10, 12, 150);
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(srect.left(), srect.top()),
                        egui::pos2(map_t(w0v), srect.bottom()),
                    ),
                    0.0,
                    dim,
                );
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(map_t(w1v), srect.top()),
                        egui::pos2(srect.right(), srect.bottom()),
                    ),
                    0.0,
                    dim,
                );
                painter.rect_stroke(
                    Rect::from_min_max(
                        egui::pos2(map_t(w0v), srect.top() + 1.0),
                        egui::pos2(map_t(w1v), srect.bottom() - 1.0),
                    ),
                    1.0,
                    Stroke::new(1.5, theme::ACCENT),
                    egui::StrokeKind::Middle,
                );
                let ticks: Vec<_> = markers
                    .iter()
                    .map(|&(t, label)| (t, label, theme::GOOD))
                    .collect();
                crate::marker_timeline::paint_ticks(ui, &sres, srect, &ticks, t_lo, t_hi);
                if sres.hovered() {
                    if let Some(p) = sres.hover_pos() {
                        let frac = ((p.x - srect.left()) / srect.width().max(1.0)) as f64;
                        let tv = t_lo + frac.clamp(0.0, 1.0) * (t_hi - t_lo);
                        painter.text(
                            egui::pos2(p.x, srect.top() - 3.0),
                            egui::Align2::CENTER_BOTTOM,
                            format!("{:.1}s", tv),
                            FontId::proportional(10.0),
                            theme::FG,
                        );
                    }
                }
                if (sres.clicked() || sres.dragged()) {
                    if let Some(p) = sres.interact_pointer_pos() {
                        let frac = ((p.x - srect.left()) / srect.width().max(1.0)) as f64;
                        let span_scrub = (max_left - t_lo).max(0.0);
                        self.telem_scrub = t_lo + frac.clamp(0.0, 1.0) * span_scrub;
                    }
                }
                if sres.hovered() {
                    ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
                }
                ui.label(
                    egui::RichText::new(format!("{:.0}s / {win:.0}s window", t_hi))
                        .monospace()
                        .size(11.0),
                );
            });
            ui.label(
                egui::RichText::new(
                    "red = knock \u{b7} bar height/color = how much the parameters MOVED there vs this log\u{2019}s baseline (pulls, tip-ins, shifts glow; steady cruise stays dark) \u{b7} click or drag the strip to jump the \u{2264}30 s window",
                )
                .small()
                .color(theme::MUTED),
            );
        } else if !self.telem_source_file {
            let ticks: Vec<_> = markers
                .iter()
                .map(|&(t, label)| (t, label, theme::GOOD))
                .collect();
            crate::marker_timeline::strip(ui, &ticks, w0, w1);
            ui.colored_label(
                theme::MUTED,
                format!(
                    "live window: last {win:.0} s \u{2014} open a log file to scrub its timeline"
                ),
            );
        }

        // stacked strips: the timeline row above already
        // claimed its height -- strips share what is left

        let n = series.len().max(1);
        let sh = (ui.available_height() / n as f32).max(64.0);
        let strip = |ui: &mut Ui, name: &str, color: Color32, pts: &[(f64, f64)]| {
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), sh), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 2.0, theme::BG);
            border(painter, rect);
            painter.text(
                Pos2::new(rect.left() + 6.0, rect.top() + 3.0),
                egui::Align2::LEFT_TOP,
                name,
                FontId::proportional(11.0),
                color,
            );
            if pts.len() > 1 {
                let vmin = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                let vmax = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
                let (vmin, vmax) = if vmin == vmax {
                    (vmin - 1.0, vmax + 1.0)
                } else {
                    (vmin, vmax)
                };
                painter.text(
                    Pos2::new(rect.right() - 4.0, rect.top() + 3.0),
                    egui::Align2::RIGHT_TOP,
                    format!("{vmin:.2} \u{2026} {vmax:.2}"),
                    FontId::proportional(10.0),
                    theme::MUTED,
                );
                let map = |t: f64, v: f64| -> Pos2 {
                    let x = rect.left()
                        + (((t - w0) / (w1 - w0).max(1e-9)) * rect.width() as f64) as f32;
                    let y = rect.bottom()
                        - (((v - vmin) / (vmax - vmin)) * rect.height() as f64) as f32;
                    Pos2::new(x, y)
                };
                for f in [0.0, 0.5, 1.0] {
                    let v = vmin + f * (vmax - vmin);
                    let p = map(w0, v);
                    painter.line_segment(
                        [Pos2::new(rect.left(), p.y), Pos2::new(rect.right(), p.y)],
                        Stroke::new(0.5, Color32::from_rgb(0x2D, 0x2D, 0x30)),
                    );
                    painter.text(
                        Pos2::new(rect.left() + 4.0, p.y - 8.0),
                        egui::Align2::LEFT_TOP,
                        format!("{v:.2}"),
                        FontId::proportional(10.0),
                        theme::MUTED,
                    );
                }
                let line: Vec<Pos2> = pts.iter().map(|(t, v)| map(*t, *v)).collect();
                painter.add(Shape::line(line, Stroke::new(1.5, color)));
            } else {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "no data in window",
                    FontId::proportional(11.0),
                    theme::MUTED,
                );
            }
            ui.add_space(4.0);
        };
        if sh * n as f32 > ui.available_height() {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, color, pts) in &series {
                        strip(ui, name, *color, pts);
                    }
                });
        } else {
            for (name, color, pts) in &series {
                strip(ui, name, *color, pts);
            }
        }
    }
}
