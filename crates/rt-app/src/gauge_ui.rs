//! Logger gauge tiles and staged editor. All values and mutations come from the shared session.
use egui::{Color32, Frame, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use rt_agent::hub::{GaugeDashboardView, Session};
use rt_core::gauges::{Gauge, GaugeConfig, MAX_GAUGES, Reading, Zone};

use crate::dynamic_push_v2_ui::Source;
use crate::theme;

#[derive(Default)]
pub(crate) struct GaugeUi {
    edit: Option<Edit>,
    error: String,
}

struct Edit {
    base: GaugeConfig,
    draft: GaugeConfig,
    filter: String,
}

#[derive(Clone)]
enum Drag {
    Channel(Gauge),
    Tile(usize),
}

fn save_from_ui(session: &Session, config: &GaugeConfig, base: &GaugeConfig) -> Result<(), String> {
    session.set_gauge_dashboard(config.clone(), Some(base))?;
    session.audit(
        "ui",
        "set_gauge_dashboard",
        &serde_json::json!(config),
        "ok",
    );
    Ok(())
}

fn apply_drop(gauges: &mut Vec<Gauge>, target: usize, drag: &Drag) {
    match drag {
        Drag::Channel(g)
            if gauges.len() < MAX_GAUGES
                && !gauges
                    .iter()
                    .any(|row| row.channel == g.channel && row.unit == g.unit) =>
        {
            gauges.insert(target.min(gauges.len()), g.clone());
        }
        Drag::Tile(from) if *from < gauges.len() && *from != target => {
            let g = gauges.remove(*from);
            // Dropping on an existing row moves the tile to that row's index.
            gauges.insert(target.min(gauges.len()), g);
        }
        _ => {}
    }
}

impl GaugeUi {
    /// The saved gauges, or `plain` tiles until some are arranged, with the
    /// dashboard controls below. `source` says how a channel is collected.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        source: impl Fn(&str) -> Option<Source>,
        plain: impl FnOnce(&mut Ui),
    ) {
        let view = session.gauge_dashboard();
        egui::ScrollArea::vertical()
            .id_salt("gauge-tiles")
            .auto_shrink([false, false])
            .show(ui, |ui| match &view {
                Ok(view) => {
                    if view.config.gauges.is_empty() {
                        plain(ui);
                    } else {
                        tiles(ui, view, source);
                    }
                    ui.add_space(6.0);
                    self.controls(ui, session, view);
                }
                Err(error) => {
                    ui.colored_label(theme::BAD, error);
                    plain(ui);
                }
            });
    }

    fn controls(&mut self, ui: &mut Ui, session: &Session, view: &GaugeDashboardView) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Arrange gauges").clicked() {
                self.edit = Some(Edit {
                    base: view.config.clone(),
                    draft: view.config.clone(),
                    filter: String::new(),
                });
                self.error.clear();
            }
            let mut muted = view.config.muted;
            if ui.checkbox(&mut muted, "Mute alerts").changed() {
                let config = GaugeConfig {
                    muted,
                    ..view.config.clone()
                };
                self.error = save_from_ui(session, &config, &view.config)
                    .err()
                    .unwrap_or_default();
            }
        });
        if self.edit.is_some() {
            self.editor(ui.ctx(), session, view);
        } else if !self.error.is_empty() {
            ui.colored_label(theme::BAD, &self.error);
        }
    }

    fn editor(&mut self, ctx: &egui::Context, session: &Session, view: &GaugeDashboardView) {
        let Some(mut edit) = self.edit.take() else {
            return;
        };
        let mut open = true;
        let mut done = false;
        egui::Window::new("Gauge dashboard")
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .open(&mut open).default_size([560., 510.]).vscroll(true).show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Save dashboard").clicked() {
                        match save_from_ui(session, &edit.draft, &edit.base) {
                            Ok(()) => { self.error.clear(); done = true; }
                            Err(e) => self.error = e,
                        }
                    }
                    if ui.button("Cancel").clicked() { done = true; self.error.clear(); }
                    if edit.base != view.config && ui.button("Reload saved dashboard").clicked() {
                        edit.base = view.config.clone();
                        edit.draft = view.config.clone();
                        self.error.clear();
                    }
                    ui.checkbox(&mut edit.draft.muted, "Mute alerts");
                });
                if !self.error.is_empty() { ui.colored_label(theme::BAD, &self.error); }
                ui.label("Add or drag a logged channel. Thresholds and hysteresis use the displayed unit.");
                ui.label("Critical alerts sound once after debounce; hysteresis applies when re-arming.");
                ui.add(egui::TextEdit::singleline(&mut edit.filter).hint_text("Filter logged channels"));
                let filter = edit.filter.to_lowercase();
                let choices: Vec<_> = view.choices.iter().filter(|c| {
                    (c.channel.to_lowercase().contains(&filter) || c.unit.to_lowercase().contains(&filter)) &&
                    !edit.draft.gauges.iter().any(|g| g.channel == c.channel && g.unit == c.unit)
                }).collect();
                let mut change = None;
                if edit.draft.gauges.len() == MAX_GAUGES {
                    ui.label(format!("Maximum of {MAX_GAUGES} gauges"));
                } else if choices.is_empty() {
                    ui.label("No matching logged channels to add. Select channels in Logger first.");
                } else {
                    egui::ScrollArea::vertical().id_salt("available-gauge-channels").max_height(105.).show(ui, |ui| {
                        for c in choices {
                            let g = new_gauge(c.channel.clone(), c.unit.clone());
                            ui.horizontal(|ui| {
                                drag_handle(ui, Drag::Channel(g.clone()));
                                if ui.add(egui::Button::new(format!("Add {}", channel_label(&g))).truncate()).clicked() {
                                    change = Some((edit.draft.gauges.len(), Drag::Channel(g)));
                                }
                            });
                        }
                    });
                }
                ui.separator();
                let count = edit.draft.gauges.len();
                let mut remove = None;
                for (i, g) in edit.draft.gauges.iter_mut().enumerate() {
                    let (_, dropped) = ui.dnd_drop_zone::<Drag, _>(Frame::new().fill(theme::SIDE).inner_margin(6.), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            drag_handle(ui, Drag::Tile(i));
                            if ui.add_enabled(i > 0, egui::Button::new("Up")).clicked() { change = Some((i - 1, Drag::Tile(i))); }
                            if ui.add_enabled(i + 1 < count, egui::Button::new("Down")).clicked() { change = Some((i + 1, Drag::Tile(i))); }
                            if ui.small_button("Remove").clicked() { remove = Some(i); }
                            ui.strong(channel_label(g));
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.add(egui::DragValue::new(&mut g.min).prefix("Scale min ").speed(0.1));
                            ui.add(egui::DragValue::new(&mut g.max).prefix("Scale max ").speed(0.1));
                        });
                        ui.horizontal_wrapped(|ui| {
                            threshold(ui, "Low critical", &mut g.low_critical, g.min);
                            threshold(ui, "Low warning", &mut g.low_warning, g.min);
                        });
                        ui.horizontal_wrapped(|ui| {
                            threshold(ui, "High warning", &mut g.high_warning, g.max);
                            threshold(ui, "High critical", &mut g.high_critical, g.max);
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut g.audible, "Audible critical");
                            ui.add(egui::DragValue::new(&mut g.hysteresis).prefix("Hysteresis ").speed(0.1).range(0.0..=f64::MAX));
                            ui.add(egui::DragValue::new(&mut g.debounce_ms).prefix("Debounce ").suffix(" ms").range(0..=60_000));
                        });
                    });
                    if let Some(drag) = dropped { change = Some((i, (*drag).clone())); }
                }
                let (_, dropped) = ui.dnd_drop_zone::<Drag, _>(Frame::new().inner_margin(8.), |ui| {
                    ui.label("Drop a channel or tile here");
                    ui.set_min_width(ui.available_width());
                });
                if let Some(drag) = dropped { change = Some((count, (*drag).clone())); }
                if let Some(i) = remove { edit.draft.gauges.remove(i); }
                else if let Some((target, drag)) = change { apply_drop(&mut edit.draft.gauges, target, &drag); }
            });
        if open && !done {
            self.edit = Some(edit);
        }
    }
}

fn tiles(ui: &mut Ui, view: &GaugeDashboardView, source: impl Fn(&str) -> Option<Source>) {
    let width = (ui.available_width() - 12.).clamp(1., 200.);
    ui.horizontal_wrapped(|ui| {
        for (g, reading) in view.config.gauges.iter().zip(&view.readings) {
            Frame::new()
                .fill(theme::SIDE)
                .corner_radius(6.)
                .inner_margin(6.)
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        tile(ui, g, reading, width);
                        if let Some(source) = source(&g.channel) {
                            let text = RichText::new(source.label()).size(12.);
                            ui.label(text.color(source.color()));
                        }
                    });
                });
        }
    });
}

fn new_gauge(channel: String, unit: String) -> Gauge {
    let (min, max) = match unit.to_ascii_lowercase().as_str() {
        "rpm" => (0., 8000.),
        "psi" => (-15., 30.),
        "afr" => (8., 22.),
        "°c" => (-20., 120.),
        "°f" => (0., 260.),
        _ => (0., 100.),
    };
    Gauge {
        channel,
        unit,
        min,
        max,
        ..Gauge::default()
    }
}

fn channel_label(g: &Gauge) -> String {
    if g.unit.is_empty() {
        g.channel.clone()
    } else {
        format!("{} ({})", g.channel, g.unit)
    }
}

fn drag_handle(ui: &mut Ui, payload: Drag) {
    let response = ui
        .add(egui::Label::new("Drag").sense(Sense::drag()))
        .on_hover_cursor(egui::CursorIcon::Grab);
    response.dnd_set_drag_payload(payload);
}

fn threshold(ui: &mut Ui, label: &str, bound: &mut Option<f64>, default: f64) {
    let mut enabled = bound.is_some();
    if ui.checkbox(&mut enabled, label).changed() {
        *bound = enabled.then_some(default);
    }
    if let Some(value) = bound {
        ui.add(egui::DragValue::new(value).speed(0.1));
    }
}

fn color(zone: Zone) -> Color32 {
    match zone {
        Zone::Normal => theme::GOOD,
        Zone::Warning => theme::WARN,
        Zone::Critical => theme::BAD,
    }
}

fn tile(ui: &mut Ui, g: &Gauge, r: &Reading, width: f32) {
    ui.add_sized(
        [width, 18.],
        egui::Label::new(RichText::new(&g.channel).strong()).truncate(),
    )
    .on_hover_text(&g.channel);
    let ink = r.zone.map_or(theme::MUTED, color);
    let number = r.value.map_or_else(|| "—".into(), |v| format!("{v:.2}"));
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(number).monospace().size(24.).color(ink));
        if !g.unit.is_empty() {
            ui.label(&g.unit);
        }
    });
    let (bar, _) = ui.allocate_exact_size(vec2(width, 10.), Sense::hover());
    if let Some(v) = r.value {
        let mut ticks = [g.min, g.min, g.min, g.min, g.min, g.max];
        for (to, from) in ticks[1..5].iter_mut().zip([
            g.low_critical,
            g.low_warning,
            g.high_warning,
            g.high_critical,
        ]) {
            *to = from.unwrap_or(g.min).clamp(g.min, g.max);
        }
        ticks.sort_by(f64::total_cmp);
        let x = |v: f64| {
            bar.left() + ((v.clamp(g.min, g.max) - g.min) / (g.max - g.min)) as f32 * bar.width()
        };
        let p = ui.painter();
        for pair in ticks.windows(2).filter(|p| p[0] < p[1]) {
            let rect =
                Rect::from_min_max(pos2(x(pair[0]), bar.top()), pos2(x(pair[1]), bar.bottom()));
            p.rect_filled(
                rect,
                0.,
                color(g.zone(pair[0].midpoint(pair[1]))).gamma_multiply(0.75),
            );
        }
        let needle = x(v).clamp(bar.left(), bar.right());
        p.line_segment(
            [
                pos2(needle, bar.top() - 2.),
                pos2(needle, bar.bottom() + 2.),
            ],
            Stroke::new(3., Color32::WHITE),
        );
    } else {
        ui.painter().rect_filled(bar, 2., theme::TABS);
    }
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            ink,
            match (r.logging, r.zone) {
                (false, _) => "Channel not logged",
                (_, None) => "No fresh sample",
                (_, Some(Zone::Normal)) => "Normal",
                (_, Some(Zone::Warning)) => "Warning",
                (_, Some(Zone::Critical)) => "Critical",
            },
        );
        if r.alarm_active && g.audible {
            ui.colored_label(theme::BAD, "Alarm active");
        }
    });
}

/// The Windows system warning sound is asynchronous; no app-owned audio queue or sleeping thread.
pub(crate) fn poll_sound(session: &Session) {
    if session.take_gauge_alert() {
        #[cfg(windows)]
        if !cfg!(test) {
            #[link(name = "user32")]
            unsafe extern "system" {
                fn MessageBeep(kind: u32) -> i32;
            }
            // MB_ICONWARNING: no buffer, callback or borrowed pointer is passed to the OS.
            unsafe {
                MessageBeep(0x30);
            }
        }
    }
}
