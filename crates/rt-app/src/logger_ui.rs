//! Logger tab: one channel list for Poll and Push, and the Live and Setup
//! views. Profiles are in `profile_ui`.

use std::collections::HashMap;

use egui::{Align, Button, Color32, Layout, RichText, Ui, UiBuilder};

use rt_comms::worker::WorkerCommand;

use super::{RtApp, fmt};
use crate::dynamic_push_v2_ui::{Source, applied, available, pushed_now};
use crate::theme;

const ROW_H: f32 = 40.0;
const GROUP_H: f32 = 26.0;
const BUTTON_H: f32 = 25.0;
const POLL_W: f32 = 52.0;
const PUSH_W: f32 = 116.0;
const GAP: f32 = 4.0;
const DIM: Color32 = Color32::from_gray(0xA6);

enum Item {
    Group(Source, usize),
    Row(usize),
}

/// One source button in a channel row: filled in its own color while chosen.
fn source_button(source: Source, text: &str, on: bool, width: f32) -> Button<'_> {
    let (fill, line, ink) = if on {
        let c = source.color();
        (c.gamma_multiply(0.35), c, Color32::WHITE)
    } else {
        (Color32::TRANSPARENT, Color32::from_gray(0x55), DIM)
    };
    Button::new(RichText::new(text).size(12.0).color(ink))
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, line))
        .min_size(egui::vec2(width, BUTTON_H))
}

impl RtApp {
    /// How the list shows a channel: staged Push choices included.
    pub(super) fn shown_source(&self, i: usize, name: &str) -> Option<Source> {
        self.push_draft.source(name).or_else(|| {
            (self.enabled.get(i) == Some(&true) && !self.push_draft.stops(name))
                .then_some(Source::Poll)
        })
    }

    /// How a channel is collected right now, for the gauges.
    fn live_source(&self, i: usize, name: &str) -> Option<Source> {
        pushed_now(&self.session.worker.status.load(), name)
            .or_else(|| (self.enabled.get(i) == Some(&true)).then_some(Source::Poll))
    }

    /// Poll changes take effect at once. Push changes wait for Apply.
    fn choose_source(&mut self, i: usize, name: &str, want: Option<Source>) {
        let pushed = applied(&self.session.worker.status.load(), name).is_some();
        let hz = want.and_then(Source::hz);
        self.push_draft.set(name, hz, want.is_none());
        let on = want.is_some();
        if hz.is_none() && !pushed && self.enabled[i] != on {
            self.enabled[i] = on;
            self.session.command(WorkerCommand::SetParamEnabled {
                name: name.to_owned(),
                enabled: on,
            });
        }
    }

    /// Mirror the worker's logging selection, which profiles and agents also
    /// change. A click shows at once, before the worker has caught up.
    fn sync_enabled(&mut self, columns: &[(String, String)]) {
        let gauges = &self.session.worker.gauges;
        let worker = gauges.lock().unwrap().enabled().to_vec();
        if self.enabled_seen != worker || self.enabled.len() != columns.len() {
            self.enabled.clone_from(&worker);
            self.enabled.resize(columns.len(), false);
            self.enabled_seen = worker;
        }
        for (on, (name, _)) in self.enabled.iter_mut().zip(columns) {
            *on |= rt_comms::wideband_analysis::managed(name);
        }
    }

    pub(super) fn logger_tab(&mut self, ui: &mut Ui) {
        let columns = self.session.column_list();
        let status = self.session.worker.status.load_full();
        self.sync_enabled(&columns);
        self.push_draft.sync(&status);

        egui::Panel::top("logger_session").show(ui, |ui| self.session_strip(ui));
        egui::Panel::left("logger_channels")
            .resizable(true)
            .default_size(386.0)
            .size_range(330.0..=640.0)
            .show(ui, |ui| self.channel_list(ui, &columns));
        theme::main_area(ui, |ui| self.logger_main(ui, &columns));
    }

    fn logger_main(&mut self, ui: &mut Ui, columns: &[(String, String)]) {
        ui.horizontal(|ui| {
            for (setup, label) in [(false, "Live"), (true, "Setup")] {
                if theme::view_tab(ui, self.logger_setup == setup, label) {
                    self.logger_setup = setup;
                }
            }
        });
        ui.separator();
        let dtcs = &self.session.worker.latest.load().dtc_active;
        if !dtcs.is_empty() {
            ui.colored_label(theme::BAD, format!("DTCs active: {}", dtcs.join(", ")));
        }
        if self.logger_setup {
            self.logger_setup_view(ui);
            return;
        }
        let sources: HashMap<&str, Source> = columns
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _))| Some((name.as_str(), self.live_source(i, name)?)))
            .collect();
        let session = self.session.clone();
        let mut gauges = std::mem::take(&mut self.gauges);
        gauges.show(
            ui,
            &session,
            |name| sources.get(name).copied(),
            |ui| self.dashboard(ui, columns),
        );
        self.gauges = gauges;
    }

    // ---------------- channel list ----------------

    fn channel_list(&mut self, ui: &mut Ui, columns: &[(String, String)]) {
        let status = self.session.worker.status.load_full();
        let can_push = available(&status);
        egui::Panel::bottom("logger_push")
            .resizable(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                if can_push {
                    self.push_draft.footer(ui, &self.session, &status);
                } else {
                    self.poll_only_note(ui, &status);
                }
                ui.add_space(4.0);
            });

        ui.add_space(4.0);
        let reset_scroll = self.channel_search(ui);
        let query = self.parameter_filter.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let matches: Vec<usize> = columns
            .iter()
            .enumerate()
            .filter(|(_, (name, unit))| {
                let text = format!("{name} {unit}").to_lowercase();
                !rt_comms::wideband_analysis::managed(name)
                    && terms.iter().all(|term| text.contains(term))
            })
            .map(|(i, _)| i)
            .collect();
        let items = self.channel_items(columns, &matches);
        self.channel_header(ui, columns, &matches, can_push);

        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("logger_channel_rows")
            .auto_shrink([false, false]);
        if reset_scroll {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let snap = self.session.worker.latest.load_full();
        let mut choice = None;
        // Only rows in view are laid out: a catalog can hold hundreds.
        scroll.show_viewport(ui, |ui, viewport| {
            if items.is_empty() {
                ui.weak(if !self.show_all_channels && terms.is_empty() {
                    "No channels selected. Choose All to add some."
                } else {
                    "No channels match."
                });
                return;
            }
            let origin = ui.max_rect().min;
            let width = ui.available_width();
            let mut y = 0.0;
            for item in &items {
                let height = match item {
                    Item::Group(..) => GROUP_H,
                    Item::Row(_) => ROW_H,
                };
                let top = y;
                y += height;
                if y < viewport.min.y || top > viewport.max.y {
                    continue;
                }
                let rect = egui::Rect::from_min_size(
                    origin + egui::vec2(0.0, top),
                    egui::vec2(width, height),
                );
                match item {
                    Item::Group(source, count) => group_row(ui, rect, *source, *count),
                    Item::Row(i) => {
                        let value = snap.values.get(*i).copied().unwrap_or(f64::NAN);
                        if let Some(want) =
                            self.channel_row(ui, rect, *i, &columns[*i], value, can_push)
                        {
                            choice = Some((*i, want));
                        }
                    }
                }
            }
            ui.allocate_space(egui::vec2(width, y));
        });
        if let Some((i, want)) = choice {
            self.choose_source(i, &columns[i].0, want);
        }
    }

    /// Search box and Selected/All. True when the list should go to its top.
    fn channel_search(&mut self, ui: &mut Ui) -> bool {
        let mut moved = false;
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 124.0).max(80.0);
            let edit = egui::TextEdit::singleline(&mut self.parameter_filter)
                .desired_width(width)
                .margin(egui::Margin::symmetric(6, 4))
                .hint_text("Find a channel");
            let find = theme::text_field(ui, edit)
                .on_hover_text("Search by name or unit. All words must match, in any order.");
            if find.changed() {
                moved = true;
                // Searching is for finding something new to log.
                self.show_all_channels |= !self.parameter_filter.is_empty();
            }
            ui.spacing_mut().item_spacing.x = 2.0;
            for (all, label) in [(false, "Selected"), (true, "All")] {
                let on = self.show_all_channels == all;
                if ui.selectable_label(on, label).clicked() {
                    self.show_all_channels = all;
                    moved = true;
                }
            }
        });
        moved
    }

    /// Rows to show: everything that matches, or the selection by source.
    fn channel_items(&self, columns: &[(String, String)], matches: &[usize]) -> Vec<Item> {
        if self.show_all_channels {
            return matches.iter().map(|&i| Item::Row(i)).collect();
        }
        let mut items = Vec::new();
        for source in Source::ALL {
            let rows: Vec<_> = matches
                .iter()
                .filter(|&&i| self.shown_source(i, &columns[i].0) == Some(source))
                .map(|&i| Item::Row(i))
                .collect();
            if !rows.is_empty() {
                items.push(Item::Group(source, rows.len()));
                items.extend(rows);
            }
        }
        items
    }

    /// Column heads, drawn from the right like the rows so they line up.
    fn channel_header(
        &mut self,
        ui: &mut Ui,
        columns: &[(String, String)],
        matches: &[usize],
        can_push: bool,
    ) {
        let size = egui::vec2(ui.available_width(), 24.0);
        ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            ui.spacing_mut().button_padding.x = 2.0;
            ui.add_space(6.0);
            if can_push {
                let push = ui.add_sized(
                    [PUSH_W, 22.0],
                    egui::Label::new(RichText::new("Push").strong()),
                );
                ui.painter().hline(
                    push.rect.x_range(),
                    push.rect.bottom(),
                    egui::Stroke::new(1.0, theme::MUTED),
                );
                ui.add_space(GAP);
            }
            let head = RichText::new("Poll \u{25be}").color(Source::Poll.color());
            let head = Button::new(head).min_size(egui::vec2(POLL_W, 22.0));
            egui::containers::menu::MenuButton::from_button(head).ui(ui, |ui| {
                for (on, label) in [(true, "Poll all shown"), (false, "Poll none shown")] {
                    if ui
                        .add_enabled(!matches.is_empty(), Button::new(label))
                        .on_hover_text("Channels hidden by the search are left alone.")
                        .clicked()
                    {
                        self.poll_rows(columns, matches, on);
                    }
                }
            });
            let source = self.session.worker.status.load().params_source.clone();
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.weak("Channel").on_hover_text(if source.is_empty() {
                    "Built-in channels".to_owned()
                } else {
                    source
                });
            });
        });
    }

    fn poll_rows(&mut self, columns: &[(String, String)], rows: &[usize], on: bool) {
        let status = self.session.worker.status.load_full();
        for &i in rows {
            self.enabled[i] = on || applied(&status, &columns[i].0).is_some();
        }
        self.session.command(WorkerCommand::SetPollRows {
            names: rows.iter().map(|&i| columns[i].0.clone()).collect(),
            enabled: on,
        });
    }

    /// Draw one channel. Returns the clicked source, or `Some(None)` for off.
    fn channel_row(
        &self,
        ui: &mut Ui,
        rect: egui::Rect,
        i: usize,
        (name, unit): &(String, String),
        value: f64,
        can_push: bool,
    ) -> Option<Option<Source>> {
        let current = self.shown_source(i, name);
        let mut clicked = None;
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            egui::Stroke::new(1.0, Color32::from_gray(0x30)),
        );
        let row = UiBuilder::new()
            .id_salt(("logger_channel", i))
            .max_rect(rect)
            .layout(Layout::right_to_left(Align::Center));
        let ui = &mut ui.new_child(row);
        ui.spacing_mut().item_spacing.x = GAP;
        ui.spacing_mut().button_padding.x = 2.0;
        ui.add_space(6.0);
        let mut button = |ui: &mut Ui, source: Source, text: &str, free: bool, width: f32| {
            let on = current == Some(source);
            let response = ui
                .add_enabled(free || on, source_button(source, text, on, width))
                .on_hover_text(if on {
                    format!("{}. Click to stop logging {name}.", source.label())
                } else {
                    format!("Log {name} with {}", source.label())
                })
                .on_disabled_hover_text("No free Push slot at this rate");
            if response.clicked() {
                clicked = Some((!on).then_some(source));
            }
        };
        if can_push {
            if self.push_draft.supports(name) {
                let half = (PUSH_W - GAP) / 2.0;
                for (source, hz, text) in [
                    (Source::Push100, 100, "100 Hz"),
                    (Source::Push20, 20, "20 Hz"),
                ] {
                    let free = self.push_draft.editable() && self.push_draft.has_room(hz);
                    button(ui, source, text, free, half);
                }
            } else {
                let text = RichText::new("Poll only").size(12.0).color(theme::MUTED);
                ui.add_sized([PUSH_W, BUTTON_H], egui::Label::new(text));
            }
            ui.add_space(GAP);
        }
        button(ui, Source::Poll, "Poll", true, POLL_W);
        ui.add_space(GAP);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(4.0);
            let ink = if current.is_some() { 0xE2 } else { 0xA6 };
            let title = RichText::new(name).color(Color32::from_gray(ink));
            ui.add(egui::Label::new(title).truncate())
                .on_hover_text(name);
            let reading = if self.enabled.get(i) == Some(&true) && value.is_finite() {
                format!("{} {unit}", fmt(value))
            } else {
                unit.clone()
            };
            let reading = RichText::new(reading).monospace().size(11.5).color(DIM);
            ui.add(egui::Label::new(reading).truncate());
        });
        clicked
    }

    fn poll_only_note(&self, ui: &mut Ui, status: &rt_core::snapshot::WorkerStatus) {
        let push = &status.dynamic_push_v2;
        let note = if !status.connected {
            "Push channels are offered when a supported modified ECU is connected."
        } else if push.capable || push.catalog_mismatch {
            "This ECU can push, but its channel list does not match the loaded definitions."
        } else {
            "This ECU supports polling only. Push needs modified firmware."
        };
        ui.add(egui::Label::new(note).wrap());
        let saved = self.profile().and_then(|p| p.push.as_ref());
        if status.connected && saved.is_some_and(|p| !p.is_empty()) {
            ui.weak("Push channels in this profile are polled instead.");
        }
    }

    // ---------------- Live and Setup ----------------

    /// One tile per collected channel, until a gauge layout is saved.
    fn dashboard(&self, ui: &mut Ui, columns: &[(String, String)]) {
        let snap = self.session.worker.latest.load_full();
        let mut active: Vec<(usize, Source)> = columns
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _))| Some((i, self.live_source(i, name)?)))
            .collect();
        if active.is_empty() {
            ui.colored_label(
                theme::MUTED,
                "Nothing selected. Choose channels in the list, or pick a profile.",
            );
            return;
        }
        active.sort_by_key(|(_, source)| Source::ALL.iter().position(|s| s == source));
        let gap = 8.0;
        let per = ((ui.available_width() + gap) / (150.0 + gap))
            .floor()
            .max(1.0);
        let width = ((ui.available_width() + gap) / per - gap).floor();
        for row in active.chunks(per as usize) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for &(i, source) in row {
                    let (name, unit) = &columns[i];
                    let value = snap.values.get(i).copied().unwrap_or(f64::NAN);
                    live_tile(ui, width, name, unit, value, source);
                }
            });
            ui.add_space(gap - 4.0);
        }
    }

    fn logger_setup_view(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .id_salt("logger_setup")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.strong("Marker button");
                self.marker_controls(ui);
                ui.add_space(12.0);
                self.wideband_controls(ui);
                ui.add_space(12.0);
                self.profile_setup(ui);
            });
    }
}

fn group_row(ui: &Ui, rect: egui::Rect, source: Source, count: usize) {
    ui.painter()
        .rect_filled(rect, 0.0, Color32::from_gray(0x2D));
    ui.painter().text(
        rect.left_center() + egui::vec2(6.0, 0.0),
        egui::Align2::LEFT_CENTER,
        format!("{} · {count}", source.label()),
        egui::FontId::proportional(13.0),
        source.color(),
    );
}

fn live_tile(ui: &mut Ui, width: f32, name: &str, unit: &str, value: f64, source: Source) {
    egui::Frame::new()
        .fill(theme::SIDE)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(width - 20.0);
                ui.add(egui::Label::new(RichText::new(name).color(DIM)).truncate())
                    .on_hover_text(name);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(fmt(value)).size(22.0));
                    let unit = RichText::new(unit).small().color(theme::MUTED);
                    ui.add(egui::Label::new(unit).truncate());
                });
                ui.label(
                    RichText::new(source.label())
                        .size(12.0)
                        .color(source.color()),
                );
            });
        });
}
