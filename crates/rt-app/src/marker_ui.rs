use std::path::PathBuf;

use egui::{Key, Ui};
use rt_core::marker::{MARKER_KEYS, MarkerTrigger};

use super::{RtApp, theme};

#[derive(Default)]
pub(super) struct MarkerUi {
    scope: Option<(PathBuf, String)>,
    key: Option<Key>,
    known_down: Option<bool>,
    needs_release: bool,
    pub label: String,
    note: String,
}

impl RtApp {
    pub(super) fn sync_marker_vehicle(&mut self) {
        let scope = self
            .mgr_store
            .as_ref()
            .zip(self.mgr_vehicle.as_ref())
            .map(|(store, id)| (store.root().to_path_buf(), id.clone()));
        if self.marker.scope == scope {
            return;
        }
        self.marker.note = self
            .session
            .set_marker_vehicle(scope.as_ref().map(|(_, id)| id.as_str()))
            .err()
            .unwrap_or_default();
        self.marker.scope = scope;
        self.marker.key = None;
    }

    pub(super) fn marker_keyboard(&mut self, ui: &Ui) {
        let MarkerTrigger::Keyboard { key: key_name } = self.session.marker_trigger() else {
            self.marker.key = None;
            return;
        };
        let Some(key) = Key::from_name(&key_name) else {
            return;
        };
        let take_id = self.session.worker.markers.take_id();
        let capture = !ui.ctx().text_edit_focused()
            && !(key == Key::Space && ui.ctx().egui_wants_keyboard_input());
        // Egui computes repeat from held state and clears it on focus loss.
        // If this key was down at focus loss, require a real release after
        // returning before accepting it again (held keys can auto-repeat).
        let (level, presses) = ui.input(|i| {
            if self.marker.key != Some(key) {
                self.marker.key = Some(key);
                self.marker.known_down = i.focused.then(|| i.key_down(key));
                self.marker.needs_release = false;
                return (self.marker.known_down, 0);
            }
            if !i.focused
                || i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::WindowFocused(false)))
            {
                self.marker.needs_release |= self.marker.known_down == Some(true);
                self.marker.known_down = None;
                return (None, 0);
            }
            let mut presses = 0;
            for event in &i.events {
                if let egui::Event::Key {
                    key: k,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } = event
                    && *k == key
                {
                    if !pressed {
                        self.marker.needs_release = false;
                    }
                    if *pressed
                        && !repeat
                        && !self.marker.needs_release
                        && self.marker.known_down == Some(false)
                        && capture
                        && modifiers.is_none()
                    {
                        presses += 1;
                    }
                    self.marker.known_down = Some(*pressed);
                }
            }
            self.marker.known_down = Some(i.key_down(key));
            (self.marker.known_down, presses)
        });
        self.session
            .marker_keyboard_input(&key_name, level, false, take_id);
        for _ in 0..presses {
            self.session
                .marker_keyboard_input(&key_name, level, true, take_id);
        }
    }

    pub(super) fn add_marker_button(&mut self, ui: &mut Ui, recording: bool) {
        if ui
            .add_enabled(recording, egui::Button::new("Add marker"))
            .on_disabled_hover_text(
                "Start recording to add a marker. No trigger or ECU connection is needed.",
            )
            .on_hover_text("Add the Logger's marker label to this take (or “Marker” if blank).")
            .clicked()
        {
            match self.session.add_log_marker(Some(&self.marker.label)) {
                Ok(event) => self.marker.note = format!("Added: {}", event.label),
                Err(e) => self.marker.note = e,
            }
        }
    }

    pub(super) fn marker_controls(&mut self, ui: &mut Ui) {
        let state = self.session.marker_status();
        let recording = self.session.recording();
        let mut change = None;
        ui.horizontal_wrapped(|ui| {
            ui.label("Marker trigger");
            ui.add_enabled_ui(state.vehicle_id.is_some(), |ui| {
                let selected = match &state.trigger {
                    MarkerTrigger::Off => "Off".to_string(),
                    MarkerTrigger::Keyboard { key } => format!("Keyboard: {key}"),
                    MarkerTrigger::EcuSwitch { switch_id } => state.switches.iter().find(|s| s.id == *switch_id)
                        .map_or_else(|| format!("ECU switch: {switch_id} (unavailable)"), |s| format!("ECU switch: {}", s.name)),
                };
                egui::ComboBox::from_id_salt("marker_source").selected_text(selected).width(220.0).show_ui(ui, |ui| {
                    if ui.selectable_label(state.trigger == MarkerTrigger::Off, "Off").clicked() {
                        change = Some(MarkerTrigger::Off);
                    }
                    if ui.selectable_label(matches!(state.trigger, MarkerTrigger::Keyboard { .. }), "Keyboard").clicked()
                        && !matches!(state.trigger, MarkerTrigger::Keyboard { .. })
                    {
                        change = Some(MarkerTrigger::Keyboard { key: "F8".into() });
                    }
                    ui.separator();
                    ui.label("Driver switches (active logger definitions)");
                    if state.switches.is_empty() {
                        ui.colored_label(theme::MUTED, "No supported driver switches on this connection");
                    }
                    for s in &state.switches {
                        if ui.selectable_label(matches!(&state.trigger, MarkerTrigger::EcuSwitch { switch_id } if switch_id == &s.id),
                            format!("{} ({})", s.name, s.id)).clicked()
                        {
                            change = Some(MarkerTrigger::EcuSwitch { switch_id: s.id.clone() });
                        }
                    }
                });
                if let MarkerTrigger::Keyboard { key } = &state.trigger {
                    egui::ComboBox::from_id_salt("marker_key").selected_text(key).width(50.0).show_ui(ui, |ui| {
                        for &value in MARKER_KEYS {
                            if ui.selectable_label(key == value, value).clicked() {
                                change = Some(MarkerTrigger::Keyboard { key: value.into() });
                            }
                        }
                    });
                }
            });
            if state.vehicle_id.is_none() {
                ui.colored_label(theme::MUTED, "Open a vehicle to save a trigger.");
            }
            let testable = match &state.trigger {
                MarkerTrigger::Off => false,
                MarkerTrigger::Keyboard { .. } => true,
                MarkerTrigger::EcuSwitch { switch_id } => state.switches.iter().any(|s| s.id == *switch_id),
            };
            if ui.add_enabled(!recording && (state.testing || testable),
                egui::Button::new(if state.testing { "End test" } else { "Test trigger" })).clicked()
            {
                self.marker.note = self.session.set_marker_test(!state.testing).err().unwrap_or_default();
            }
            if state.testing {
                let (text, color) = match state.pressed {
                    Some(true) => ("Pressed", theme::GOOD),
                    Some(false) => ("Released", theme::MUTED),
                    None => ("Waiting for trigger input", theme::WARN),
                };
                ui.colored_label(color, text);
            }
        });
        if let Some(trigger) = change.filter(|trigger| *trigger != state.trigger) {
            self.marker.note = self
                .session
                .save_marker_trigger(None, trigger)
                .map_or_else(|e| e, |()| "Marker trigger saved".into());
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Manual marker label");
            ui.add(
                egui::TextEdit::singleline(&mut self.marker.label)
                    .desired_width(150.0)
                    .char_limit(120)
                    .hint_text("Marker"),
            );
            ui.small(if state.testing {
                "Test while stationary; no markers are recorded."
            } else {
                "Trigger presses add markers only while recording."
            });
        });
        if !self.marker.note.is_empty() {
            ui.colored_label(theme::MUTED, &self.marker.note);
        }
    }
}
