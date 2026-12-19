use super::{RtApp, Ui, json, registry, theme};
use rt_comms::wideband::{Config, Protocol};
use rt_comms::wideband_analysis::{FIELDS, Input, Primary, Setup, Target};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Panel {
    epoch: Option<u64>,
    config: Config,
    ports: Vec<String>,
    note: String,
    setup: Setup,
    scenario: usize,
}

const CASES: [&str; 10] = [
    "fixed",
    "sweep",
    "step",
    "warmup",
    "calibration",
    "fault",
    "dropout",
    "corrupt",
    "disagreement",
    "delayed",
];

/// A `configure_wideband` operation the user clicked.
type Clicked = Option<&'static str>;

impl Panel {
    fn new(status: &Value, epoch: Option<u64>) -> Self {
        Self {
            epoch,
            config: serde_json::from_value(status["saved"].clone()).unwrap_or_default(),
            setup: serde_json::from_value(status["saved_analysis"].clone()).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// Controller type, serial port and AFR scale, while no controller is
    /// connected.
    fn connection_form(&mut self, ui: &mut Ui, status: &Value, recording: bool) -> Clicked {
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("wideband_type")
                .selected_text(self.config.protocol.label())
                .show_ui(ui, |ui| {
                    for p in Protocol::ALL {
                        ui.selectable_value(&mut self.config.protocol, p, p.label());
                    }
                });
            if ui.button("Scan ports").clicked() {
                match rt_comms::wideband::ports() {
                    Ok(ports) => {
                        self.note = if ports.is_empty() {
                            "No serial ports found".into()
                        } else {
                            String::new()
                        };
                        self.ports = ports
                    }
                    Err(e) => self.note = e,
                }
            }
            egui::ComboBox::from_id_salt("wideband_port")
                .selected_text(if self.config.port.is_empty() {
                    "Select port"
                } else {
                    &self.config.port
                })
                .show_ui(ui, |ui| {
                    for port in &self.ports {
                        ui.selectable_value(&mut self.config.port, port.clone(), port);
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Stoich AFR");
            ui.add(
                egui::DragValue::new(&mut self.config.stoich)
                    .speed(0.01)
                    .range(5.0..=22.0)
                    .fixed_decimals(2),
            );
            let ready = self.config.validate().is_ok();
            let vehicle = status["vehicle_selected"] == true;
            if ui
                .add_enabled(ready && vehicle, egui::Button::new("Save for vehicle"))
                .clicked()
            {
                clicked = Some("save");
            }
            if ui
                .add_enabled(ready && !recording, egui::Button::new("Connect wideband"))
                .clicked()
            {
                clicked = Some("start");
            }
        });
        ui.small(
            "Select the controller’s serial output, not the ECU adapter. Match its AFR scale; \
             lambda is independent of fuel type.",
        );
        if status["vehicle_selected"] != true {
            ui.small("Open a saved vehicle to keep these settings.");
        }
        clicked
    }

    /// Which sensor to analyze and what to compare it with.
    fn analysis_controls(&mut self, ui: &mut Ui, status: &Value, recording: bool) -> Clicked {
        ui.separator();
        source_row(ui, &mut self.setup);
        if status["mock"] != true {
            target_controls(ui, &mut self.setup);
        }
        limits_row(ui, &mut self.setup);
        if !matches!(self.setup.input, Input::Off | Input::MerpLambda) {
            ui.collapsing("Voltage calibration · V → λ", |ui| {
                voltage_calibration(ui, &mut self.setup)
            });
        }
        if let Err(e) = self.setup.validate() {
            ui.colored_label(theme::BAD, e);
            return None;
        }
        let clicked = self.analysis_actions(ui, status, recording);
        if status["connected"] != true {
            ui.small("Connect the mock adapter for simulation, then press Start for logging.");
        }
        clicked
    }

    fn analysis_actions(&mut self, ui: &mut Ui, status: &Value, recording: bool) -> Clicked {
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            let vehicle = status["vehicle_selected"] == true;
            if ui
                .add_enabled(vehicle, egui::Button::new("Save analysis"))
                .clicked()
            {
                clicked = Some("save_analysis");
            }
            if status["mock"] == true {
                egui::ComboBox::from_id_salt("wb_case")
                    .selected_text(CASES[self.scenario])
                    .show_ui(ui, |ui| {
                        for (i, label) in CASES.iter().enumerate() {
                            ui.selectable_value(&mut self.scenario, i, *label);
                        }
                    });
                let idle = !recording && status["active"].is_null();
                if ui
                    .add_enabled(idle, egui::Button::new("Simulate wideband"))
                    .clicked()
                {
                    clicked = Some("simulate");
                }
            } else {
                let ready = !recording && status["connected"] == true;
                if ui
                    .add_enabled(ready, egui::Button::new("Start analysis"))
                    .clicked()
                {
                    clicked = Some("analyze");
                }
            }
        });
        clicked
    }
}

fn source_row(ui: &mut Ui, c: &mut Setup) {
    ui.horizontal_wrapped(|ui| {
        ui.strong("Analysis");
        ui.selectable_value(&mut c.primary, Primary::Serial, "Serial primary");
        ui.selectable_value(&mut c.primary, Primary::Ecu, "ECU primary");
        let inputs = [
            (Input::Off, "No ECU input"),
            (Input::Left, "TGV left"),
            (Input::Right, "TGV right"),
            (Input::MerpLeft, "MerpMod TGV left"),
            (Input::MerpRight, "MerpMod TGV right"),
            (Input::MerpLambda, "MerpMod lambda"),
        ];
        egui::ComboBox::from_id_salt("wb_source")
            .selected_text(inputs.iter().find(|p| p.0 == c.input).unwrap().1)
            .show_ui(ui, |ui| {
                for (id, name) in inputs {
                    ui.selectable_value(&mut c.input, id, name);
                }
            });
    });
}

fn target_controls(ui: &mut Ui, c: &mut Setup) {
    ui.small(
        "Enable the matching source and target in Logger. No automatic polling. Check TGV \
         assignments for blending, switching and fuel pressure before use.",
    );
    let mut enabled = c.target == Target::ClosedLoop;
    if ui
        .checkbox(
            &mut enabled,
            "Compare with Closed Loop Fueling Target (4-byte)* · closed loop only",
        )
        .changed()
    {
        c.target = if enabled {
            Target::ClosedLoop
        } else {
            Target::Off
        };
    }
}

fn limits_row(ui: &mut Ui, c: &mut Setup) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Target lookback");
        ui.add(
            egui::DragValue::new(&mut c.delay_ms)
                .range(0..=2000)
                .suffix(" ms"),
        );
        ui.label("Disagreement");
        ui.add(
            egui::DragValue::new(&mut c.tolerance)
                .speed(0.001)
                .range(0.001..=1.)
                .suffix(" λ"),
        );
        ui.label("AFR scale");
        ui.add(
            egui::DragValue::new(&mut c.stoich)
                .speed(0.01)
                .range(5.0..=22.),
        );
    });
}

/// Presets, offset and the volts-to-lambda points.
fn voltage_calibration(ui: &mut Ui, c: &mut Setup) {
    ui.horizontal_wrapped(|ui| {
        if ui.button("LC-1 output 2").clicked() {
            c.points = Setup::lc1();
        }
        if ui.button("AEM X-Series").clicked() {
            c.points = Setup::aem();
        }
        ui.label("Add offset");
        ui.add(
            egui::DragValue::new(&mut c.offset)
                .speed(0.001)
                .range(-1.0..=1.)
                .suffix(" V"),
        );
    });
    egui::ScrollArea::vertical()
        .max_height(110.)
        .show(ui, |ui| {
            let mut remove = None;
            let mut insert = None;
            let n = c.points.len();
            for (i, p) in c.points.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut p[0])
                            .speed(0.001)
                            .range(0.0..=5.)
                            .suffix(" V"),
                    );
                    ui.add(
                        egui::DragValue::new(&mut p[1])
                            .speed(0.001)
                            .range(0.5..=2.)
                            .suffix(" λ"),
                    );
                    if n < 16 && i + 1 < n && ui.small_button("+ point").clicked() {
                        insert = Some(i);
                    }
                    if n > 2 && ui.small_button("Remove").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = insert {
                c.points.insert(
                    i + 1,
                    std::array::from_fn(|k| (c.points[i][k] + c.points[i + 1][k]) / 2.),
                );
            }
            if let Some(i) = remove {
                c.points.remove(i);
            }
        });
}

/// The section title, with the current reading.
fn header(status: &Value) -> String {
    let mut header = format!(
        "External wideband · {}",
        status["state"].as_str().unwrap_or("off")
    );
    if let (Some(l), Some(a), Some(t)) = (
        status["lambda"].as_f64(),
        status["afr"].as_f64(),
        status["age_ms"].as_f64(),
    ) {
        header.push_str(&format!("   λ {l:.3}   {a:.2} AFR   {t:.0} ms"));
    }
    if status["simulated"] == true {
        header.push_str(" · SIMULATED");
    } else if !status["analysis"].is_null() {
        header.push_str(" · ECU analysis");
    }
    header
}

/// What the open ROM uses the TGV inputs for.
fn rom_assignments(ui: &mut Ui, assignments: &Value) {
    if assignments.is_null() {
        ui.small("TGV assignments unavailable — open a matching A2TBAM16 ROM to inspect them.");
        return;
    }
    ui.small(format!(
        "Open ROM only · TGV left {} · right {} · WB mode {}",
        assignments["left"], assignments["right"], assignments["mode"]
    ));
    if assignments["conflict"] == true {
        ui.colored_label(theme::BAD, "Multiple firmware functions share a TGV input");
    }
    if assignments["mode"] == 0 || assignments["flat_scaling"] == true {
        ui.colored_label(
            theme::WARN,
            "Open ROM: wideband disabled or scaling flat. Use TGV volts, not the calculated field.",
        );
    }
}

/// The connected controller: link health and packet counts.
fn controller_status(ui: &mut Ui, status: &Value, recording: bool) -> Clicked {
    let mut clicked = None;
    let health = &status["health"];
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "Link: {} · Sensor: {}",
            health["link"].as_str().unwrap_or("—"),
            health["sensor"].as_str().unwrap_or("—")
        ));
        if let Some(v) = health["hz"].as_f64() {
            ui.label(format!("{v:.1} packets/s"));
        }
        if let Some(v) = health["age_ms"].as_f64() {
            ui.label(format!("Last packet {v:.0} ms ago"));
        }
        if !health["code"].is_null() {
            ui.colored_label(theme::BAD, format!("Code {}", health["code"]));
        }
    });
    ui.horizontal_wrapped(|ui| {
        if let Ok(c) = serde_json::from_value::<Config>(status["active"].clone()) {
            ui.label(format!(
                "{} · {} · stoich {:.2}",
                c.port,
                c.protocol.label(),
                c.stoich
            ));
        }
        ui.label(format!(
            "{} valid · {} rejected",
            status["valid"], status["rejected"]
        ));
        if ui
            .add_enabled(!recording, egui::Button::new("Disconnect wideband"))
            .clicked()
        {
            clicked = Some("stop");
        }
    });
    if let Some(e) = status["error"].as_str() {
        ui.colored_label(theme::BAD, e);
    }
    ui.small(
        "External lambda, AFR and age are included automatically with ECU samples. Readings \
         expire after 500 ms.",
    );
    clicked
}

/// The running analysis: its latest results and what is wrong with them.
fn analysis_status(ui: &mut Ui, status: &Value, recording: bool) -> Clicked {
    // a connected controller has its own Disconnect button
    let clicked = status["active"].is_null()
        && ui
            .add_enabled(!recording, egui::Button::new("Stop analysis"))
            .clicked();
    if status["simulated"] == true {
        ui.label(format!(
            "SIMULATED · {} · not sensor data",
            status["scenario"]
        ));
    }
    let derived = &status["derived"];
    ui.horizontal_wrapped(|ui| {
        for (name, unit) in FIELDS {
            if let Some(v) = derived[name].as_f64() {
                ui.label(format!("{name} {v:.3} {unit}"));
            }
        }
    });
    if derived["WB Disagreement"] == 1.0 {
        ui.colored_label(theme::BAD, "Serial and ECU readings disagree");
    }
    if derived["WB Measured"].is_null() {
        ui.small(
            "No valid primary sample. Start logging and check source selection and sensor status.",
        );
    }
    clicked.then_some("stop")
}

impl RtApp {
    pub(super) fn wideband_controls(&mut self, ui: &mut Ui) {
        let s = &self.session;
        let status = s.wideband_status();
        let epoch = status["vehicle_epoch"].as_u64();
        let panel = &mut self.wideband;
        if panel.epoch != epoch {
            *panel = Panel::new(&status, epoch);
        }
        let active = !status["active"].is_null();
        let analyzing = !status["analysis"].is_null();
        let recording = s.recording();
        if active || analyzing {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        egui::CollapsingHeader::new(header(&status))
            .id_salt("external_wideband")
            .show(ui, |ui| {
                rom_assignments(ui, &status["open_rom_assignments"]);
                let connection = if active {
                    controller_status(ui, &status, recording)
                } else {
                    panel.connection_form(ui, &status, recording)
                };
                let analysis = if analyzing {
                    analysis_status(ui, &status, recording)
                } else {
                    panel.analysis_controls(ui, &status, recording)
                };
                if recording {
                    ui.small("Stop recording to change the input.");
                }
                if let Some(op) = analysis.or(connection) {
                    let args = json!({
                        "vehicle_epoch": epoch,
                        "connection_epoch": status["connection_epoch"],
                        "operation": op,
                        "config": panel.config,
                        "analysis": panel.setup,
                        "scenario": CASES[panel.scenario],
                    });
                    panel.note = match registry::call(s, "configure_wideband", &args, "ui") {
                        Ok(_) if op.starts_with("save") => "Saved for this vehicle".into(),
                        Ok(_) => String::new(),
                        Err(e) => e,
                    };
                }
                if let Some(e) = status["settings_error"].as_str() {
                    ui.colored_label(theme::BAD, e);
                }
                if !panel.note.is_empty() {
                    ui.label(&panel.note);
                }
            });
    }
}
