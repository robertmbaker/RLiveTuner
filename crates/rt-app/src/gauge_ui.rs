//! Logger gauges: one tile for each selected channel, with optional warning
//! limits. Limits and alarms come from the shared session.
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, DragValue, Label, Layout, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
    UiBuilder, pos2, vec2,
};
use rt_agent::hub::Session;
use rt_core::gauges::{Gauge, GaugeConfig, Reading, Zone};

use crate::app::fmt;
use crate::dynamic_push_v2_ui::Source;
use crate::theme;

const MIN_W: f32 = 170.0;
const TILE_H: f32 = 86.0;
const GAP: f32 = 8.0;
/// A value older than this is no longer shown.
const STALE: Duration = Duration::from_secs(2);

/// One selected channel.
pub(crate) struct Tile<'a> {
    pub column: usize,
    pub name: &'a str,
    pub unit: &'a str,
    pub source: Source,
}

#[derive(Default)]
pub(crate) struct GaugeUi {
    edit: Option<Gauge>,
    error: String,
    /// Time of the newest sample, and when it arrived here.
    newest: Option<(i64, Instant)>,
}

impl GaugeUi {
    pub fn show(&mut self, ui: &mut Ui, session: &Session, tiles: &[Tile]) {
        if tiles.is_empty() {
            ui.weak("Nothing selected. Choose channels in the list, or pick a profile.");
            return;
        }
        let (config, readings) = match session.gauge_dashboard() {
            Ok(view) => (view.config, view.readings),
            Err(error) => {
                ui.colored_label(theme::BAD, error);
                Default::default()
            }
        };
        if config.gauges.iter().any(|g| g.audible) {
            let mut muted = config.muted;
            if ui.checkbox(&mut muted, "Mute alerts").changed() {
                let next = GaugeConfig {
                    muted,
                    ..config.clone()
                };
                self.error = save(session, &next, &config).err().unwrap_or_default();
            }
        }
        if self.edit.is_none() && !self.error.is_empty() {
            ui.colored_label(theme::BAD, &self.error);
        }
        let values = self.values(session, tiles);
        let limits = |tile: &Tile| {
            let at = config
                .gauges
                .iter()
                .position(|g| g.channel == tile.name && g.unit == tile.unit)?;
            Some((&config.gauges[at], readings.get(at)?)).filter(|(g, _)| g.has_limits())
        };
        egui::ScrollArea::vertical()
            .id_salt("gauge-tiles")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(GAP, GAP);
                let room = ui.available_width() + GAP;
                let per_row = (room / (MIN_W + GAP)).floor().max(1.0);
                let size = vec2((room / per_row - GAP).floor(), TILE_H);
                let cells: Vec<_> = tiles.iter().zip(values).collect();
                for row in cells.chunks(per_row as usize) {
                    ui.horizontal(|ui| {
                        for (tile, value) in row {
                            let limits = limits(tile);
                            if draw(ui, size, tile, *value, limits) {
                                self.error.clear();
                                self.edit = Some(limits.map_or_else(
                                    || new_gauge(tile.name, tile.unit),
                                    |(g, _)| g.clone(),
                                ));
                            }
                        }
                    });
                }
            });
        self.editor(ui.ctx(), session);
    }

    /// The latest value of each tile. Nothing once logging stops or stalls.
    fn values(&mut self, session: &Session, tiles: &[Tile]) -> Vec<Option<f64>> {
        let status = session.worker.status.load();
        let history = session.history.lock().unwrap();
        let newest = history.span().map(|(_, last)| last);
        if self.newest.map(|(t, _)| t) != newest {
            self.newest = newest.map(|t| (t, Instant::now()));
        }
        let live = status.running && status.connected;
        let now = self
            .newest
            .filter(|(_, at)| live && at.elapsed() < STALE)
            .map(|(t, _)| t);
        tiles
            .iter()
            .map(|tile| {
                let now = now?;
                let (t, value) = history.column(tile.column)?.at(now)?;
                (now - t < STALE.as_micros() as i64).then_some(value)
            })
            .collect()
    }

    fn editor(&mut self, ctx: &egui::Context, session: &Session) {
        let Some(mut gauge) = self.edit.take() else {
            return;
        };
        let (mut open, mut done) = (true, false);
        egui::Window::new("Warning limits")
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.strong(&gauge.channel);
                if !gauge.unit.is_empty() {
                    ui.weak(format!("Values are in {}", gauge.unit));
                }
                ui.add_space(6.0);
                let (min, max) = (gauge.min, gauge.max);
                egui::Grid::new("gauge-limits")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        for (label, bound, start) in [
                            ("Critical above", &mut gauge.high_critical, max),
                            ("Warning above", &mut gauge.high_warning, max),
                            ("Warning below", &mut gauge.low_warning, min),
                            ("Critical below", &mut gauge.low_critical, min),
                        ] {
                            let mut on = bound.is_some();
                            if ui.checkbox(&mut on, label).changed() {
                                *bound = on.then_some(start);
                            }
                            match bound {
                                Some(value) => ui.add(DragValue::new(value).speed(0.1)),
                                None => ui.weak("Off"),
                            };
                            ui.end_row();
                        }
                        ui.label("Bar range");
                        ui.horizontal(|ui| {
                            ui.add(DragValue::new(&mut gauge.min).speed(0.1));
                            ui.label("to");
                            ui.add(DragValue::new(&mut gauge.max).speed(0.1));
                        });
                        ui.end_row();
                    });
                ui.add_space(6.0);
                let critical = gauge.low_critical.is_some() || gauge.high_critical.is_some();
                gauge.audible &= critical;
                ui.add_enabled(
                    critical,
                    egui::Checkbox::new(&mut gauge.audible, "Play a sound when critical"),
                );
                if gauge.audible {
                    ui.horizontal(|ui| {
                        ui.label("after");
                        ui.add(
                            DragValue::new(&mut gauge.debounce_ms)
                                .suffix(" ms")
                                .range(0..=60_000),
                        );
                        ui.label("and again once it has moved back by");
                        ui.add(
                            DragValue::new(&mut gauge.hysteresis)
                                .speed(0.1)
                                .range(0.0..=f64::MAX),
                        );
                    });
                }
                if !self.error.is_empty() {
                    ui.colored_label(theme::BAD, &self.error);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("Save limits")).clicked() {
                        match save_limits(session, &gauge) {
                            Ok(()) => done = true,
                            Err(e) => self.error = e,
                        }
                    }
                    done |= ui.button("Cancel").clicked();
                });
            });
        if open && !done {
            self.edit = Some(gauge);
        } else {
            self.error.clear();
        }
    }
}

fn save(session: &Session, config: &GaugeConfig, base: &GaugeConfig) -> Result<(), String> {
    session.set_gauge_dashboard(config.clone(), Some(base))?;
    let args = serde_json::json!(config);
    session.audit("ui", "set_gauge_dashboard", &args, "ok");
    Ok(())
}

/// Replace one channel's limits. A channel without limits needs no entry.
fn save_limits(session: &Session, gauge: &Gauge) -> Result<(), String> {
    let base = session.gauge_dashboard()?.config;
    let mut config = base.clone();
    let at = config
        .gauges
        .iter()
        .position(|g| g.channel == gauge.channel && g.unit == gauge.unit);
    match (at, gauge.has_limits()) {
        (Some(i), true) => config.gauges[i] = gauge.clone(),
        (Some(i), false) => {
            config.gauges.remove(i);
        }
        (None, true) => config.gauges.push(gauge.clone()),
        (None, false) => return Ok(()),
    }
    save(session, &config, &base)
}

fn new_gauge(channel: &str, unit: &str) -> Gauge {
    let (min, max) = match unit.to_ascii_lowercase().as_str() {
        "rpm" => (0., 8000.),
        "psi" => (-15., 30.),
        "afr" => (8., 22.),
        "c" | "°c" => (-20., 120.),
        "f" | "°f" => (0., 260.),
        _ => (0., 100.),
    };
    Gauge {
        channel: channel.to_owned(),
        unit: unit.to_owned(),
        min,
        max,
        ..Gauge::default()
    }
}

fn color(zone: Zone) -> Color32 {
    match zone {
        Zone::Normal => theme::GOOD,
        Zone::Warning => theme::WARN,
        Zone::Critical => theme::BAD,
    }
}

/// Every tile has the same size, with or without limits. True when clicked.
fn draw(
    ui: &mut Ui,
    size: egui::Vec2,
    tile: &Tile,
    value: Option<f64>,
    limits: Option<(&Gauge, &Reading)>,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{}\nClick to set warning limits", tile.name));
    if !ui.is_rect_visible(rect) {
        return response.clicked();
    }
    let zone = limits.and_then(|(_, r)| r.zone).filter(|_| value.is_some());
    ui.painter().rect_filled(rect, 4.0, theme::SIDE);
    let line = if limits.is_some_and(|(_, r)| r.alarm_active) {
        Some(theme::BAD)
    } else {
        response.hovered().then_some(theme::MUTED)
    };
    if let Some(line) = line {
        let stroke = Stroke::new(1.0, line);
        ui.painter()
            .rect_stroke(rect, 4.0, stroke, StrokeKind::Inside);
    }
    let inner = rect.shrink2(vec2(10.0, 7.0));
    let stacked = Layout::top_down(Align::Min);
    let ui = &mut ui.new_child(UiBuilder::new().max_rect(inner).layout(stacked));
    ui.spacing_mut().item_spacing = vec2(6.0, 1.0);
    let text = |text: RichText| Label::new(text).selectable(false).truncate();
    ui.add(text(
        RichText::new(tile.name).color(Color32::from_gray(0xA6)),
    ));
    ui.horizontal(|ui| {
        let ink = match (value, zone) {
            (None, _) => theme::MUTED,
            (_, Some(zone @ (Zone::Warning | Zone::Critical))) => color(zone),
            _ => Color32::from_gray(0xE2),
        };
        let number = value.map_or_else(|| "—".to_owned(), fmt);
        ui.add(text(RichText::new(number).size(22.0).color(ink)));
        ui.add(text(RichText::new(tile.unit).small().color(theme::MUTED)));
    });
    ui.horizontal(|ui| {
        let source = RichText::new(tile.source.label()).size(12.0);
        ui.add(text(source.color(tile.source.color())));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let note = match zone {
                Some(Zone::Critical) => "Critical",
                Some(Zone::Warning) => "Warning",
                _ => return,
            };
            let ink = zone.map_or(theme::MUTED, color);
            ui.add(text(RichText::new(note).size(12.0).strong().color(ink)));
        });
    });
    if let Some((gauge, _)) = limits {
        let bar = Rect::from_min_max(
            pos2(inner.left(), rect.bottom() - 9.0),
            pos2(inner.right(), rect.bottom() - 5.0),
        );
        zone_bar(ui, bar, gauge, value);
    }
    response.clicked()
}

fn zone_bar(ui: &Ui, bar: Rect, g: &Gauge, value: Option<f64>) {
    let x = |v: f64| {
        let part = (v.clamp(g.min, g.max) - g.min) / (g.max - g.min);
        bar.left() + part as f32 * bar.width()
    };
    let bounds = [
        g.low_critical,
        g.low_warning,
        g.high_warning,
        g.high_critical,
    ];
    let mut ticks = vec![g.min, g.max];
    ticks.extend(bounds.iter().flatten().map(|b| b.clamp(g.min, g.max)));
    ticks.sort_by(f64::total_cmp);
    for pair in ticks.windows(2).filter(|p| p[0] < p[1]) {
        let part = Rect::from_x_y_ranges(x(pair[0])..=x(pair[1]), bar.y_range());
        let ink = color(g.zone(pair[0].midpoint(pair[1]))).gamma_multiply(0.6);
        ui.painter().rect_filled(part, 0.0, ink);
    }
    if let Some(value) = value {
        let line = bar.y_range().expand(2.0);
        let stroke = Stroke::new(3.0, Color32::WHITE);
        ui.painter().vline(x(value), line, stroke);
    }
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
