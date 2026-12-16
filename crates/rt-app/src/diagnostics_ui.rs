use std::sync::{Arc, mpsc};

use egui::Ui;
use rt_agent::{hub::Session, registry};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Action {
    Clear,
    Reset,
    ClearMemory,
}

impl Action {
    fn tool(self) -> &'static str {
        match self {
            Self::Clear => "clear_dtcs",
            Self::ClearMemory => "clear_ecm_memory",
            Self::Reset => "clear_adaptations",
        }
    }
}

#[derive(Default)]
pub(super) struct DiagnosticsPanel {
    target: Option<(u64, String, u64)>,
    confirm: Option<Action>,
    running: Option<(Action, mpsc::Receiver<Result<Value, String>>)>,
    note: Option<Result<String, String>>,
}

impl DiagnosticsPanel {
    pub(super) fn cancel_confirmation(&mut self) {
        self.confirm = None;
    }

    pub(super) fn show(&mut self, ui: &mut Ui, session: &Arc<Session>, vehicle_epoch: u64) {
        let st = session.worker.status.load_full();
        let target = (st.connected && (st.simulated_diagnostics || st.obd_candidate))
            .then(|| (st.connection_epoch, st.ecu_id.clone(), vehicle_epoch));
        if target != self.target {
            *self = Self {
                target,
                ..Default::default()
            };
        }
        if self.target.is_none() {
            return;
        }
        if st.simulated_diagnostics {
            ui.label("Simulation only — not vehicle data.");
        } else {
            ui.label(format!("Experimental OBD • ECU {} • emissions codes and freeze frame 0 only. Stop logging first. Selective adaptation reset unavailable.",st.ecu_id));
        }
        if let Some((action, rx)) = &self.running {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Diagnostic result unavailable".into()))
                }
            };
            if let Some(result) = result {
                self.show_result(*action, result);
                self.running = None;
            }
        }

        if let Some(action) = self.confirm {
            let (warning, label) = match action {
                Action::Clear if st.obd_candidate => (
                    "Park safely, ignition ON, engine OFF. Clearing emissions faults erases freeze frames, resets readiness monitors and may reset learned values. Save results first.",
                    "Confirm OBD clear",
                ),
                Action::Clear => (
                    "This discards the simulator’s stored DTCs and their freeze frames.",
                    "Confirm clear",
                ),
                Action::ClearMemory => (
                    "Experimental general ECM reset, NOT selective. May erase fuel and ignition learning, fault history, freeze frames and readiness. Save a scan first. Park safely, ignition ON, engine OFF, logging stopped.",
                    "Confirm general ECM reset",
                ),
                Action::Reset => (
                    "This resets simulated learned fuel trim and knock correction without clearing stored faults.",
                    "Confirm reset",
                ),
            };
            ui.label(warning);
            ui.horizontal(|ui| {
                if ui.button(label).clicked() {
                    self.confirm = None;
                    self.start(ui, session, action);
                }
                if ui.button("Cancel").clicked() {
                    self.confirm = None;
                }
            });
        } else {
            ui.add_enabled_ui(self.running.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Clear stored DTCs…").clicked() {
                        self.confirm = Some(Action::Clear);
                    }
                    if st.obd_candidate
                        && ui
                            .add_enabled(
                                !st.running,
                                egui::Button::new("Reset ECM learning and faults…"),
                            )
                            .clicked()
                    {
                        self.confirm = Some(Action::ClearMemory);
                    }
                    if st.simulated_diagnostics && ui.button("Reset learned values…").clicked() {
                        self.confirm = Some(Action::Reset);
                    }
                });
            });
        }
        if self.running.is_some() {
            ui.spinner();
        }
        if let Some(note) = &self.note {
            match note {
                Ok(text) => {
                    ui.label(text);
                }
                Err(text) => {
                    ui.colored_label(super::theme::BAD, text);
                }
            }
        }
    }

    fn start(&mut self, ui: &Ui, session: &Arc<Session>, action: Action) {
        let Some((epoch, ecu, _)) = &self.target else {
            return;
        };
        let mut args = json!({"expected_ecu_id": ecu, "connection_epoch": epoch});
        args["confirm"] = json!(true);
        let (tx, rx) = mpsc::channel();
        let session = session.clone();
        let ctx = ui.ctx().clone();
        self.note = None;
        self.running = Some((action, rx));
        std::thread::spawn(move || {
            let _ = tx.send(registry::call(&session, action.tool(), &args, "ui"));
            ctx.request_repaint();
        });
    }

    fn show_result(&mut self, action: Action, result: Result<Value, String>) {
        let data = match result {
            Ok(data) => data,
            Err(err) => {
                self.note = Some(Err(err));
                return;
            }
        };
        match action {
            Action::ClearMemory => {
                self.note = Some(Ok("ECM reset acknowledged. Turn ignition OFF. On next ignition ON, wait at least 10 seconds before starting. Reconnect to check learning and faults; reset effects not verified.".into()));
            }
            Action::Clear if data["source"] == "obd" => {
                self.note = Some(if data["clear_verified"] == true {
                    Ok("No stored codes on readback. Scan again to save a new report.".into())
                } else {
                    Err("Codes remain after clearing. Scan again to review.".into())
                });
            }
            Action::Clear => {
                let frame_word = if data["removed_frames"].as_u64() == Some(1) {
                    "frame"
                } else {
                    "frames"
                };
                let code_word = if data["removed_dtcs"].as_u64() == Some(1) {
                    "DTC"
                } else {
                    "DTCs"
                };
                self.note = Some(Ok(format!(
                    "Cleared {} stored {code_word} and {} freeze {frame_word}.",
                    data["removed_dtcs"], data["removed_frames"]
                )));
            }
            Action::Reset => {
                self.note = Some(Ok("Simulated learned values reset.".into()));
            }
        }
    }
}
