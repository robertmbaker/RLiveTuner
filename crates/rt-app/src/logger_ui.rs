//! Logger tab: parameter selection, profiles and the live dashboard.

use egui::Ui;

use rt_comms::worker::WorkerCommand;
use rt_core::tunestore::LogProfile;

use super::{RtApp, fmt};
use crate::theme;

impl RtApp {
    pub(super) fn param_sidebar(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        // the worker republishes the column list when the ECU's logger
        // definitions resolve at connect; re-sync the local toggle
        // mirror to the worker's actual enablement when that happens
        // logging ticks mirror the worker — the source of truth survives
        // profile loads and copilot/MCP applies; a fresh set starts dark
        if self.enabled.len() != cols.len() {
            self.enabled = if snap.enabled.len() == cols.len() {
                snap.enabled.clone()
            } else {
                vec![false; cols.len()]
            };
        }
        ui.heading("Parameters");
        let st = self.session.worker.status.load_full();
        let show_push = crate::dynamic_push_v2_ui::available(&st);
        let reset_scroll = ui
            .horizontal(|ui| {
                let width = (ui.available_width() - 94.0).max(60.0);
                let response = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.parameter_filter)
                            .desired_width(width)
                            .hint_text("Filter parameters…"),
                    )
                    .on_hover_text(
                        "Search Poll and Push by name or unit. All words must match, in any order.",
                    );
                let clear = ui
                    .add_enabled(
                        !self.parameter_filter.is_empty(),
                        egui::Button::new("Clear filter"),
                    )
                    .clicked();
                if clear {
                    self.parameter_filter.clear();
                }
                response.changed() || clear
            })
            .inner;
        let query = self.parameter_filter.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let filtering = !terms.is_empty();
        let visible: Vec<_> = cols
            .iter()
            .enumerate()
            .filter(|(_, (name, unit))| {
                if rt_comms::wideband_analysis::managed(name) {
                    return false;
                }
                if !filtering {
                    return true;
                }
                let text = format!("{name} {unit}").to_lowercase();
                terms.iter().all(|term| text.contains(term))
            })
            .collect();
        let matches: std::collections::HashSet<&str> =
            visible.iter().map(|(_, col)| col.0.as_str()).collect();
        let poll_height = if show_push {
            (ui.available_height() * 0.42).max(0.0)
        } else {
            crate::dynamic_push_v2_ui::clear_draft(ui.ctx());
            f32::INFINITY // the Poll scroller takes the full remaining panel
        };
        ui.heading("Poll");
        let is_push = |name: &str| st.dynamic_push_v2.selected.iter().any(|(n, _)| n == name);
        ui.label(
            egui::RichText::new("☐ tick = collect + record · graph them on Telemetry")
                .small()
                .color(theme::MUTED),
        );
        ui.horizontal(|ui| {
            for (on, label) in [(true, "All"), (false, "None")] {
                let label = if filtering {
                    format!("{label} shown")
                } else {
                    label.into()
                };
                if ui
                    .add_enabled(!visible.is_empty(), egui::Button::new(label))
                    .on_hover_text(
                        "Change only visible Poll rows. Applied Push channels keep Poll fallback.",
                    )
                    .clicked()
                {
                    for &(i, (name, _)) in &visible {
                        self.enabled[i] = on || is_push(name);
                    }
                    self.session.command(WorkerCommand::SetPollRows {
                        names: matches.iter().map(|n| (*n).to_owned()).collect(),
                        enabled: on,
                    });
                }
            }
            if filtering {
                ui.small(format!("{} shown", visible.len()));
            }
        });
        if !st.params_source.is_empty() {
            ui.label(egui::RichText::new(st.params_source.clone()).weak().small());
        }
        for (i, (name, _)) in cols.iter().enumerate() {
            if is_push(name) || rt_comms::wideband_analysis::managed(name) {
                self.enabled[i] = true;
            }
        }
        let poll = egui::ScrollArea::vertical()
            .id_salt("logger_poll_rows")
            .max_height(poll_height)
            .auto_shrink([false, false]);
        let poll = if reset_scroll {
            poll.vertical_scroll_offset(0.0)
        } else {
            poll
        };
        poll.show(ui, |ui| {
            if filtering && visible.is_empty() {
                ui.weak("No Poll matches");
            }
            for (i, (name, unit)) in visible {
                let v = snap.values.get(i).copied().unwrap_or(f64::NAN);
                let frame = egui::Frame::new()
                    .fill(theme::SIDE)
                    .inner_margin(egui::Margin::symmetric(4, 2));
                frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let mut on = self.enabled[i];
                        if ui
                            .push_id(i, |ui| {
                                ui.add_enabled(
                                    !is_push(name),
                                    egui::Checkbox::without_text(&mut on),
                                )
                            })
                            .inner
                            .on_disabled_hover_text(
                                "Kept enabled for Push fallback; clear its Push rate first",
                            )
                            .on_hover_text("collect + record this parameter")
                            .changed()
                        {
                            self.enabled[i] = on;
                            self.session.command(WorkerCommand::SetParamEnabled {
                                name: name.clone(),
                                enabled: on,
                            });
                        }
                        // truncate name/value/unit: the mock feed can emit
                        // absurdly long names and values which previously
                        // overflowed the row right-to-left into negative x
                        let has_unit = !unit.is_empty();
                        let unit_w = if has_unit {
                            46.0f32.min(ui.available_width())
                        } else {
                            0.0
                        };
                        let value_w = 120.0f32.min(ui.available_width() - unit_w);
                        let name_w = (ui.available_width() - value_w - unit_w - 12.0).max(50.0);
                        ui.add_sized([name_w, 16.0], egui::Label::new(name.as_str()).truncate())
                            .on_hover_text(name);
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
        if show_push {
            ui.separator();
            crate::dynamic_push_v2_ui::controls(
                ui,
                &self.session,
                &st,
                filtering.then_some(&matches),
                reset_scroll,
            );
        }
    }

    pub(super) fn logger_tab(&mut self, ui: &mut Ui) {
        // param list belongs to the logger: nested left panel, only here
        egui::Panel::left("params")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| self.param_sidebar(ui));

        // named logging profiles: load / save / AI-built; the graph
        // itself lives on the Telemetry tab now
        self.profiles_bar(ui);
        self.wideband_controls(ui);
        ui.separator();
        self.marker_controls(ui);
        ui.separator();

        if !self.gauges.show(ui, &self.session) {
            self.dashboard(ui);
        }
        ui.separator();

        // DTC strip
        let snap = self.session.worker.latest.load_full();
        if !snap.dtc_active.is_empty() {
            ui.separator();
            ui.colored_label(
                theme::BAD,
                format!("DTCs active: {}", snap.dtc_active.join(", ")),
            );
        }
    }

    pub(super) fn profiles_bar(&mut self, ui: &mut Ui) {
        if let Some(s) = self.mgr_store.as_ref() {
            self.profiles = s.list_profiles();
        }
        let names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        if self.prof_pick > names.len() {
            self.prof_pick = 0;
        }
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label("Logging profile:");
                let cur = if self.prof_pick == 0 {
                    "(none)".to_string()
                } else {
                    names[self.prof_pick - 1].clone()
                };
                egui::ComboBox::from_id_salt("prof_pick")
                    .selected_text(cur)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.prof_pick, 0, "(none)");
                        for (i, nm) in names.iter().enumerate() {
                            ui.selectable_value(&mut self.prof_pick, i + 1, nm);
                        }
                    });
                if self.prof_pick > 0 && ui.button("Load").clicked() {
                    let nm = names[self.prof_pick - 1].clone();
                    if let Some(p) = self.profiles.iter().find(|p| p.name == nm) {
                        self.session
                            .command(WorkerCommand::ApplyParamSelection {
                                names: p.params.clone(),
                            });
                        self.prof_msg =
                            format!("profile '{nm}' loaded ({} params)", p.params.len());
                    }
                }
                if self.prof_pick > 0 && ui.button("Delete").clicked() {
                    let nm = names[self.prof_pick - 1].clone();
                    if let Some(s) = self.mgr_store.as_ref() {
                        match s.delete_profile(&nm) {
                            Ok(()) => {
                                self.prof_pick = 0;
                                self.prof_msg = format!("profile '{nm}' deleted");
                            }
                            Err(e) => self.prof_msg = format!("profile delete failed: {e}"),
                        }
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_sized(
                    [170.0, 18.0],
                    egui::TextEdit::singleline(&mut self.prof_name).hint_text("new profile name"),
                );
                ui.add_sized(
                    [210.0, 18.0],
                    egui::TextEdit::singleline(&mut self.prof_note)
                        .hint_text("notes \u{2014} what task is this log for"),
                );
                if ui.button("Save current selection").clicked() {
                    let cols = self.session.column_list();
                    let sel: Vec<String> = cols
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| self.enabled.get(*i).copied().unwrap_or(false))
                        .map(|(_, (n, _))| n.clone())
                        .collect();
                    if sel.is_empty() {
                        self.prof_msg = "nothing selected to save".into();
                    } else if let Some(s) = self.mgr_store.as_ref() {
                        let pr = LogProfile {
                            name: self.prof_name.clone(),
                            params: sel,
                            notes: self.prof_note.clone(),
                            created: 0,
                        };
                        match s.save_profile(pr) {
                            Ok(p) => {
                                self.prof_msg =
                                    format!("profile '{}' saved ({} params)", p.name, p.params.len());
                                self.prof_name.clear();
                                self.prof_note.clear();
                            }
                            Err(e) => self.prof_msg = format!("profile save failed: {e}"),
                        }
                    } else {
                        self.prof_msg = "set a manager root on the Vehicles tab first".into();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_sized(
                    [330.0, 18.0],
                    egui::TextEdit::singleline(&mut self.ai_task)
                        .hint_text("tuning task for an AI-built profile (knock pull, part-throttle AFR\u{2026})"),
                );
                if ui
                    .button("Ask copilot")
                    .on_hover_text(
                        "writes a profile-building prompt into the copilot chat; the copilot \
                         lists params, picks them, saves and applies the profile",
                    )
                    .clicked()
                {
                    let task = if self.ai_task.trim().is_empty() {
                        "general drive-quality logging".to_string()
                    } else {
                        self.ai_task.trim().to_string()
                    };
                    self.chat_input = format!(
                        "Build a logging profile for this tuning task: {task}. Call \
                         list_logging_params to see what this ECU supports, choose the \
                         parameters that actually matter for the task (stay focused, 10-25 \
                         params), save_logging_profile with a short descriptive name, then \
                         apply_logging_profile."
                    );
                    self.prof_msg = "prompt written into the copilot chat \u{2014} send it there".into();
                }
            });
            if !self.prof_msg.is_empty() {
                let bad = self.prof_msg.contains("failed") || self.prof_msg.contains("nothing");
                ui.colored_label(if bad { theme::BAD } else { theme::MUTED }, &self.prof_msg);
            }
        });
    }

    /// Legacy numeric fallback when no custom gauge layout is saved.
    pub(super) fn dashboard(&mut self, ui: &mut Ui) {
        let snap = self.session.worker.latest.load_full();
        let cols = self.session.column_list();
        let active: Vec<(usize, &String, &String)> = cols
            .iter()
            .enumerate()
            .filter(|(i, _)| self.enabled.get(*i).copied().unwrap_or(false))
            .map(|(i, (n, u))| (i, n, u))
            .collect();
        if active.is_empty() {
            ui.colored_label(
                theme::MUTED,
                "Nothing selected \u{2014} tick parameters in the list (left), load a profile, or ask the copilot.",
            );
            return;
        }
        let tile_w = 190.0f32;
        let per = ((ui.available_width() / tile_w).floor() as usize).max(1);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for chunk in active.chunks(per) {
                    ui.horizontal(|ui| {
                        for (i, name, unit) in chunk {
                            let v = snap.values.get(*i).copied().unwrap_or(f64::NAN);
                            egui::Frame::new()
                                .fill(theme::SIDE)
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(tile_w - 24.0);
                                    ui.label(
                                        egui::RichText::new(name.as_str())
                                            .small()
                                            .color(theme::MUTED),
                                    );
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(fmt(v)).monospace().size(20.0),
                                        );
                                        if !unit.is_empty() {
                                            ui.label(
                                                egui::RichText::new(unit.as_str())
                                                    .small()
                                                    .color(theme::MUTED),
                                            );
                                        }
                                    });
                                });
                            ui.add_space(8.0);
                        }
                    });
                    ui.add_space(6.0);
                }
            });
    }
}
