use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use egui::Ui;
use rt_agent::{
    hub::{DtcHistory, DtcTarget, Session},
    registry,
};
use rt_core::tunestore::{DtcReport, DtcSource, StoredScan};
use serde_json::Value;

#[derive(Default)]
pub(super) struct ActiveDtcPanel {
    key: Option<(u64, u64, bool)>,
    refresh_at: Option<Instant>,
    history: Option<Result<DtcHistory, String>>,
    selected: Option<String>,
    prompt: Option<DtcTarget>,
    mileage: String,
    running: Option<mpsc::Receiver<Result<Value, String>>>,
    note: Option<Result<String, String>>,
}

fn unique_codes(report: &DtcReport) -> std::collections::BTreeSet<&String> {
    report.codes.iter().chain(report.stored.codes()).collect()
}

fn summary(report: &DtcReport) -> String {
    let timestamp = chrono::DateTime::from_timestamp(report.captured_at, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| format!("Unix timestamp {}", report.captured_at));
    let count = unique_codes(report).len();
    let unit = if count == 1 { "DTC" } else { "DTCs" };
    format!("{timestamp}  ·  {count} {unit}")
}

impl ActiveDtcPanel {
    pub(super) fn show_report(&mut self, ui: &mut Ui, epoch: u64) -> bool {
        let Some(id) = &self.selected else {
            return false;
        };
        // Resolve by immutable scan ID, never by list position or timestamp.
        let selected = self
            .history
            .as_ref()
            .and_then(|h| h.as_ref().ok())
            .filter(|h| h.vehicle_epoch == epoch)
            .and_then(|h| {
                h.reports
                    .iter()
                    .find(|r| &r.id == id)
                    .map(|r| (&h.vehicle_name, r))
            });
        let Some((vehicle, report)) = selected else {
            self.selected = None;
            return false;
        };
        let back = ui.button("Back to Diagnostics").clicked();
        ui.heading("DTC report");
        ui.strong(vehicle);
        ui.label(summary(report));
        ui.horizontal_wrapped(|ui| {
            ui.label(
                report
                    .mileage_mi
                    .map_or_else(|| "Mileage not recorded".into(), |mi| format!("{mi} mi")),
            );
            ui.label(format!("ECU {}", report.ecu_id));
            ui.label(match report.source {
                DtcSource::SsmActive => "SSM / OBD",
                DtcSource::Mock => "Simulated scan",
            });
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt(("report", id))
            .show(ui, |ui| {
                if report.codes.is_empty() {
                    ui.label("No active DTCs detected");
                }
                match &report.stored {
                    StoredScan::NotScanned => {
                        ui.label("Stored codes were not recorded in this older report.");
                    }
                    StoredScan::Unavailable { reason } => {
                        ui.colored_label(
                            super::theme::BAD,
                            format!("Stored codes unavailable: {reason}"),
                        );
                    }
                    StoredScan::Read { codes, .. } if codes.is_empty() => {
                        ui.label("No stored DTCs detected");
                    }
                    _ => {}
                }
                for code in unique_codes(report) {
                    ui.horizontal(|ui| {
                        ui.monospace(code);
                        ui.strong(
                            match (
                                report.codes.contains(code),
                                report.stored.codes().contains(code),
                            ) {
                                (true, true) => "Active + stored",
                                (true, false) => "Active",
                                _ => "Stored",
                            },
                        );
                    });
                    ui.label(
                        report
                            .descriptions
                            .get(code)
                            .map(String::as_str)
                            .unwrap_or("Description unavailable for this ECU."),
                    );
                    ui.separator();
                }
                if let StoredScan::Read {
                    frames,
                    frame_error,
                    ..
                } = &report.stored
                {
                    if let Some(error) = frame_error {
                        ui.label(format!("Freeze frame unavailable: {error}"));
                    }
                    for f in frames {
                        ui.label(format!(
                            "{} — {} rpm, {} °C, {} km/h",
                            f.code, f.rpm, f.coolant_c, f.vehicle_speed_kph
                        ));
                    }
                }
            });
        if back {
            self.selected = None;
            self.refresh_at = None;
        }
        true
    }

    pub(super) fn cancel_prompt(&mut self) {
        self.prompt = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        session: &Arc<Session>,
        vehicle_epoch: u64,
        controls: &mut super::diagnostics_ui::DiagnosticsPanel,
    ) {
        let st = session.worker.status.load_full();
        let key = (vehicle_epoch, st.connection_epoch, st.connected);
        if self.key != Some(key) {
            self.key = Some(key);
            self.cancel_prompt();
            self.note = None;
            self.refresh_at = None;
            self.running = None;
        }
        if let Some(rx) = &self.running {
            match rx.try_recv() {
                Ok(result) => {
                    self.running = None;
                    self.note = Some(result.map(|report| {
                        if report["stored"]["status"] == "unavailable" {
                            "Partial report saved. Stored codes unavailable; open the report for details.".into()
                        } else {
                            "DTC report saved.".into()
                        }
                    }));
                    self.refresh_at = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.running = None;
                    self.note = Some(Err("Scan result unavailable".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        if self.refresh_at.is_none_or(|at| at <= now) {
            // Refresh also picks up captures made through MCP or the copilot.
            self.history = Some(session.dtc_history());
            self.refresh_at = Some(now + Duration::from_secs(1));
        }
        ui.heading("Diagnostic trouble codes");
        ui.label("Scan active and stored codes together and save one vehicle report.");
        let target = match self.history.as_ref() {
            Some(Ok(history)) => {
                ui.label(&history.vehicle_name);
                if let Some(reason) = history.capture_unavailable {
                    ui.label(reason);
                }
                history.capture_target.clone()
            }
            Some(Err(error)) => {
                ui.label(error);
                None
            }
            None => None,
        };
        if self.prompt.is_some() && self.prompt != target {
            self.cancel_prompt();
        }
        let open_prompt = self.prompt.is_none()
            && ui
                .add_enabled(
                    target.is_some() && self.running.is_none(),
                    egui::Button::new("Read DTCs"),
                )
                .clicked();
        if open_prompt {
            self.prompt = target;
            self.mileage.clear();
            self.note = None;
        }
        if let Some(target) = self.prompt.clone() {
            let input_id = ui.make_persistent_id("dtc_mileage");
            ui.label("Mileage (US miles, optional)");
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.mileage)
                    .hint_text("e.g. 123456")
                    .id(input_id)
                    .desired_width(144.0),
            );
            if open_prompt {
                field.request_focus();
            }
            let mileage = match self.mileage.trim() {
                "" => Ok(None),
                value => value.parse::<u64>().map(Some),
            };
            if mileage.is_err() {
                ui.colored_label(super::theme::BAD, "Enter whole US miles or leave blank.");
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(mileage.is_ok(), egui::Button::new("Scan and save"))
                    .clicked()
                {
                    let mut args = serde_json::json!(target);
                    if let Ok(Some(miles)) = mileage {
                        args["mileage_mi"] = serde_json::json!(miles);
                    }
                    let (tx, rx) = mpsc::channel();
                    let session = session.clone();
                    std::thread::spawn(move || {
                        let _ =
                            tx.send(registry::call(&session, "capture_active_dtcs", &args, "ui"));
                    });
                    self.running = Some(rx);
                    self.cancel_prompt();
                }
                if ui.button("Cancel scan").clicked() {
                    self.cancel_prompt();
                }
            });
        }
        if self.running.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading active and stored DTCs…");
            });
        }
        if let Some(note) = &self.note {
            match note {
                Ok(message) => ui.label(message),
                Err(error) => {
                    ui.colored_label(super::theme::BAD, format!("Scan not saved: {error}"))
                }
            };
        }
        ui.add_enabled_ui(self.running.is_none() && self.prompt.is_none(), |ui| {
            controls.show(ui, session, vehicle_epoch)
        });
        if let Some(Ok(history)) = &self.history {
            ui.separator();
            ui.heading("DTC history");
            if history.reports.is_empty() {
                ui.label("No saved DTC reports.");
            } else {
                egui::ScrollArea::vertical()
                    .id_salt(("dtc_reports", vehicle_epoch))
                    .max_height(230.0)
                    .show(ui, |ui| {
                        for report in &history.reports {
                            if ui
                                .push_id(&report.id, |ui| ui.button(summary(report)))
                                .inner
                                .clicked()
                            {
                                self.selected = Some(report.id.clone());
                                self.prompt = None;
                            }
                        }
                    });
            }
        }
    }
}
