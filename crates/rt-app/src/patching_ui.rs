// Derived from SharpTune (GPL v3 or later). See THIRD_PARTY.md.

//! Patching tab: apply or remove a MerpMod patch, and remember which
//! definitions builds use. Builds themselves only run from the command line.

use std::path::{Path, PathBuf};

use egui::{RichText, Ui};
use rt_core::patching::defs::{self, Settings};
use rt_core::patching::patch::{Mod, State};
use serde_json::{Value, json};

use super::{RtApp, theme};

const ROM: &[&str] = &["bin"];
const PATCH: &[&str] = &["patch", "mot"];

/// What came of an action, good or bad.
type Report = Result<String, String>;

/// The chosen patch and what it means for the chosen ROM.
struct Checked {
    patch: Mod,
    rom: Option<(Vec<u8>, State)>,
}

#[derive(Default)]
pub(super) struct PatchingPanel {
    /// Settings are read when the tab opens for the first time.
    ready: bool,
    pub(super) settings: Settings,
    root_text: String,
    logger_bases: Vec<String>,
    ecu_bases: Vec<String>,
    settings_note: String,

    patch_path: String,
    rom_path: String,
    checked: Option<Result<Checked, String>>,

    report: Option<Report>,
}

/// The name in front of a field. All fields start at the same place.
fn row_label(ui: &mut Ui, text: &str) {
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    ui.allocate_ui_with_layout(egui::vec2(130.0, 20.0), layout, |ui| {
        ui.set_min_width(130.0);
        ui.label(text);
    });
}

/// A path field with a button to pick a file. True when the path changed.
fn path_row(
    ui: &mut Ui,
    label: &str,
    path: &mut String,
    pick: impl Fn() -> Option<PathBuf>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        row_label(ui, label);
        let width = (ui.available_width() - 90.0).clamp(120.0, 640.0);
        let edit = egui::TextEdit::singleline(path).desired_width(width);
        changed = theme::text_field(ui, edit).changed();
        if ui.button("Browse…").clicked()
            && let Some(picked) = pick()
        {
            *path = picked.display().to_string();
            changed = true;
        }
    });
    changed
}

fn pick_file(name: &str, extensions: &[&str]) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .add_filter(name, extensions)
        .pick_file()
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path.trim()).map_err(|e| format!("Cannot read {}: {e}", path.trim()))
}

fn check(patch_path: &str, rom: &str) -> Result<Checked, String> {
    let patch = Mod::load(Path::new(patch_path.trim()))?;
    // For the patch catalog, when an ECU with this ROM is connected.
    if let Err(e) = rt_core::rom_hooks::learn(&patch) {
        log::warn!("{e}");
    }
    let folder = Path::new(patch_path.trim())
        .parent()
        .unwrap_or(Path::new(""));
    if let Err(e) = rt_core::push_catalogs::learn(folder, &patch.initial_cal_id) {
        log::warn!("{e}");
    }
    let rom = (!rom.trim().is_empty()).then(|| read(rom)).transpose()?;
    let rom = rom.map(|rom| {
        let state = patch.state(&rom);
        (rom, state)
    });
    Ok(Checked { patch, rom })
}

impl PatchingPanel {
    pub(super) fn load(&mut self, config: Option<&Value>) {
        self.ready = true;
        self.settings = crate::patch_cli::saved_settings(config);
        let root = self.settings.root.as_ref();
        self.root_text = root.map(|r| r.display().to_string()).unwrap_or_default();
        self.list_bases();
    }

    fn list_bases(&mut self) {
        let root = self.settings.root.as_deref().filter(|r| defs::is_root(r));
        self.logger_bases = root.map(defs::logger_bases).unwrap_or_default();
        self.ecu_bases = root.map(defs::ecu_bases).unwrap_or_default();
    }

    /// Use the typed folder, or the definitions folder around it. Text that
    /// is not finished yet changes nothing.
    fn set_root(&mut self) {
        let typed = self.root_text.trim();
        let root = defs::find_root(Path::new(typed));
        if typed.is_empty() || root.is_some() {
            self.settings.root = root.filter(|_| !typed.is_empty());
            self.list_bases();
        }
    }

    fn recheck(&mut self) {
        let has_patch = !self.patch_path.trim().is_empty();
        self.checked = has_patch.then(|| check(&self.patch_path, &self.rom_path));
    }

    fn settings_ui(&mut self, ui: &mut Ui, config: Option<&Path>) {
        ui.heading("Definitions for builds");
        ui.label(
            "Builds that run from a script use these. A build stops with an error instead of \
             asking when one is missing.",
        );
        let before = self.settings.clone();
        let pick = || rfd::FileDialog::new().pick_folder();
        if path_row(ui, "Definitions folder", &mut self.root_text, pick) {
            self.set_root();
        }
        let valid = defs::find_root(Path::new(self.root_text.trim())).is_some();
        if self.root_text.trim().is_empty() || !valid {
            let hint = "Choose the SubaruDefs folder that contains ECUFlash and RomRaider.";
            ui.colored_label(theme::WARN, hint);
        }
        let rows = [
            (
                "Logger base",
                &self.logger_bases,
                &mut self.settings.logger_base,
            ),
            ("ECU base", &self.ecu_bases, &mut self.settings.ecu_base),
        ];
        for (label, names, chosen) in rows {
            ui.horizontal(|ui| {
                row_label(ui, label);
                let text = match (&chosen, names.as_slice()) {
                    (Some(name), _) => name.clone(),
                    (None, [only]) => format!("{only} (the only one)"),
                    (None, _) => "Choose a file".into(),
                };
                egui::ComboBox::from_id_salt(label)
                    .width(320.0)
                    .selected_text(text)
                    .show_ui(ui, |ui| {
                        for name in names {
                            ui.selectable_value(chosen, Some(name.clone()), name);
                        }
                    });
            });
        }
        if self.settings != before {
            self.settings_note = match config.map(|c| save(c, &self.settings)) {
                Some(Err(e)) => format!("Could not remember this: {e}"),
                _ => String::new(),
            };
        }
        if !self.settings_note.is_empty() {
            ui.colored_label(theme::BAD, &self.settings_note);
        }
    }

    fn patch_ui(&mut self, ui: &mut Ui) {
        ui.heading("Apply or remove a patch");
        let pick = || pick_file("Patch", PATCH);
        let mut changed = path_row(ui, "Patch file", &mut self.patch_path, pick);
        changed |= path_row(ui, "ROM file", &mut self.rom_path, || {
            pick_file("ROM image", ROM)
        });
        let again = egui::Button::new("Check again");
        if ui.add_enabled(self.checked.is_some(), again).clicked() || changed {
            self.recheck();
        }
        let mut report = None;
        match &self.checked {
            None => {}
            Some(Err(e)) => {
                ui.colored_label(theme::BAD, e);
            }
            Some(Ok(checked)) => {
                ui.monospace(checked.patch.summary());
                if checked.patch.experimental() {
                    let text = "Experimental build. Keep the original ROM and a way to recover the ECU before you flash it.";
                    ui.colored_label(theme::WARN, text);
                }
                if let Some((rom, state)) = &checked.rom {
                    report = rom_ui(ui, &checked.patch, rom, state);
                }
            }
        }
        if report.is_some() {
            self.report = report;
        }
    }
}

/// State of the ROM and the one action that fits it.
fn rom_ui(ui: &mut Ui, patch: &Mod, rom: &[u8], state: &State) -> Option<Report> {
    let (color, text, button) = match state {
        State::Applicable => (
            theme::GOOD,
            "This patch fits the ROM.".to_owned(),
            Some("Apply and save as…"),
        ),
        State::Applied => (
            theme::GOOD,
            "The ROM contains this patch.".to_owned(),
            Some("Remove and save as…"),
        ),
        State::Incompatible(why) => (
            theme::BAD,
            format!(
                "This patch does not fit the ROM.\n{}",
                why.iter().take(8).cloned().collect::<Vec<_>>().join("\n")
            ),
            None,
        ),
    };
    ui.label(RichText::new(text).color(color));
    let button = button?;
    if !ui.add(theme::primary_button(button)).clicked() {
        return None;
    }
    let applying = *state == State::Applicable;
    let result = if applying {
        patch.apply(rom)
    } else {
        patch.remove(rom)
    };
    let name = if applying {
        &patch.ident
    } else {
        &patch.initial_cal_id
    };
    let result = match result {
        Ok(bytes) => {
            let path = rfd::FileDialog::new()
                .add_filter("ROM image", ROM)
                .set_file_name(format!("{name}.bin"))
                .save_file()?;
            rt_core::fsutil::write_atomic(&path, &bytes)
                .map(|()| format!("Saved {}", path.display()))
                .map_err(|e| format!("Cannot write {}: {e}", path.display()))
        }
        Err(e) => Err(e),
    };
    Some(result)
}

fn save(config: &Path, settings: &Settings) -> std::io::Result<()> {
    let root = settings.root.as_ref().map(|r| r.display().to_string());
    let values = [
        ("defs_root", root.as_ref()),
        ("logger_base", settings.logger_base.as_ref()),
        ("ecu_base", settings.ecu_base.as_ref()),
    ];
    for (key, value) in values {
        super::editor_ui::save_setting(config, "patching", key, value.map(|v| json!(v)))?;
    }
    Ok(())
}

impl RtApp {
    pub(super) fn patching_tab(&mut self, ui: &mut Ui) {
        let config = self.config_path.as_deref();
        let panel = &mut self.patching;
        if !panel.ready {
            let saved = config.and_then(|c| std::fs::read(c).ok());
            let saved = saved.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            panel.load(saved.as_ref());
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                panel.patch_ui(ui);
                match &panel.report {
                    Some(Ok(text)) => {
                        ui.colored_label(theme::GOOD, text);
                        ui.label(
                            "The checksum in this file is not corrected. RLiveTuner corrects it \
                             when it writes the ROM to the ECU. Other flash tools must do it \
                             themselves.",
                        );
                    }
                    Some(Err(text)) => {
                        ui.colored_label(theme::BAD, text);
                    }
                    None => {}
                }
                ui.add_space(8.0);
                ui.separator();
                panel.settings_ui(ui, config);
                ui.add_space(8.0);
                ui.separator();
                ui.heading("Command for build scripts");
                let exe = std::env::current_exe().unwrap_or_else(|_| "rt-app.exe".into());
                let text = format!("\"{}\" rommod hewbuild PATCH ROM CONFIG", exe.display());
                ui.add(egui::Label::new(RichText::new(&text).monospace()).wrap());
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(text);
                }
                ui.label("Run it with --help for all commands.");
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(app: &mut RtApp, ctx: &egui::Context) -> String {
        let mut text = String::new();
        // The first frame only measures.
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1360.0, 1400.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.draw_frame(ui));
            out.textures_delta.clear();
            text.clear();
            for shape in &out.shapes {
                if let egui::Shape::Text(t) = &shape.shape {
                    text.push_str(t.galley.text());
                    text.push('\n');
                }
            }
        }
        text
    }

    #[test]
    fn tab_remembers_definitions_for_builds() {
        let dir = std::env::temp_dir().join(format!("rt-patching-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("SubaruDefs");
        for folder in [
            "ECUFlash/subaru standard",
            "RomRaider/logger",
            "RomRaider/ecu/standard",
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in ["logger/a.xml", "logger/b.xml", "ecu/standard/only.xml"] {
            std::fs::write(root.join("RomRaider").join(file), "<x/>").unwrap();
        }
        let config = dir.join("config.json");
        let editor = root.join("ECUFlash/subaru standard");
        let text = json!({"editor": {"defs_path": editor}, "other": 1}).to_string();
        std::fs::write(&config, text).unwrap();

        let session = crate::session::Session::start(30, None);
        let mut app = RtApp::new(session, "mock", "patching", "");
        app.config_path = Some(config.clone());
        let ctx = egui::Context::default();
        let shown = labels(&mut app, &ctx);
        for text in [
            "Patching",
            "Choose a file",
            "only.xml (the only one)",
            "Definitions for builds",
        ] {
            assert!(shown.contains(text), "{text} is not in {shown}");
        }
        // The folder comes from the definitions that the editor uses.
        assert_eq!(app.patching.settings.root.as_deref(), Some(root.as_path()));

        app.patching.settings.logger_base = Some("b.xml".into());
        save(&config, &app.patching.settings).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(saved["other"], 1);
        assert_eq!(
            crate::patch_cli::saved_settings(Some(&saved)),
            app.patching.settings
        );
        assert!(app.patching.settings.resolve().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
