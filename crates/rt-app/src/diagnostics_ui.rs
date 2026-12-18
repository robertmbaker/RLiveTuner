//! Clear and reset controls of the Diagnostics tab.
use std::sync::{Arc, mpsc};

use egui::Ui;
use rt_agent::{hub::Session, registry};
use serde_json::{Value, json};

use super::theme;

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

    pub(super) fn busy(&self) -> bool {
        self.confirm.is_some() || self.running.is_some()
    }

    /// The buttons, from the right edge inward. Hidden without a usable ECU.
    pub(super) fn buttons(&mut self, ui: &mut Ui, session: &Arc<Session>, vehicle_epoch: u64) {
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
        let ready = !self.busy() && !(st.obd_candidate && st.running);
        let mut offer = |action, text: &str, hover: &str| {
            let button = egui::Button::new(egui::RichText::new(text).color(theme::BAD));
            if ui
                .add_enabled(ready, button)
                .on_hover_text(hover)
                .on_disabled_hover_text("Stop logging and finish the current step first")
                .clicked()
            {
                self.confirm = Some(action);
                self.note = None;
            }
        };
        if st.obd_candidate {
            offer(
                Action::ClearMemory,
                "Reset ECM…",
                "Experimental. Resets ECM learning and faults.",
            );
        }
        if st.simulated_diagnostics {
            offer(
                Action::Reset,
                "Reset learned values…",
                "Resets the simulated fuel and knock learning",
            );
        }
        offer(
            Action::Clear,
            "Clear stored codes…",
            "Clears emissions codes. Saved reports are kept.",
        );
    }

    /// The question, progress and result of the chosen action.
    pub(super) fn messages(&mut self, ui: &mut Ui, session: &Arc<Session>) {
        let st = session.worker.status.load_full();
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
                    "Park safely, ignition ON, engine OFF. Clearing emissions faults erases freeze frames, resets readiness monitors and may reset learned values. Save a scan first.",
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
            ui.add(egui::Label::new(egui::RichText::new(warning).color(theme::WARN)).wrap());
            ui.horizontal(|ui| {
                let sure = egui::RichText::new(label).color(theme::BAD);
                if ui.button(sure).clicked() {
                    self.confirm = None;
                    self.start(ui, session, action);
                }
                if ui.button("Cancel").clicked() {
                    self.confirm = None;
                }
            });
        }
        if self.running.is_some() {
            ui.spinner();
        }
        match &self.note {
            Some(Ok(text)) => {
                ui.label(text);
            }
            Some(Err(text)) => {
                ui.colored_label(theme::BAD, text);
            }
            None => {}
        }
        if self.target.is_some() && st.simulated_diagnostics {
            ui.weak("Simulation only — not vehicle data.");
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
