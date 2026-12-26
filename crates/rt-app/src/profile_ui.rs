//! Logging profiles, at the top of the Logger tab.

use std::collections::BTreeMap;

use crossbeam_channel::bounded;
use egui::{Button, Ui};
use serde_json::{Value, json};

use rt_agent::registry;
use rt_core::assist::{STAGES, Stage};
use rt_core::tunestore::LogProfile;

use super::RtApp;
use crate::dynamic_push_v2_ui::available;
use crate::theme;

impl RtApp {
    pub(super) fn profile(&self) -> Option<&LogProfile> {
        let name = self.prof_pick.as_ref()?;
        if Stage::builtin(name).is_some() {
            return None;
        }
        self.profiles.iter().find(|p| p.name == *name)
    }

    pub(super) fn profile_strip(&mut self, ui: &mut Ui) {
        let can_push = available(&self.session.worker.status.load());
        if let Some(s) = self.mgr_store.as_ref() {
            self.profiles = s.list_profiles();
        }
        if !can_push {
            self.profiles
                .retain(|p| p.push.as_ref().is_none_or(|rates| rates.is_empty()));
        }
        if self.prof_pick.as_deref().is_some_and(|name| {
            Stage::named(name).is_none() && !(can_push && Stage::push_named(name).is_some())
        }) && self.profile().is_none()
        {
            self.prof_pick = None;
            self.prof_note.clear();
            self.prof_msg.clear();
            self.prof_rx = None;
        }
        if let Some(result) = self.prof_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.prof_rx = None;
            self.prof_msg = match result {
                Ok(v) => loaded_text(&v),
                Err(e) => format!("Profile load failed: {e}"),
            };
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| self.profile_controls(ui, can_push));
        if !self.prof_msg.is_empty() {
            let bad = self.prof_msg.contains("failed");
            ui.colored_label(if bad { theme::BAD } else { theme::MUTED }, &self.prof_msg);
        }
        ui.add_space(4.0);
    }

    fn profile_controls(&mut self, ui: &mut Ui, can_push: bool) {
        ui.label("Profile");
        let mut pick = self.prof_pick.clone();
        egui::ComboBox::from_id_salt("prof_pick")
            .width(270.0)
            .height(540.0)
            .selected_text(pick.as_deref().unwrap_or("(none)"))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut pick, None, "(none)");
                if !self.profiles.is_empty() {
                    ui.separator();
                    ui.weak("Saved profiles");
                    for p in &self.profiles {
                        ui.selectable_value(&mut pick, Some(p.name.clone()), &p.name);
                    }
                }
                if can_push {
                    ui.separator();
                    ui.weak("Built-in tuning profiles · Push");
                    for stage in STAGES {
                        let name = stage.push_name();
                        ui.selectable_value(&mut pick, Some(name.clone()), name)
                            .on_hover_text(stage.notes);
                    }
                }
                ui.separator();
                ui.weak("Built-in tuning profiles · Poll");
                for stage in STAGES {
                    ui.selectable_value(&mut pick, Some(stage.name.to_owned()), stage.name)
                        .on_hover_text(stage.notes);
                }
            });
        if pick != self.prof_pick {
            self.prof_pick = pick;
            self.load_profile();
        }
        if ui
            .add_enabled(self.profile().is_some(), Button::new("Save"))
            .on_hover_text("Save the selected channels, Push rates and notes to this profile")
            .on_disabled_hover_text("Choose a profile, or use More to save a new one")
            .clicked()
            && let Some(name) = self.prof_pick.clone()
        {
            self.save_profile_as(&name);
        }
        theme::sticky_menu(ui, "More \u{25be}", |ui| self.profile_menu(ui));
    }

    /// Apply the picked profile through the same tool agents use.
    pub(super) fn load_profile(&mut self) {
        self.clear_assist_report();
        self.mgr_confirm = None;
        let Some(name) = self.prof_pick.clone() else {
            self.prof_note.clear();
            return;
        };
        let args = json!({"name": name});
        if let Some(stage) = Stage::builtin(&name) {
            self.prof_note = stage.notes.into();
            self.assist.stage = stage.key;
        } else if let Some(profile) = self.profile() {
            self.prof_note = profile.notes.clone();
        } else {
            return;
        }
        self.show_all_channels = false;
        self.push_draft.undo();
        let session = self.session.clone();
        let (tx, rx) = bounded(1);
        self.prof_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(registry::call(
                &session,
                "apply_logging_profile",
                &args,
                "ui",
            ));
        });
    }

    pub(super) fn save_profile_as(&mut self, name: &str) -> bool {
        match self.try_save_profile(name) {
            Ok(p) => {
                self.prof_msg = format!("Saved '{}' ({} channels)", p.name, p.params.len());
                self.prof_pick = Some(p.name);
                true
            }
            Err(e) => {
                self.prof_msg = format!("Profile save failed: {e}");
                false
            }
        }
    }

    fn try_save_profile(&mut self, name: &str) -> Result<LogProfile, String> {
        if Stage::builtin(name).is_some() {
            return Err("Built-in profile. Save a copy with a new name.".into());
        }
        let store = self
            .mgr_store
            .as_ref()
            .ok_or("choose a storage folder on Vehicles first")?;
        let params: Vec<String> = self
            .session
            .column_list()
            .into_iter()
            .enumerate()
            .filter(|(i, (n, _))| {
                self.shown_source(*i, n).is_some() && !rt_comms::wideband_analysis::managed(n)
            })
            .map(|(_, (n, _))| n)
            .collect();
        if params.is_empty() {
            return Err("no channels are selected".into());
        }
        // Without Push here, keep the rates the profile already had.
        let push = if available(&self.session.worker.status.load()) {
            Some(self.push_draft.rates().cloned().collect())
        } else {
            let saved = store.get_profile(name).and_then(|p| p.push);
            saved.map(|mut push: BTreeMap<String, u8>| {
                push.retain(|n, _| params.contains(n));
                push
            })
        };
        let saved = store
            .save_profile(LogProfile {
                name: name.to_owned(),
                params,
                push,
                notes: self.prof_note.clone(),
                created: 0,
            })
            .map_err(|e| e.to_string())?;
        self.profiles = store.list_profiles();
        Ok(saved)
    }

    fn profile_menu(&mut self, ui: &mut Ui) {
        ui.set_min_width(230.0);
        ui.label("Name");
        theme::text_field(
            ui,
            egui::TextEdit::singleline(&mut self.prof_name).hint_text("For example, Cold start"),
        );
        let name = self.prof_name.trim().to_owned();
        // Names that differ only in case or punctuation share a file.
        let taken = Stage::builtin(&name).is_some()
            || !name.is_empty()
                && self
                    .mgr_store
                    .as_ref()
                    .is_some_and(|s| s.get_profile(&name).is_some());
        let free = !name.is_empty() && !taken;
        if taken {
            ui.colored_label(theme::WARN, "That name is already used.");
        }
        if ui
            .add_enabled(free, Button::new("Save as new profile"))
            .clicked()
            && self.save_profile_as(&name)
        {
            self.prof_name.clear();
            ui.close();
        }
        let Some(current) = self.profile().cloned() else {
            return;
        };
        let Some(store) = &self.mgr_store else {
            return;
        };
        if ui
            .add_enabled(free, Button::new(format!("Rename '{}'", current.name)))
            .clicked()
        {
            let renamed = LogProfile {
                name,
                ..current.clone()
            };
            let result = store.save_profile(renamed).and_then(|p| {
                store.delete_profile(&current.name)?;
                Ok(p)
            });
            match result {
                Ok(p) => {
                    self.prof_msg = format!("Renamed to '{}'", p.name);
                    self.prof_pick = Some(p.name);
                    self.prof_name.clear();
                }
                Err(e) => self.prof_msg = format!("Profile rename failed: {e}"),
            }
            self.profiles = store.list_profiles();
            ui.close();
            return;
        }
        ui.separator();
        let id = format!("profile:{}", current.name);
        let label = format!("Delete '{}'", current.name);
        if theme::confirm_delete(ui, &mut self.mgr_confirm, &id, &label) {
            self.prof_msg = match store.delete_profile(&current.name) {
                Ok(()) => format!("Deleted '{}'", current.name),
                Err(e) => format!("Profile delete failed: {e}"),
            };
            self.prof_pick = None;
            ui.close();
        }
    }

    /// AI request and notes, on the Setup view.
    pub(super) fn profile_setup(&mut self, ui: &mut Ui) {
        ui.strong("Build a profile with AI");
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 80.0).clamp(80.0, 420.0);
            theme::text_field(
                ui,
                egui::TextEdit::singleline(&mut self.ai_task)
                    .desired_width(width)
                    .hint_text("What do you want to log?"),
            );
            if ui
                .button("Ask AI")
                .on_hover_text("Writes the request into the AI pane for you to send")
                .clicked()
            {
                self.ask_for_profile();
            }
        });
        ui.add_space(12.0);
        ui.strong("Profile notes");
        let width = ui.available_width().min(520.0);
        theme::text_field(
            ui,
            egui::TextEdit::multiline(&mut self.prof_note)
                .desired_rows(3)
                .desired_width(width)
                .hint_text("What this profile is for"),
        );
        ui.weak("Saved with the profile.");
    }

    fn ask_for_profile(&mut self) {
        let task = match self.ai_task.trim() {
            "" => "general drive-quality logging",
            task => task,
        };
        self.assist.explanation = None;
        self.chat_input = format!(
            "Build a logging profile for this tuning task: {task}. Call \
             list_logging_params to see what this ECU supports, choose the \
             parameters that actually matter for the task (stay focused, 10-25 \
             params), save_logging_profile with a short descriptive name, then \
             apply_logging_profile."
        );
        self.set_ai_open(true);
        self.prof_msg = "Request written into the AI pane. Press Send there.".into();
    }
}

#[cfg(test)]
impl RtApp {
    pub(crate) fn use_test_store(&mut self, store: rt_core::tunestore::Store) {
        self.mgr_store = Some(store);
    }

    pub(crate) fn save_profile_for_test(&mut self, name: &str) -> bool {
        self.save_profile_as(name)
    }

    pub(crate) fn load_profile_for_test(&mut self, name: &str) {
        self.prof_pick = Some(name.to_owned());
        self.load_profile();
    }
}

fn loaded_text(v: &Value) -> String {
    let mut text = format!(
        "Loaded '{}' ({} channels)",
        v["profile"].as_str().unwrap_or_default(),
        v["enabled"]
    );
    let missing = v["unknown_to_current_ecu"].as_array().map_or(0, Vec::len);
    if v["push"].as_u64().unwrap_or_default() > 0 {
        text.push_str(&format!(
            " · {} at 100 Hz · {} at 20 Hz",
            v["push_100_hz"], v["push_20_hz"]
        ));
    }
    if missing > 0 {
        text.push_str(&format!(". {missing} not available on this ECU"));
        if let Some(items) = v["unknown_to_current_ecu"].as_array() {
            let names = items
                .iter()
                .filter_map(Value::as_str)
                .take(3)
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(" ({names}{})", if missing > 3 { "…" } else { "" }));
        }
    }
    if let Some(n @ 1..) = v["push_slowed_to_20_hz"].as_u64() {
        text.push_str(&format!(
            ". Slowed to 20 Hz, over this ECU's 100 Hz limit: {n}"
        ));
    }
    if let Some(n @ 1..) = v["push_polled_instead"].as_u64() {
        text.push_str(&format!(". Push channels polled instead: {n}"));
    }
    text
}
