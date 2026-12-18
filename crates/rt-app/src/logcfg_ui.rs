//! OpenPort 2.0 standalone SD logcfg.txt generator tab.

use std::sync::Arc;

use egui::Ui;

use rt_core::logcfg::{
    LogCfgOptions, LogCfgParamSelection, LogCfgProtocol, LogCfgTrigger, OP2_MAX_PARAMS,
    generate_logcfg, parse_romraider_profile_xml,
};
use rt_core::loggerdef::LoggerDef;

use super::RtApp;
use crate::theme;

/// UI state for the OpenPort 2.0 standalone SD-card `logcfg.txt` generator tab.
pub(super) struct LogCfgState {
    pub(super) def: Option<Arc<LoggerDef>>,
    pub(super) def_path: String,
    pub(super) ecu_ids: Vec<String>,
    pub(super) ecu_id: String,
    pub(super) protocol: LogCfgProtocol,
    pub(super) trigger: LogCfgTrigger,
    pub(super) zero_sample_count: bool,
    pub(super) zero_time_count: bool,
    pub(super) debug_noout: bool,
    pub(super) filter: String,
    pub(super) show_switches: bool,
    pub(super) show_calc: bool,
    /// selected parameter/switch ID -> (chosen_units, sampgroup)
    pub(super) selected: std::collections::BTreeMap<String, (Option<String>, u8)>,
    pub(super) note: String,
}

impl LogCfgState {
    pub(super) fn new(def: Option<Arc<LoggerDef>>, ecu_id: String) -> Self {
        let ecu_ids = def.as_ref().map(|d| d.ecu_ids()).unwrap_or_default();
        let note = match def.as_ref() {
            Some(d) => format!(
                "loaded logger defs{} ({} params, {} switches, {} ECUs)",
                if d.version.is_empty() {
                    String::new()
                } else {
                    format!(" v{}", d.version)
                },
                d.params.len(),
                d.switches.len(),
                ecu_ids.len()
            ),
            None => "no logger defs loaded — browse for a RomRaider logger_*.xml file".into(),
        };
        Self {
            def,
            def_path: String::new(),
            ecu_ids,
            ecu_id,
            protocol: LogCfgProtocol::SsmCan,
            trigger: LogCfgTrigger::Defogger,
            zero_sample_count: true,
            zero_time_count: true,
            debug_noout: false,
            filter: String::new(),
            show_switches: true,
            show_calc: true,
            selected: std::collections::BTreeMap::new(),
            note,
        }
    }

    pub(super) fn options(&self) -> LogCfgOptions {
        LogCfgOptions {
            ecu_id: self.ecu_id.clone(),
            protocol: self.protocol,
            trigger: self.trigger,
            zero_sample_count: self.zero_sample_count,
            zero_time_count: self.zero_time_count,
            debug_noout: self.debug_noout,
            selected: self
                .selected
                .iter()
                .map(|(id, (units, sampgroup))| LogCfgParamSelection {
                    id: id.clone(),
                    units: units.clone(),
                    sampgroup: *sampgroup,
                })
                .collect(),
        }
    }
}

impl RtApp {
    pub(super) fn logcfg_copy_from_logger(&mut self) {
        let Some(def) = self.logcfg.def.as_ref() else {
            self.logcfg.note = "load a logger_*.xml definition first".into();
            return;
        };
        let cols = self.session.column_list();
        let snap = self.session.worker.latest.load_full();
        let enabled_names: std::collections::HashSet<String> = cols
            .iter()
            .enumerate()
            .filter(|(i, _)| snap.enabled.get(*i).copied().unwrap_or(false))
            .map(|(_, (n, _))| n.to_ascii_lowercase())
            .collect();
        if enabled_names.is_empty() {
            self.logcfg.note = "no parameters currently enabled on the Logger tab".into();
            return;
        }
        let ecu = self.logcfg.ecu_id.trim().to_ascii_lowercase();
        let mut added = 0usize;
        for p in &def.params {
            if p.depends {
                continue;
            }
            if !p.ecu_addresses.is_empty()
                && !p
                    .ecu_addresses
                    .iter()
                    .any(|b| b.ecu_ids.iter().any(|i| i == &ecu))
            {
                continue;
            }
            let pname = p.name.to_ascii_lowercase();
            let pname_id = format!("{} ({})", p.name, p.id).to_ascii_lowercase();
            if enabled_names.contains(&pname) || enabled_names.contains(&pname_id) {
                self.logcfg.selected.entry(p.id.clone()).or_insert_with(|| {
                    added += 1;
                    (p.conversions.first().map(|c| c.units.clone()), 0)
                });
            }
        }
        self.logcfg.note = format!(
            "copied {added} parameter(s) from Logger selection ({} total selected)",
            self.logcfg.selected.len()
        );
    }

    #[doc(hidden)]
    pub fn logcfg_preview_text(&self) -> String {
        let Some(def) = self.logcfg.def.as_ref() else {
            return String::new();
        };
        generate_logcfg(def, &self.logcfg.options()).text
    }

    pub(super) fn logcfg_tab(&mut self, ui: &mut Ui) {
        // ---- Row 1: Logger definition XML ----
        ui.horizontal(|ui| {
            ui.label("Logger defs:");
            let w = (ui.available_width() - 160.0).max(120.0);
            ui.add_sized(
                [w, 20.0],
                egui::TextEdit::singleline(&mut self.logcfg.def_path)
                    .hint_text("auto-loaded from session (or browse for logger_*.xml)"),
            );
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("RomRaider Logger Defs", &["xml"])
                    .set_title("Open RomRaider logger definition XML")
                    .pick_file()
                {
                    match LoggerDef::load(&p) {
                        Ok(d) => {
                            let arc = Arc::new(d);
                            let ecu_ids = arc.ecu_ids();
                            self.logcfg.def_path = p.display().to_string();
                            self.logcfg.note = format!(
                                "loaded {} ({} params, {} switches, {} ECUs)",
                                p.file_name().and_then(|s| s.to_str()).unwrap_or("defs"),
                                arc.params.len(),
                                arc.switches.len(),
                                ecu_ids.len()
                            );
                            self.logcfg.ecu_ids = ecu_ids;
                            self.logcfg.def = Some(arc);
                        }
                        Err(e) => {
                            self.logcfg.note = format!("failed to load logger defs: {e}");
                        }
                    }
                }
            }
        });

        // ---- Row 2: ECU ID, Protocol, Trigger ----
        ui.horizontal_wrapped(|ui| {
            ui.label("ECU ID:");
            ui.add_sized(
                [120.0, 20.0],
                egui::TextEdit::singleline(&mut self.logcfg.ecu_id).hint_text("e.g. 52125A5007"),
            );
            if !self.logcfg.ecu_ids.is_empty() {
                egui::ComboBox::from_id_salt("logcfg_ecu_pick")
                    .selected_text(if self.logcfg.ecu_id.is_empty() {
                        "Pick ECU…"
                    } else {
                        self.logcfg.ecu_id.as_str()
                    })
                    .width(130.0)
                    .show_ui(ui, |ui| {
                        for id in &self.logcfg.ecu_ids {
                            ui.selectable_value(&mut self.logcfg.ecu_id, id.clone(), id);
                        }
                    });
            }
            let live_ecu = self.session.worker.status.load().ecu_id.clone();
            if !live_ecu.is_empty()
                && ui
                    .button(format!("Use ECU {live_ecu}"))
                    .on_hover_text("fill ECU ID from the connected ECU")
                    .clicked()
            {
                self.logcfg.ecu_id = live_ecu;
            }
            ui.separator();
            ui.label("Protocol:");
            ui.radio_value(
                &mut self.logcfg.protocol,
                LogCfgProtocol::SsmCan,
                "CAN (ssmcan)",
            );
            ui.radio_value(
                &mut self.logcfg.protocol,
                LogCfgProtocol::SsmK,
                "K-Line (ssmk)",
            );
            ui.separator();
            ui.label("Trigger:");
            egui::ComboBox::from_id_salt("logcfg_trigger")
                .selected_text(match self.logcfg.trigger {
                    LogCfgTrigger::Defogger => "Defogger Switch",
                    LogCfgTrigger::EngineRunning => "Engine Running (RPM > 0)",
                    LogCfgTrigger::AlwaysOn => "Always On",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::Defogger,
                        "Defogger Switch",
                    );
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::EngineRunning,
                        "Engine Running (RPM > 0)",
                    );
                    ui.selectable_value(
                        &mut self.logcfg.trigger,
                        LogCfgTrigger::AlwaysOn,
                        "Always On",
                    );
                });
        });

        // ---- Row 3: OpenPort 2.0 options + actions ----
        let generated = self
            .logcfg
            .def
            .as_ref()
            .map(|d| generate_logcfg(d, &self.logcfg.options()));

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.logcfg.zero_sample_count, "zerosamplecount = 1");
            ui.checkbox(&mut self.logcfg.zero_time_count, "zerotimecount = 1");
            ui.checkbox(&mut self.logcfg.debug_noout, "debug = noout")
                .on_hover_text("suppress logcfg.out on SD card for faster OpenPort startup");
            ui.separator();
            if ui
                .button("Copy from Logger")
                .on_hover_text("add every parameter currently ticked on the Logger tab")
                .clicked()
            {
                self.logcfg_copy_from_logger();
            }
            if ui
                .button("Import profile.xml…")
                .on_hover_text("import selected parameters from a RomRaider Logger profile XML")
                .clicked()
            {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("RomRaider Profile", &["xml"])
                    .set_title("Import RomRaider Logger profile.xml")
                    .pick_file()
                {
                    match std::fs::read(&p).and_then(|b| {
                        parse_romraider_profile_xml(&b).map_err(|e| {
                            std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                        })
                    }) {
                        Ok(items) => {
                            let n = items.len();
                            self.logcfg.selected.clear();
                            for it in items {
                                self.logcfg.selected.insert(it.id, (it.units, it.sampgroup));
                            }
                            self.logcfg.note = format!(
                                "imported {n} selected parameter(s) from {}",
                                p.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("profile.xml")
                            );
                        }
                        Err(e) => {
                            self.logcfg.note = format!("profile import failed: {e}");
                        }
                    }
                }
            }
            if ui.button("Clear").clicked() {
                self.logcfg.selected.clear();
                self.logcfg.note = "cleared parameter selection".into();
            }
            let has_text = generated.as_ref().is_some_and(|g| !g.text.is_empty());
            if ui
                .add_enabled(has_text, egui::Button::new("Copy text"))
                .clicked()
            {
                if let Some(g) = generated.as_ref() {
                    ui.ctx().copy_text(g.text.clone());
                    self.logcfg.note = "copied logcfg.txt to clipboard".into();
                }
            }
            if ui
                .add_enabled(has_text, egui::Button::new("Save logcfg.txt…"))
                .clicked()
            {
                if let Some(g) = generated.as_ref() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_file_name("logcfg.txt")
                        .add_filter("OpenPort LogCfg", &["txt"])
                        .set_title("Save logcfg.txt to OpenPort 2.0 microSD root")
                        .save_file()
                    {
                        match std::fs::write(&p, &g.text) {
                            Ok(_) => {
                                self.logcfg.note = format!("saved {}", p.display());
                            }
                            Err(e) => {
                                self.logcfg.note = format!("save failed: {e}");
                            }
                        }
                    }
                }
            }
        });

        // ---- Status / warnings row ----
        ui.horizontal_wrapped(|ui| {
            if let Some(g) = generated.as_ref() {
                let count_color = if g.param_count > OP2_MAX_PARAMS {
                    theme::BAD
                } else {
                    theme::ACCENT
                };
                ui.colored_label(
                    count_color,
                    format!("{} / {} params", g.param_count, OP2_MAX_PARAMS),
                );
                if !g.warnings.is_empty() {
                    ui.separator();
                    ui.colored_label(theme::WARN, g.warnings.join(" · "));
                }
            }
            if !self.logcfg.note.is_empty() {
                ui.separator();
                ui.colored_label(theme::MUTED, &self.logcfg.note);
            }
        });
        ui.separator();

        let Some(def) = self.logcfg.def.clone() else {
            ui.colored_label(
                theme::MUTED,
                "Load a RomRaider logger definition XML (e.g. logger_STD_EN_v290.xml) to configure OpenPort 2.0 standalone logging.",
            );
            return;
        };

        // ---- Left pane: selectable parameter list ----
        let ecu_lower = self.logcfg.ecu_id.trim().to_ascii_lowercase();
        let filt = self.logcfg.filter.to_ascii_lowercase();
        egui::Panel::left("logcfg_params")
            .resizable(true)
            .default_size(400.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 165.0).max(100.0);
                    ui.add_sized(
                        [w, 20.0],
                        egui::TextEdit::singleline(&mut self.logcfg.filter)
                            .hint_text("filter parameters…"),
                    );
                    ui.checkbox(&mut self.logcfg.show_calc, "calc");
                    ui.checkbox(&mut self.logcfg.show_switches, "switches");
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for p in &def.params {
                            if p.depends && !self.logcfg.show_calc {
                                continue;
                            }
                            if !p.ecu_addresses.is_empty() {
                                if ecu_lower.is_empty()
                                    || !p
                                        .ecu_addresses
                                        .iter()
                                        .any(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower))
                                {
                                    continue;
                                }
                            }
                            if !filt.is_empty()
                                && !p.name.to_ascii_lowercase().contains(&filt)
                                && !p.id.to_ascii_lowercase().contains(&filt)
                            {
                                continue;
                            }
                            let mut checked = self.logcfg.selected.contains_key(&p.id);
                            ui.horizontal(|ui| {
                                let tag = if p.depends {
                                    " [calc]"
                                } else if !p.ecu_addresses.is_empty() {
                                    " [ECU]"
                                } else {
                                    ""
                                };
                                let label = format!("{} · {}{}", p.id, p.name, tag);
                                if ui.checkbox(&mut checked, label).changed() {
                                    if checked {
                                        let default_u =
                                            p.conversions.first().map(|c| c.units.clone());
                                        self.logcfg.selected.insert(p.id.clone(), (default_u, 0));
                                    } else {
                                        self.logcfg.selected.remove(&p.id);
                                    }
                                }
                                if let Some((chosen_u, grp)) = self.logcfg.selected.get_mut(&p.id) {
                                    if p.conversions.len() > 1 {
                                        let cur_u = chosen_u
                                            .as_deref()
                                            .unwrap_or(p.unit.as_str())
                                            .to_string();
                                        egui::ComboBox::from_id_salt(("lc_u", &p.id))
                                            .selected_text(&cur_u)
                                            .width(64.0)
                                            .show_ui(ui, |ui| {
                                                for c in &p.conversions {
                                                    if ui
                                                        .selectable_label(
                                                            cur_u == c.units,
                                                            &c.units,
                                                        )
                                                        .clicked()
                                                    {
                                                        *chosen_u = Some(c.units.clone());
                                                    }
                                                }
                                            });
                                    }
                                    egui::ComboBox::from_id_salt(("lc_g", &p.id))
                                        .selected_text(if *grp == 0 {
                                            "fast".to_string()
                                        } else {
                                            format!("g{grp}")
                                        })
                                        .width(50.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(grp, 0, "fast");
                                            for g in 1..=15u8 {
                                                ui.selectable_value(grp, g, format!("g{g}"));
                                            }
                                        });
                                }
                            });
                        }

                        if self.logcfg.show_switches {
                            for sw in &def.switches {
                                if !filt.is_empty()
                                    && !sw.name.to_ascii_lowercase().contains(&filt)
                                    && !sw.id.to_ascii_lowercase().contains(&filt)
                                {
                                    continue;
                                }
                                let mut checked = self.logcfg.selected.contains_key(&sw.id);
                                let label = format!("{} · {} [switch]", sw.id, sw.name);
                                if ui.checkbox(&mut checked, label).changed() {
                                    if checked {
                                        self.logcfg.selected.insert(sw.id.clone(), (None, 0));
                                    } else {
                                        self.logcfg.selected.remove(&sw.id);
                                    }
                                }
                            }
                        }
                    });
            });

        // ---- Right pane: live logcfg.txt preview ----
        ui.heading("logcfg.txt preview");
        let mut preview = generated.map(|g| g.text).unwrap_or_default();
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_sized(
                    ui.available_size(),
                    egui::TextEdit::multiline(&mut preview)
                        .font(egui::TextStyle::Monospace)
                        .interactive(false),
                );
            });
    }
}
