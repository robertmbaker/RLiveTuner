//! The parts Live, Log file and Compare share on the Telemetry tab: which
//! channels are graphed together, the channel list, the timeline and the graphs.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{Align, Align2, Color32, FontId, Galley, Layout, Rect, RichText, Sense, Shape, Stroke};
use egui::{Ui, UiBuilder, pos2, vec2};
use rt_comms::log_compare::Lane;

use crate::app::ActivityBucket;
use crate::theme;

/// Line colors, in an order where neighbors are easy to tell apart, also with
/// color-blind vision. Red is left out because it means knock.
const COLORS: [Color32; 7] = [
    Color32::from_rgb(0x33, 0x8C, 0xED),
    Color32::from_rgb(0xE7, 0x66, 0x24),
    Color32::from_rgb(0x00, 0xA8, 0x88),
    Color32::from_rgb(0x98, 0x87, 0xEF),
    Color32::from_rgb(0xD2, 0x8E, 0x05),
    Color32::from_rgb(0xE2, 0x4D, 0x8B),
    Color32::from_rgb(0x0A, 0xAC, 0x23),
];
/// Pairs in `COLORS` that look alike, for some only with color-blind vision.
const ALIKE: [(usize, usize); 7] = [(0, 3), (1, 4), (1, 5), (1, 6), (2, 5), (2, 6), (4, 6)];
/// Colors that never resemble those Compare gives to a third recording and on.
pub(crate) const FEW_COLORS: usize = 3;
pub(crate) const ALL_COLORS: usize = COLORS.len();
const MAX_PER_GRAPH: usize = 3;
/// A line is broken where samples are further apart than this, in seconds.
pub(crate) const GAP_S: f64 = 1.0;
const SURFACE: Color32 = Color32::from_gray(0x1A);
const LINE: Color32 = Color32::from_gray(0x33);
const DIM: Color32 = Color32::from_gray(0xA6);
const ROW_H: f32 = 40.0;
const HEADER_H: f32 = 24.0;
const CAPTION_H: f32 = 16.0;
const GUTTER: f32 = 52.0;
const AXIS_H: f32 = 16.0;

pub(crate) type Runs = Vec<Vec<(f64, f64)>>;

/// Graphs from top to bottom. Each holds up to three channels of one unit.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Graphs(pub Vec<Vec<Lane>>);

impl Graphs {
    pub fn contains(&self, lane: &Lane) -> bool {
        self.0.iter().flatten().any(|l| l == lane)
    }

    pub fn add(&mut self, lane: &Lane) {
        if !self.contains(lane) {
            self.0.push(vec![lane.clone()]);
        }
    }

    fn remove(&mut self, lane: &Lane) {
        for graph in &mut self.0 {
            graph.retain(|l| l != lane);
        }
        self.0.retain(|g| !g.is_empty());
    }

    fn toggle(&mut self, lane: &Lane) {
        if self.contains(lane) {
            self.remove(lane);
        } else {
            self.add(lane);
        }
    }

    /// Move `lane` into the graph that shows `with`.
    fn join(&mut self, with: &Lane, lane: &Lane) {
        self.remove(lane);
        if let Some(graph) = self.0.iter_mut().find(|g| g.contains(with)) {
            graph.push(lane.clone());
        }
    }

    /// Give every channel of this graph a graph of its own.
    fn split(&mut self, with: &Lane) {
        if let Some(i) = self.0.iter().position(|g| g.contains(with)) {
            let lanes = self.0.remove(i);
            self.0.splice(i..i, lanes.into_iter().map(|l| vec![l]));
        }
    }
}

/// The color of each graphed channel. It stays the same while graphs come and
/// go, unless the channel would look like the line before it or match the one before
/// that.
pub(crate) struct LineColors {
    slots: HashMap<Lane, usize>,
    /// How many of `COLORS` to use.
    pub count: usize,
}

impl Default for LineColors {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            count: ALL_COLORS,
        }
    }
}

impl LineColors {
    /// Color the lines, given from top to bottom.
    fn assign<'a>(&mut self, lines: impl Iterator<Item = (&'a Lane, &'a mut Color32)>) {
        let mut before = [usize::MAX; 2];
        let mut next = 0;
        for (lane, color) in lines {
            let alike = |slot: usize| {
                ALIKE.contains(&(slot, before[1])) || ALIKE.contains(&(before[1], slot))
            };
            let free = |slot: &usize| *slot < self.count && !before.contains(slot) && !alike(*slot);
            let slot = self
                .slots
                .get(lane)
                .copied()
                .filter(free)
                .unwrap_or_else(|| {
                    let mut cycle = (next..next + self.count).map(|s| s % self.count);
                    cycle.find(free).unwrap_or(0)
                });
            self.slots.insert(lane.clone(), slot);
            *color = COLORS[slot];
            before = [before[1], slot];
            next = slot + 1;
        }
    }
}

/// A channel that can be graphed in the current view.
pub(crate) struct Channel {
    pub lane: Lane,
    pub name: String,
    pub unit: String,
    /// Second line in the list: how it arrives, or its unit.
    pub detail: (String, Color32),
    /// Value in the list, and the text beside the name on its graph.
    pub value: String,
    pub graph_value: String,
    /// Never changes, so it needs no graph.
    pub flat: bool,
    /// Its traces may not share an axis: their units are not known to match.
    pub apart: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Style {
    Solid,
    Dashed,
    Thin(Color32),
}

pub(crate) struct Trace {
    pub style: Style,
    /// Shown above the plot when traces are drawn apart.
    pub caption: String,
    pub runs: Runs,
    /// Value under the pointer, marked with a dot.
    pub at_cursor: Option<f64>,
}

/// What every graph shows: the time range, markers, and the pointer's time.
pub(crate) struct View<'a> {
    pub from: f64,
    pub to: f64,
    pub markers: &'a [(f64, &'a str, Color32)],
    pub cursor: Option<f64>,
}

pub(crate) fn number(v: f64) -> String {
    if !v.is_finite() {
        "—".into()
    } else if v.abs() >= 1000.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

pub(crate) fn with_unit(v: f64, unit: &str) -> String {
    format!("{} {unit}", number(v)).trim_end().to_owned()
}

/// Reduce samples to what the screen can show. Each step keeps its first,
/// lowest, highest and last sample, so a short spike is never dropped.
pub(crate) fn decimate(
    points: impl Iterator<Item = (f64, f64)>,
    (from, to): (f64, f64),
    steps: usize,
    gap: f64,
) -> Runs {
    struct Cell {
        step: i64,
        first: (f64, f64),
        low: (f64, f64),
        high: (f64, f64),
        last: (f64, f64),
    }
    fn flush(run: &mut Vec<(f64, f64)>, cell: Option<Cell>) {
        let Some(c) = cell else { return };
        let (a, b) = if c.low.0 <= c.high.0 {
            (c.low, c.high)
        } else {
            (c.high, c.low)
        };
        for p in [c.first, a, b, c.last] {
            if run.last() != Some(&p) {
                run.push(p);
            }
        }
    }
    let width = ((to - from) / steps.max(1) as f64).max(1e-9);
    let (mut runs, mut run) = (Runs::new(), Vec::new());
    let mut cell: Option<Cell> = None;
    for p in points.filter(|p| p.1.is_finite()) {
        let step = ((p.0 - from) / width).floor() as i64;
        let gone = cell.as_ref().is_some_and(|c| p.0 - c.last.0 > gap);
        match &mut cell {
            Some(c) if c.step == step && !gone => {
                if p.1 < c.low.1 {
                    c.low = p;
                }
                if p.1 > c.high.1 {
                    c.high = p;
                }
                c.last = p;
            }
            _ => {
                flush(&mut run, cell.take());
                if gone {
                    runs.push(std::mem::take(&mut run));
                }
                cell = Some(Cell {
                    step,
                    first: p,
                    low: p,
                    high: p,
                    last: p,
                });
            }
        }
    }
    flush(&mut run, cell);
    if !run.is_empty() {
        runs.push(run);
    }
    runs
}

/// One line of text, cut with an ellipsis at `width`.
fn line(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

// ---------------- channel list ----------------

pub(crate) fn channel_list(
    ui: &mut Ui,
    filter: &mut String,
    graphs: &mut Graphs,
    channels: &[Channel],
) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let none = ui.button("None").on_hover_text("Remove every graph");
            if none.clicked() {
                *graphs = Graphs::default();
            }
            let all = ui
                .button("All")
                .on_hover_text("Graph every channel in this list");
            let edit = egui::TextEdit::singleline(filter)
                .hint_text("Find a channel")
                .desired_width(f32::INFINITY);
            theme::text_field(ui, edit);
            if all.clicked() {
                for c in matching(channels, filter) {
                    graphs.add(&c.lane);
                }
            }
        });
    });
    ui.add_space(4.0);
    let (on, off): (Vec<_>, Vec<_>) =
        matching(channels, filter).partition(|c| graphs.contains(&c.lane));
    if on.is_empty() && off.is_empty() && !channels.is_empty() {
        ui.colored_label(theme::MUTED, "No channels match.");
    }
    let mut clicked = None;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (title, group) in [("Graphed", on), ("Not graphed", off)] {
                if group.is_empty() {
                    continue;
                }
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_rgb(0x2C, 0x2C, 0x2E));
                ui.painter().text(
                    rect.left_center() + vec2(8.0, 0.0),
                    Align2::LEFT_CENTER,
                    format!("{title} · {}", group.len()),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
                for c in group {
                    if channel_row(ui, c, title == "Graphed") {
                        clicked = Some(&c.lane);
                    }
                }
            }
        });
    if let Some(lane) = clicked {
        graphs.toggle(lane);
    }
}

fn matching<'a>(channels: &'a [Channel], filter: &str) -> impl Iterator<Item = &'a Channel> {
    let terms: Vec<String> = filter.split_whitespace().map(str::to_lowercase).collect();
    channels.iter().filter(move |c| {
        let text = format!("{} {}", c.name, c.unit).to_lowercase();
        terms.iter().all(|t| text.contains(t))
    })
}

/// The whole row is the checkbox. True when clicked.
fn channel_row(ui: &mut Ui, c: &Channel, on: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, &c.name));
    if !ui.is_rect_visible(rect) {
        return response.clicked();
    }
    let painter = ui.painter();
    if response.hovered() || response.has_focus() {
        painter.rect_filled(rect, 2.0, Color32::from_gray(0x33));
    }
    painter.hline(
        rect.x_range(),
        rect.bottom(),
        Stroke::new(1.0, Color32::from_gray(0x30)),
    );
    let tick = Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), vec2(14.0, 14.0));
    if on {
        painter.rect_filled(tick, 3.0, Color32::from_rgb(0x0B, 0x5C, 0x95));
        let points =
            [(0.22, 0.52), (0.42, 0.72), (0.78, 0.3)].map(|(x, y)| tick.lerp_inside(vec2(x, y)));
        painter.add(Shape::line(
            points.to_vec(),
            Stroke::new(1.8, Color32::WHITE),
        ));
    } else {
        let edge = Stroke::new(1.0, Color32::from_gray(0x77));
        painter.rect_stroke(tick, 3.0, edge, egui::StrokeKind::Inside);
    }
    let value = line(
        ui,
        &c.value,
        FontId::monospace(13.0),
        Color32::WHITE,
        rect.width() * 0.5,
    );
    let left = rect.left() + 30.0;
    let right = rect.right() - 8.0 - value.size().x;
    let room = right - 8.0 - left;
    let name = line(
        ui,
        &c.name,
        FontId::proportional(13.0),
        Color32::from_gray(0xE2),
        room,
    );
    let detail = line(
        ui,
        &c.detail.0,
        FontId::proportional(11.5),
        c.detail.1,
        room,
    );
    let middle = rect.center().y;
    let cut = name.elided;
    painter.galley(pos2(left, middle - name.size().y + 1.0), name, theme::FG);
    painter.galley(pos2(left, middle + 2.0), detail, theme::FG);
    painter.galley(pos2(right, middle - value.size().y / 2.0), value, theme::FG);
    let response = if cut {
        response.on_hover_text(&c.name)
    } else {
        response
    };
    response.clicked()
}

// ---------------- timeline ----------------

/// Activity color, from quiet to busy. Red is kept for knock.
fn activity_tint(s: f32) -> Color32 {
    let (a, b, f) = if s < 0.5 {
        ([0x2cu8, 0x6b, 0xb0], [0x3c, 0xb4, 0xa0], s * 2.0)
    } else {
        ([0x3cu8, 0xb4, 0xa0], [0xdb, 0xb5, 0x3a], (s - 0.5) * 2.0)
    };
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f) as u8;
    Color32::from_rgb(m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]))
}

/// The whole recording or the last two minutes, with the visible range
/// outlined. Returns the time under the pointer while it is pressed.
pub(crate) fn timeline(
    ui: &mut Ui,
    (lo, hi): (f64, f64),
    activity: &[ActivityBucket],
    activity_span: (f64, f64),
    view: &View,
) -> Option<f64> {
    let size = vec2(ui.available_width(), 34.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 2.0, Color32::from_gray(0x14));
    let span = (hi - lo).max(1e-9);
    let x = |t: f64| rect.left() + ((t - lo) / span) as f32 * rect.width();
    let (left, right) = (x(activity_span.0), x(activity_span.1));
    let step = (right - left) / activity.len().max(1) as f32;
    for (i, cell) in activity.iter().enumerate() {
        let s = cell.score.clamp(0.0, 1.0);
        let at = left + i as f32 * step;
        let bar = Rect::from_min_max(
            pos2(at, rect.bottom() - 2.0 - s * (rect.height() - 16.0)),
            pos2(at + step + 0.5, rect.bottom()),
        );
        let color = if cell.knock {
            theme::BAD
        } else {
            activity_tint(s)
        };
        painter.rect_filled(bar, 0.0, color);
    }
    let window = Rect::from_x_y_ranges(x(view.from)..=x(view.to), rect.y_range());
    let dim = Color32::from_rgba_unmultiplied(20, 20, 20, 140);
    for outside in [
        Rect::from_min_max(rect.left_top(), window.left_bottom()),
        Rect::from_min_max(window.right_top(), rect.right_bottom()),
    ] {
        painter.rect_filled(outside, 0.0, dim);
    }
    let edge = Stroke::new(2.0, Color32::from_rgb(0x37, 0x94, 0xDD));
    painter.rect_stroke(window.intersect(rect), 1.0, edge, egui::StrokeKind::Inside);
    let mut free = rect.left();
    for &(t, text, _) in view.markers {
        let at = x(t) + 5.0;
        if at < free || t < lo || t > hi {
            continue;
        }
        let galley = line(
            ui,
            text,
            FontId::proportional(11.0),
            Color32::from_gray(0xD0),
            90.0,
        );
        free = at + galley.size().x + 8.0;
        painter.galley(pos2(at, rect.top() + 1.0), galley, theme::FG);
    }
    crate::marker_timeline::paint_ticks(ui, &response, rect, view.markers, lo, hi);
    if response.hovered() {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
    }
    let pressed = response.is_pointer_button_down_on() || response.clicked();
    let pointer = response.interact_pointer_pos().filter(|_| pressed)?;
    let f = ((pointer.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
    Some(lo + f64::from(f) * span)
}

// ---------------- graphs ----------------

enum Change {
    Join(Lane, Lane),
    Split(Lane),
    Remove(Vec<Lane>),
}

/// Draw every graph. Returns the time under the pointer.
pub(crate) fn graph_list(
    ui: &mut Ui,
    graphs: &mut Graphs,
    colors: &mut LineColors,
    channels: &[Channel],
    view: &View,
    traces: impl Fn(usize) -> Vec<Trace>,
) -> Option<f64> {
    let find = |lane: &Lane| channels.iter().position(|c| c.lane == *lane);
    let shown: Vec<Vec<usize>> = graphs
        .0
        .iter()
        .map(|g| g.iter().filter_map(find).collect())
        .collect();
    let flat: Vec<&Channel> = shown
        .iter()
        .flatten()
        .map(|&i| &channels[i])
        .filter(|c| c.flat)
        .collect();
    let mut moving: Vec<Vec<(usize, Color32)>> = shown
        .iter()
        .map(|g| {
            g.iter()
                .filter(|&&i| !channels[i].flat)
                .map(|&i| (i, COLORS[0]))
                .collect()
        })
        .filter(|g: &Vec<_>| !g.is_empty())
        .collect();
    colors.assign(
        moving
            .iter_mut()
            .flatten()
            .map(|(i, c)| (&channels[*i].lane, c)),
    );

    let (mut cursor, mut change) = (None, None);
    let spare = ui.available_height() - if flat.is_empty() { 0.0 } else { 70.0 };
    let height = (spare / moving.len().max(1) as f32 - 8.0).clamp(130.0, 320.0);
    for members in &moving {
        let apart = members.iter().any(|&(i, _)| channels[i].apart);
        let drawn =
            |ui: &Ui| ui.is_rect_visible(Rect::from_min_size(ui.cursor().min, vec2(1.0, height)));
        if !apart && !drawn(ui) {
            ui.allocate_space(vec2(ui.available_width(), height));
            continue;
        }
        let mut plots: Vec<Vec<(Color32, Trace)>> = Vec::new();
        let all = members
            .iter()
            .flat_map(|&(i, color)| traces(i).into_iter().map(move |t| (color, t)));
        if apart {
            plots.extend(all.map(|t| vec![t]));
        } else {
            plots.push(all.collect());
        }
        let plot_h = height - HEADER_H - 8.0;
        let caption = if apart { CAPTION_H } else { 0.0 };
        let total = HEADER_H + 8.0 + plots.len().max(1) as f32 * (plot_h + caption);
        let (card, _) = ui.allocate_exact_size(vec2(ui.available_width(), total), Sense::hover());
        ui.painter().rect_filled(card, 4.0, SURFACE);
        ui.painter()
            .rect_stroke(card, 4.0, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
        let mut inner = ui.new_child(
            UiBuilder::new()
                .id_salt((
                    "graph",
                    &channels[members[0].0].lane.name,
                    &channels[members[0].0].unit,
                ))
                .max_rect(card.shrink2(vec2(6.0, 4.0)))
                .layout(Layout::top_down(Align::Min)),
        );
        inner.spacing_mut().item_spacing.y = 0.0;
        if let Some(c) = header(&mut inner, members, channels, graphs) {
            change = Some(c);
        }
        for plot in &plots {
            if apart {
                let text = plot.first().map_or("", |t| t.1.caption.as_str());
                inner.add_sized(
                    [inner.available_width(), CAPTION_H],
                    egui::Label::new(RichText::new(text).size(11.5).color(DIM)).truncate(),
                );
            }
            cursor = paint(&mut inner, plot_h, plot, view).or(cursor);
        }
        ui.add_space(4.0);
    }
    if !flat.is_empty() {
        let title = format!("Not changing · {}", flat.len());
        egui::CollapsingHeader::new(title)
            .id_salt("flat_channels")
            .default_open(true)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for c in &flat {
                        ui.label(RichText::new(&c.name).color(DIM));
                        ui.label(
                            RichText::new(&c.graph_value)
                                .monospace()
                                .color(Color32::WHITE),
                        );
                        ui.add_space(14.0);
                    }
                });
            });
    }
    match change {
        Some(Change::Join(with, lane)) => graphs.join(&with, &lane),
        Some(Change::Split(lane)) => graphs.split(&lane),
        Some(Change::Remove(lanes)) => lanes.iter().for_each(|l| graphs.remove(l)),
        None => {}
    }
    cursor
}

/// Channel names and values, and the buttons that change the graph.
fn header(
    ui: &mut Ui,
    members: &[(usize, Color32)],
    channels: &[Channel],
    graphs: &Graphs,
) -> Option<Change> {
    let mut change = None;
    let first = &channels[members[0].0];
    let row = Layout::right_to_left(Align::Center);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), HEADER_H), row, |ui| {
        let quiet = |text: RichText| egui::Button::new(text.color(DIM)).frame(false);
        if ui
            .add(quiet(RichText::new("×").size(18.0)))
            .on_hover_text("Remove this graph")
            .clicked()
        {
            let lanes = members.iter().map(|&(i, _)| channels[i].lane.clone());
            change = Some(Change::Remove(lanes.collect()));
        }
        let group = graphs.0.iter().find(|g| g.contains(&first.lane));
        let size = group.map_or(0, Vec::len);
        if size > 1 && ui.add(quiet(RichText::new("Split").small())).clicked() {
            change = Some(Change::Split(first.lane.clone()));
        }
        // One graph has one axis, so only channels of the same unit may join.
        let fits = |c: &&Channel| {
            c.lane.unit.is_some()
                && c.lane.unit == first.lane.unit
                && !c.flat
                && group.is_some_and(|g| !g.contains(&c.lane))
        };
        if size < MAX_PER_GRAPH && channels.iter().any(|c| fits(&c)) {
            ui.menu_button(RichText::new("+ Add").small(), |ui| {
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        for c in channels.iter().filter(fits) {
                            if ui.button(&c.name).clicked() {
                                change = Some(Change::Join(first.lane.clone(), c.lane.clone()));
                                ui.close();
                            }
                        }
                    });
            })
            .response
            .on_hover_text("Add another channel with the same unit to this graph");
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            let each = ui.available_width() / members.len() as f32;
            for &(i, color) in members {
                let c = &channels[i];
                let value = line(
                    ui,
                    &c.graph_value,
                    FontId::monospace(12.0),
                    Color32::WHITE,
                    each * 0.7,
                );
                let room = each - value.size().x - 40.0;
                let name = line(ui, &c.name, FontId::proportional(12.5), theme::FG, room);
                let (swatch, _) = ui.allocate_exact_size(vec2(12.0, 3.0), Sense::hover());
                ui.painter().rect_filled(swatch, 1.0, color);
                ui.add(egui::Label::new(name)).on_hover_text(&c.name);
                ui.add(egui::Label::new(value));
                ui.add_space(8.0);
            }
        });
    });
    change
}

/// Gridline spacing that is easy to read: 1, 2, 2.5 or 5 times a power of ten.
fn tick_step(span: f64, lines: f64) -> f64 {
    let raw = span / lines;
    let power = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0]
        .map(|m| m * power)
        .into_iter()
        .find(|s| *s >= raw * 0.999)
        .unwrap_or(10.0 * power)
}

fn tick_text(v: f64, step: f64) -> String {
    let mut places = 0;
    while places < 4
        && (step * 10f64.powi(places) - (step * 10f64.powi(places)).round()).abs() > 1e-6
    {
        places += 1;
    }
    // avoids "-0"
    format!(
        "{:.*}",
        places as usize,
        if v.abs() < step / 1e6 { 0.0 } else { v }
    )
}

/// One plot. Returns the time under the pointer.
fn paint(ui: &mut Ui, height: f32, traces: &[(Color32, Trace)], view: &View) -> Option<f64> {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let plot = Rect::from_min_max(rect.min + vec2(GUTTER, 6.0), rect.max - vec2(4.0, AXIS_H));
    let painter = ui.painter().with_clip_rect(rect);
    let (from, to) = (view.from, view.to);
    let values = traces.iter().flat_map(|t| t.1.runs.iter().flatten());
    let (mut lo, mut hi) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
        (lo.min(p.1), hi.max(p.1))
    });
    let label = |at, align, text: String| {
        painter.text(at, align, text, FontId::monospace(11.0), DIM);
    };
    if lo > hi {
        let text = "No samples in this window";
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::proportional(12.0),
            DIM,
        );
        return None;
    }
    if hi - lo < lo.abs().max(1e-6) * 1e-9 {
        let pad = (lo.abs() * 0.01).max(0.5);
        (lo, hi) = (lo - pad, hi + pad);
    }
    let step = tick_step(hi - lo, f64::from(plot.height() / 26.0).clamp(2.0, 6.0));
    if step.is_finite() && step > 0.0 {
        (lo, hi) = ((lo / step).floor() * step, (hi / step).ceil() * step);
    }
    let x = |t: f64| plot.left() + ((t - from) / (to - from).max(1e-9)) as f32 * plot.width();
    // Halved first so that huge values cannot overflow.
    let y = |v: f64| {
        plot.bottom() - ((v / 2.0 - lo / 2.0) / (hi / 2.0 - lo / 2.0)) as f32 * plot.height()
    };
    for k in 0..=12 {
        let v = lo + f64::from(k) * step;
        if v.is_nan() || v > hi + step * 0.01 {
            break;
        }
        painter.hline(
            plot.x_range(),
            y(v),
            Stroke::new(1.0, Color32::from_gray(0x2E)),
        );
        label(
            pos2(plot.left() - 5.0, y(v)),
            Align2::RIGHT_CENTER,
            tick_text(v, step),
        );
    }
    let step = tick_step(
        (to - from).max(1e-3),
        f64::from(plot.width() / 110.0).clamp(1.0, 10.0),
    );
    let mut t = (from / step).ceil() * step;
    while t <= to {
        if x(t) > plot.left() + 14.0 && x(t) < plot.right() - 18.0 {
            let text = format!("{} s", tick_text(t, step));
            label(pos2(x(t), rect.bottom() - 1.0), Align2::CENTER_BOTTOM, text);
        }
        t += step;
    }

    let painter = ui.painter().with_clip_rect(plot.expand(1.5));
    for &(t, _, color) in view.markers.iter().filter(|m| m.0 >= from && m.0 <= to) {
        let ends = [pos2(x(t), plot.top()), pos2(x(t), plot.bottom())];
        painter.extend(Shape::dashed_line(&ends, Stroke::new(1.0, color), 2.0, 3.0));
    }
    for (color, trace) in traces {
        let (color, width) = match trace.style {
            Style::Thin(own) => (own, 1.0),
            Style::Dashed => (*color, 1.5),
            Style::Solid => (*color, 2.0),
        };
        for run in &trace.runs {
            let points: Vec<_> = run.iter().map(|&(t, v)| pos2(x(t), y(v))).collect();
            if points.len() == 1 {
                painter.circle_filled(points[0], 2.0, color);
            } else if trace.style == Style::Dashed {
                painter.extend(Shape::dashed_line(
                    &points,
                    Stroke::new(width, color),
                    5.0,
                    4.0,
                ));
            } else {
                painter.add(Shape::line(points, Stroke::new(width, color)));
            }
        }
    }
    if let Some(t) = view.cursor.filter(|t| (from..=to).contains(t)) {
        painter.vline(
            x(t),
            plot.y_range(),
            Stroke::new(1.0, Color32::from_gray(0xC8)),
        );
        for (color, trace) in traces {
            if let Some(v) = trace.at_cursor.filter(|v| v.is_finite()) {
                let color = match trace.style {
                    Style::Thin(own) => own,
                    _ => *color,
                };
                painter.circle(pos2(x(t), y(v)), 4.0, color, Stroke::new(2.0, SURFACE));
            }
        }
    }
    let pointer = response.hover_pos()?;
    let f = ((pointer.x - plot.left()) / plot.width().max(1.0)).clamp(0.0, 1.0);
    Some(from + f64::from(f) * (to - from))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(name: &str) -> Lane {
        Lane::from_header(name)
    }

    #[test]
    fn a_short_spike_survives_however_many_samples_are_reduced() {
        let points = (0..10_000).map(|i| (i as f64 / 100.0, if i == 4321 { 9.0 } else { 1.0 }));
        let runs = decimate(points, (0.0, 100.0), 200, GAP_S);
        assert_eq!(runs.len(), 1);
        assert!(runs[0].len() <= 800);
        assert!(runs[0].contains(&(43.21, 9.0)));
        assert!(runs[0].windows(2).all(|w| w[0].0 <= w[1].0));
    }

    #[test]
    fn lines_break_at_long_gaps_and_ignore_missing_values() {
        let points = [(0.0, 1.0), (0.5, f64::NAN), (0.9, 2.0), (3.0, 4.0)];
        let runs = decimate(points.into_iter(), (0.0, 3.0), 100, GAP_S);
        assert_eq!(runs, [vec![(0.0, 1.0), (0.9, 2.0)], vec![(3.0, 4.0)]]);
    }

    #[test]
    fn channels_join_split_and_leave_graphs() {
        let (a, b, c) = (lane("Boost [psi]"), lane("Target Boost [psi]"), lane("RPM"));
        let mut g = Graphs::default();
        for l in [&a, &b, &c, &a] {
            g.add(l);
        }
        g.join(&a, &b);
        assert_eq!(g.0, [vec![a.clone(), b.clone()], vec![c.clone()]]);
        g.split(&b);
        assert_eq!(g.0, [vec![a.clone()], vec![b.clone()], vec![c]]);
        g.toggle(&a);
        assert!(!g.contains(&a) && g.contains(&b));
    }

    #[test]
    fn neighboring_lines_differ_and_keep_their_colors() {
        let lanes: Vec<_> = (0..20).map(|i| lane(&format!("C{i}"))).collect();
        let mut colors = LineColors::default();
        let paint = |colors: &mut LineColors, lanes: &[Lane]| {
            let mut out = vec![Color32::BLACK; lanes.len()];
            colors.assign(lanes.iter().zip(&mut out));
            for w in out.windows(3) {
                assert_ne!(w[0], w[2]);
            }
            let slot = |c: &Color32| COLORS.iter().position(|k| k == c).unwrap();
            for w in out.windows(2) {
                let (a, b) = (slot(&w[0]), slot(&w[1]));
                assert!(a != b && !ALIKE.contains(&(a.min(b), a.max(b))));
            }
            out
        };
        let all = paint(&mut colors, &lanes);
        assert_eq!(all[..7], COLORS);
        // closing a graph leaves the others as they were
        let fewer = [&lanes[..4], &lanes[5..]].concat();
        let after = paint(&mut colors, &fewer);
        assert_eq!(after, [&all[..4], &all[5..]].concat());
        // whichever graph is closed, neighbors stay distinct
        for gone in 1..lanes.len() {
            paint(&mut colors, &lanes);
            paint(&mut colors, &[&lanes[..gone], &lanes[gone + 1..]].concat());
        }
        // neighbors that would match are told apart again
        paint(
            &mut colors,
            &[lanes[0].clone(), lanes[7].clone(), lanes[14].clone()],
        );
        colors.count = FEW_COLORS;
        let few = paint(&mut colors, &lanes);
        assert!(few.iter().all(|c| COLORS[..FEW_COLORS].contains(c)));
    }

    #[test]
    fn ticks_are_round_numbers() {
        assert_eq!(tick_step(4300.0, 4.0), 2000.0);
        assert_eq!(tick_step(0.9, 4.0), 0.25);
        assert_eq!(tick_text(0.25, 0.25), "0.25");
        assert_eq!(tick_text(-0.0, 2000.0), "0");
        assert_eq!(tick_text(6000.0, 2000.0), "6000");
    }
}
