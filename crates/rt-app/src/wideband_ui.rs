use super::{RtApp, Ui, json, registry, theme};
use rt_comms::wideband::{Config, Protocol};
use rt_comms::wideband_analysis::{FIELDS, Input, Primary, Setup, Target};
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
impl Panel {
    fn analysis_controls(
        &mut self,
        ui: &mut Ui,
        status: &serde_json::Value,
        recording: bool,
        op: &mut Option<&'static str>,
    ) {
        let c = &mut self.setup;
        ui.separator();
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
        if status["mock"] != true {
            ui.small("Enable the matching source and target in Logger. No automatic polling. Check TGV assignments for blending, switching and fuel pressure before use.");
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
        if !matches!(c.input, Input::Off | Input::MerpLambda) {
            ui.collapsing("Voltage calibration · V → λ", |ui| {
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
            });
        }
        if let Err(e) = c.validate() {
            ui.colored_label(theme::BAD, e);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    status["vehicle_selected"] == true,
                    egui::Button::new("Save analysis"),
                )
                .clicked()
            {
                *op = Some("save_analysis");
            }
            if status["mock"] == true {
                egui::ComboBox::from_id_salt("wb_case")
                    .selected_text(CASES[self.scenario])
                    .show_ui(ui, |ui| {
                        for (i, label) in CASES.iter().enumerate() {
                            ui.selectable_value(&mut self.scenario, i, *label);
                        }
                    });
                if ui
                    .add_enabled(
                        !recording && status["active"].is_null(),
                        egui::Button::new("Simulate wideband"),
                    )
                    .clicked()
                {
                    *op = Some("simulate");
                }
            } else if ui
                .add_enabled(
                    !recording && status["connected"] == true,
                    egui::Button::new("Start analysis"),
                )
                .clicked()
            {
                *op = Some("analyze");
            }
        });
        if status["connected"] != true {
            ui.small("Connect the mock adapter for simulation, then press Start for logging.");
        }
    }
}
impl RtApp {
    pub(super) fn wideband_controls(&mut self, ui: &mut Ui) {
        let s = &self.session;
        let status = s.wideband_status();
        let epoch = status["vehicle_epoch"].as_u64();
        let panel = &mut self.wideband;
        if panel.epoch != epoch {
            *panel = Panel {
                epoch,
                config: serde_json::from_value(status["saved"].clone()).unwrap_or_default(),
                setup: serde_json::from_value(status["saved_analysis"].clone()).unwrap_or_default(),
                ..Default::default()
            };
        }
        let active = !status["active"].is_null();
        let recording = s.recording();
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
        let analyzing = !status["analysis"].is_null();
        let assignments = &status["open_rom_assignments"];
        if status["simulated"] == true {
            header.push_str(" · SIMULATED");
        } else if analyzing {
            header.push_str(" · ECU analysis");
        }
        if active || analyzing {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        egui::CollapsingHeader::new(header).id_salt("external_wideband").show(ui,|ui|{
 let mut operation=None;
 if !assignments.is_null(){
 ui.small(format!("Open ROM only · TGV left {} · right {} · WB mode {}",assignments["left"],assignments["right"],assignments["mode"]));
 if assignments["conflict"]==true{ui.colored_label(theme::BAD,"Multiple firmware functions share a TGV input");}
 if assignments["mode"]==0 || assignments["flat_scaling"]==true{ui.colored_label(theme::WARN,"Open ROM: wideband disabled or scaling flat. Use TGV volts, not the calculated field.");}
 }else{ui.small("TGV assignments unavailable — open a matching A2TBAM16 ROM to inspect them.");}
 if active{
 let health=&status["health"];
 ui.horizontal_wrapped(|ui|{
 ui.label(format!("Link: {} · Sensor: {}",health["link"].as_str().unwrap_or("—"),health["sensor"].as_str().unwrap_or("—")));
 if let Some(v)=health["hz"].as_f64(){ui.label(format!("{v:.1} packets/s"));}
 if let Some(v)=health["age_ms"].as_f64(){ui.label(format!("Last packet {v:.0} ms ago"));}
 if !health["code"].is_null(){ui.colored_label(theme::BAD,format!("Code {}",health["code"]));}
 });}
 if active{
 ui.horizontal_wrapped(|ui|{
 if let Ok(c)=serde_json::from_value::<Config>(status["active"].clone()){ui.label(format!("{} · {} · stoich {:.2}",c.port,c.protocol.label(),c.stoich));}
 ui.label(format!("{} valid · {} rejected",status["valid"],status["rejected"]));
 if ui.add_enabled(!recording,egui::Button::new("Disconnect wideband")).clicked(){operation=Some("stop");}
 });
 if let Some(e)=status["error"].as_str(){ui.colored_label(theme::BAD,e);}
 ui.small("External lambda, AFR and age are included automatically with ECU samples. Readings expire after 500 ms.");
 }else{
 ui.horizontal_wrapped(|ui|{
 egui::ComboBox::from_id_salt("wideband_type").selected_text(panel.config.protocol.label()).show_ui(ui,|ui|{for p in Protocol::ALL{ui.selectable_value(&mut panel.config.protocol,p,p.label());}});
 if ui.button("Scan ports").clicked(){match rt_comms::wideband::ports(){Ok(ports)=>{panel.note=if ports.is_empty(){"No serial ports found".into()}else{String::new()};panel.ports=ports},Err(e)=>panel.note=e}}
 egui::ComboBox::from_id_salt("wideband_port").selected_text(if panel.config.port.is_empty(){"Select port"}else{&panel.config.port}).show_ui(ui,|ui|{for port in &panel.ports{ui.selectable_value(&mut panel.config.port,port.clone(),port);}});
 });
 ui.horizontal_wrapped(|ui|{ui.label("Stoich AFR");ui.add(egui::DragValue::new(&mut panel.config.stoich).speed(0.01).range(5.0..=22.0).fixed_decimals(2));
 let ready=panel.config.validate().is_ok();
 if ui.add_enabled(ready&&status["vehicle_selected"]==true,egui::Button::new("Save for vehicle")).clicked(){operation=Some("save");}
 if ui.add_enabled(ready&&!recording,egui::Button::new("Connect wideband")).clicked(){operation=Some("start");}
 });
 ui.small("Select the controller’s serial output, not the ECU adapter. Match its AFR scale; lambda is independent of fuel type.");
 if status["vehicle_selected"]!=true{ui.small("Open a saved vehicle to keep these settings.");}
 }
 if analyzing{
 if !active && ui.add_enabled(!recording,egui::Button::new("Stop analysis")).clicked(){operation=Some("stop");}
 if status["simulated"]==true{ui.label(format!("SIMULATED · {} · not sensor data",status["scenario"]));}
 ui.horizontal_wrapped(|ui|{for (name,unit) in FIELDS{if let Some(v)=status["derived"][name].as_f64(){ui.label(format!("{name} {v:.3} {unit}"));}}});
 if status["derived"]["WB Disagreement"]==1.0{ui.colored_label(theme::BAD,"Serial and ECU readings disagree");}
 if status["derived"]["WB Measured"].is_null(){ui.small("No valid primary sample. Start logging and check source selection and sensor status.");}
 }else{panel.analysis_controls(ui,&status,recording,&mut operation);}
 if recording{ui.small("Stop recording to change the input.");}
 if let Some(op)=operation{panel.note=match registry::call(s,"configure_wideband",&json!({"vehicle_epoch":epoch,"connection_epoch":status["connection_epoch"],"operation":op,"config":panel.config,"analysis":panel.setup,"scenario":CASES[panel.scenario]}),"ui"){Ok(_) if op.starts_with("save")=>"Saved for this vehicle".into(),Ok(_)=>String::new(),Err(e)=>e};}
 if let Some(e)=status["settings_error"].as_str(){ui.colored_label(theme::BAD,e);}
 if !panel.note.is_empty(){ui.label(&panel.note);}
 });
    }
}
