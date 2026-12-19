//! Tune Assist stays inside Logger. The trial controls live above the
//! status bar so leaving Logger never hides the way back.
use super::RtApp;
use crate::theme;
use crossbeam_channel::{Receiver, TryRecvError, bounded};
use egui::{Button, Ui};
use rt_agent::{
    policy::Policy,
    registry,
    tune_assist::{self, ACCEPT, Analysis, REQUEST, REVERT},
};
use rt_comms::worker::assist::Phase;
use rt_core::assist::{MIN_CELL_HITS, Range, Review, STAGES, Stage};
use serde_json::{Value, json};
use std::path::PathBuf;
#[cfg(test)]
#[path = "tune_assist_e2e.rs"]
mod tests;

type Response<T> = Receiver<Result<T, String>>;

pub(super) struct AssistUi {
    pub(super) shown: bool,
    pub(super) stage: &'static str,
    pub(super) explanation: Option<Value>,
    csv: bool,
    file: Option<PathBuf>,
    seconds: u32,
    measured: bool,
    delay_ms: u64,
    result: Option<Analysis>,
    analyzing: Option<Response<Analysis>>,
    action: Option<Response<Value>>,
    reverting: Option<Response<Value>>,
    error: Option<String>,
    dismissed: Option<(String, Phase)>,
}

impl Default for AssistUi {
    fn default() -> Self {
        Self {
            shown: false,
            stage: "baseline",
            explanation: None,
            csv: false,
            file: None,
            seconds: 60,
            measured: false,
            delay_ms: 0,
            result: None,
            analyzing: None,
            action: None,
            reverting: None,
            error: None,
            dismissed: None,
        }
    }
}

fn take<T>(rx: &mut Option<Response<T>>) -> Option<Result<T, String>> {
    let result = match rx.as_ref()?.try_recv() {
        Ok(value) => value,
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Disconnected) => {
            Err("Request interrupted. Verify trial status before continuing.".into())
        }
    };
    *rx = None;
    Some(result)
}

impl RtApp {
    pub(super) fn clear_assist_report(&mut self) {
        self.assist.analyzing = None;
        if let Some(p) = self.assist.result.take().and_then(|r| r.proposal) {
            tune_assist::dismiss(&self.session, &p.id);
        }
        self.assist.error = None;
    }

    pub(super) fn poll_assist(&mut self) {
        if self.assist.csv && self.assist.file.as_ref() != self.log_data.as_ref().map(|l| &l.path) {
            self.clear_assist_report();
            self.assist.file = self.log_data.as_ref().map(|l| l.path.clone());
            self.assist.measured = false;
        }
        if let Some(result) = take(&mut self.assist.analyzing) {
            match result {
                Ok(r) => self.assist.result = Some(r),
                Err(e) => self.assist.error = Some(e),
            }
        }
        for result in [
            take(&mut self.assist.action),
            take(&mut self.assist.reverting),
        ] {
            if let Some(Err(e)) = result {
                self.assist.error = Some(e);
            }
        }
    }

    fn analyze_window(&mut self) {
        self.clear_assist_report();
        let mut args = json!({"stage":self.assist.stage,"seconds":self.assist.seconds});
        if self.assist.csv {
            let Some(path) = &self.assist.file else {
                return;
            };
            args["path"] = json!(path);
            if self.assist.measured {
                args["delay_ms"] = json!(self.assist.delay_ms);
            }
        }
        let session = self.session.clone();
        let (tx, rx) = bounded(1);
        self.assist.analyzing = Some(rx);
        std::thread::spawn(move || {
            let result = tune_assist::analyze(&session, &args);
            if let Err(e) = tx.send(result)
                && let Ok(Analysis {
                    proposal: Some(p), ..
                }) = e.0
            {
                tune_assist::dismiss(&session, &p.id);
            }
        });
    }

    fn trial_action(&mut self, tool: &'static str, id: &str) {
        let session = self.session.clone();
        let (tx, rx) = bounded(1);
        if tool == REVERT {
            self.assist.reverting = Some(rx);
        } else {
            self.assist.action = Some(rx);
        }
        self.assist.error = None;
        let args = json!({"proposal_id":id});
        std::thread::spawn(move || {
            let _ = tx.send(registry::call(&session, tool, &args, "ui"));
        });
    }

    pub(super) fn trial_banner(&mut self, ui: &mut Ui) {
        let t = self.session.worker.trial.load_full();
        if t.phase == Phase::Idle
            || !t.blocks_commit()
                && self
                    .assist
                    .dismissed
                    .as_ref()
                    .is_some_and(|(id, phase)| id == &t.id && *phase == t.phase)
        {
            return;
        }
        egui::Panel::bottom("tune_trial").show(ui, |ui| {
            ui.add_space(4.);
            ui.horizontal_wrapped(|ui| self.trial_controls(ui, &t));
            if let Some(e) = self
                .assist
                .error
                .as_ref()
                .filter(|e| t.blocks_commit() && **e != t.message)
            {
                ui.colored_label(theme::BAD, e);
            }
            ui.add_space(4.);
        });
    }

    fn trial_controls(&mut self, ui: &mut Ui, t: &rt_comms::worker::assist::TrialStatus) {
        let (label, color) = match t.phase {
            Phase::Idle => return,
            Phase::Checking => ("Checking RAM", theme::WARN),
            Phase::Monitoring => ("RAM trial", theme::WARN),
            Phase::Restored => ("Reverted", theme::GOOD),
            Phase::Inactive => ("Trial inactive", theme::WARN),
            Phase::Unverified => ("RAM unverified", theme::BAD),
            Phase::Kept => ("Kept in RAM", theme::GOOD),
            Phase::Blocked => ("Trial blocked", theme::WARN),
        };
        ui.colored_label(color, egui::RichText::new(label).strong());
        if t.blocks_commit() {
            let label = if t.phase == Phase::Unverified {
                "Verify / retry revert"
            } else {
                "Revert now"
            };
            if ui
                .add_enabled(
                    self.assist.reverting.is_none(),
                    theme::primary_button(label),
                )
                .clicked()
            {
                self.trial_action(REVERT, &t.id);
            }
        } else if ui.button("Dismiss").clicked() {
            self.assist.dismissed = Some((t.id.clone(), t.phase));
        }
        ui.strong(&t.table);
        if t.phase != Phase::Monitoring {
            ui.label(&t.message);
            return;
        }
        let now = self.session.worker.markers.now_micros();
        ui.monospace(format!(
            "{} s left  ·  {}/{} cells improved",
            remaining(t.deadline_us, now),
            t.validated,
            t.total
        ));
        let can_keep = t.ready
            && now < t.deadline_us
            && self.assist.action.is_none()
            && self.assist.reverting.is_none()
            && self.session.policy() != Policy::ReadOnly;
        if ui
            .add_enabled(can_keep, Button::new("Keep in RAM"))
            .on_disabled_hover_text(
                "Requires improved repeat measurements for every cell and a writable policy",
            )
            .clicked()
        {
            self.trial_action(ACCEPT, &t.id);
        }
    }

    pub(super) fn assist_view(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .id_salt("assist_analysis")
            .auto_shrink([false, false])
            .show(ui, |ui| self.assist_contents(ui));
    }

    fn assist_contents(&mut self, ui: &mut Ui) {
        self.assist_inputs(ui);
        let trial = self.session.worker.trial.load_full();
        if trial.phase == Phase::Monitoring {
            ui.separator();
            ui.strong(format!("{} · follow-up", trial.table));
            ui.label("Each cell needs at least 20 steady comparisons over 2 s and improved absolute trim.");
            for f in &trial.follow_up {
                let axis = f.rpm.map_or_else(
                    || format!("{:.3} V", f.axis),
                    |rpm| format!("{:.2} psi × {rpm:.0} rpm", f.axis),
                );
                let now = f
                    .mean_absolute_trim_pct
                    .map_or_else(|| "—".into(), |v| format!("{v:.2}%"));
                ui.label(format!(
                    "{axis} · baseline {:+.2}% · mean |trim| {now} · {} samples / {:.1} s",
                    f.baseline_pct, f.samples, f.qualifying_s
                ));
            }
        }
        if let Some(e) = &self.assist.error {
            ui.colored_label(theme::BAD, e);
        }
        let Some(a) = self.assist.result.take() else {
            ui.add_space(10.);
            if self.assist.analyzing.is_some() {
                ui.spinner();
                ui.label("Analyzing observations…");
            } else if !trial.busy() {
                ui.strong("Review a log before changing a map");
                ui.label("Choose a stage and apply its Poll profile before logging, or open a tagged CSV in Telemetry. Analysis runs locally.");
                ui.weak("Only steady, closed-loop MAF and single-table VE observations can qualify for a reviewed RAM trial. Never operate the laptop while driving.");
            }
            return;
        };
        ui.separator();
        evidence(ui, &a);
        if let Some(p) = &a.proposal {
            ui.add_space(8.);
            if trial.busy() && trial.id == p.id {
                ui.weak("Pre-trial evidence · see current follow-up above");
            } else if ui.group(|ui| self.proposal_controls(ui, p)).inner {
                tune_assist::dismiss(&self.session, &p.id);
                return;
            }
        } else if let Some(reason) = &a.blocked {
            ui.add_space(6.);
            ui.colored_label(theme::WARN, reason);
        }
        ui.add_space(8.);
        let available = self.chat_input.trim().is_empty() || self.assist.explanation.is_some();
        if ui
            .add_enabled(available, Button::new("Ask AI to explain"))
            .on_disabled_hover_text("Finish or clear your current AI draft first")
            .on_hover_text("Draft a question with these summary statistics and reviewed values.")
            .clicked()
        {
            self.assist.explanation = Some(summary(&a));
            self.chat_input =
                "Explain this Tune Assist evidence, uncertainty and the next safe checks.".into();
            self.set_ai_open(true);
        }
        ui.weak(
            "Only Send shares the summary with your AI provider. This explanation has no tools.",
        );
        self.assist.result = Some(a);
    }

    fn proposal_controls(&mut self, ui: &mut Ui, p: &Review) -> bool {
        review_details(ui, p);
        let valid = tune_assist::review(&self.session, &p.id).is_some();
        let readonly = self.session.policy() == Policy::ReadOnly;
        let locked = self.session.worker.trial.load().blocks_commit();
        if !valid {
            ui.colored_label(
                theme::WARN,
                "Expired, used or superseded. Analyze fresh data to review again.",
            );
        } else if readonly {
            ui.colored_label(theme::WARN, "Read-only policy blocks RAM trials.");
        } else {
            let now = self.session.worker.markers.now_micros();
            ui.label(format!(
                "Review expires in {} s",
                remaining(p.expires_us, now)
            ));
        }
        let enabled = valid && !readonly && !locked && self.assist.action.is_none();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(enabled, theme::primary_button("Approve RAM trial"))
                .clicked()
            {
                self.trial_action(REQUEST, &p.id);
            }
            ui.button("Dismiss proposal").clicked()
        })
        .inner
    }

    fn assist_inputs(&mut self, ui: &mut Ui) {
        let old = (
            self.assist.stage,
            self.assist.csv,
            self.assist.seconds,
            self.assist.measured,
            self.assist.delay_ms,
        );
        let blocked = self.session.worker.trial.load().busy() || self.prof_rx.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.strong("Stage");
            egui::ComboBox::from_id_salt("assist_stage")
                .selected_text(Stage::by_key(self.assist.stage).unwrap().name)
                .show_ui(ui, |ui| {
                    for s in STAGES {
                        ui.selectable_value(&mut self.assist.stage, s.key, s.name);
                    }
                });
            if ui
                .add_enabled(!blocked, Button::new("Apply Poll profile"))
                .on_hover_text("Replace the channel selection for live logging and turn off Push")
                .clicked()
            {
                self.prof_pick = Some(Stage::by_key(self.assist.stage).unwrap().name.into());
                self.load_profile();
            }
        });
        ui.label(Stage::by_key(self.assist.stage).unwrap().notes);
        ui.add_space(5.);
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.assist.csv, false, "Live log");
            ui.selectable_value(&mut self.assist.csv, true, "Telemetry CSV");
            ui.label("Last");
            ui.add(
                egui::DragValue::new(&mut self.assist.seconds)
                    .range(1..=120)
                    .suffix(" s"),
            );
            if self.assist.csv {
                self.assist.file = self.log_data.as_ref().map(|l| l.path.clone());
                if let Some(p) = &self.assist.file {
                    ui.weak(p.file_name().unwrap_or_default().to_string_lossy());
                } else {
                    ui.weak("Open a CSV in Telemetry first.");
                }
            }
        });
        if self.assist.csv {
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.assist.measured, "Measured wideband delay");
                ui.add_enabled(
                    self.assist.measured,
                    egui::DragValue::new(&mut self.assist.delay_ms)
                        .range(0..=2000)
                        .suffix(" ms"),
                );
            });
        }
        if old
            != (
                self.assist.stage,
                self.assist.csv,
                self.assist.seconds,
                self.assist.measured,
                self.assist.delay_ms,
            )
        {
            self.clear_assist_report();
        }
        let enabled = self.assist.analyzing.is_none()
            && self.assist.action.is_none()
            && if self.assist.csv {
                self.assist.file.is_some()
            } else {
                !blocked
            };
        if ui
            .add_enabled(enabled, theme::primary_button("Analyze"))
            .clicked()
        {
            self.analyze_window();
        }
    }
}

fn remaining(until: i64, now: i64) -> i64 {
    (until.saturating_sub(now).max(0) + 999_999) / 1_000_000
}

fn summary(a: &Analysis) -> Value {
    json!({"stage":a.stage,"source":a.source,"delay_ms":a.delay_ms,"report":a.report,
        "trial":a.proposal.as_ref().map(|p|json!({"table":p.table,"unit":p.unit,"cap_pct":p.cap_pct,"cells":p.cells})),
        "blocked":a.blocked})
}

pub(super) fn review_details(ui: &mut Ui, p: &Review) {
    ui.strong(&p.table);
    ui.label(format!(
        "{} s RAM only  ·  +{}% maximum per cell",
        p.trial_seconds, p.cap_pct
    ));
    let count = p.cells.len();
    ui.label(format!(
        "{count} eligible cells · minimum {MIN_CELL_HITS} steady hits spanning 2 s per cell"
    ));
    let seconds = count * 2;
    let hint = format!(
        "Keep requires revisiting every cell for at least {seconds} s total, plus transitions."
    );
    if seconds >= p.trial_seconds as usize {
        ui.colored_label(theme::WARN, format!("{hint} This exceeds the trial window. Analyze a shorter log segment before starting."));
    } else {
        ui.weak(hint);
    }
    for c in &p.cells {
        ui.separator();
        let axis = match c.rpm {
            Some(rpm) => format!("{:.2} psi (sea-level reference) · {rpm:.0} rpm", c.axis),
            None => format!("{:.3} V", c.axis),
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(axis);
            ui.label(format!(
                "{} steady hits · {:+.2}% median trim",
                c.samples, c.trim_pct
            ));
        });
        ui.horizontal_wrapped(|ui| {
            ui.monospace(format!("{:.7} → {:.7} {}", c.before, c.after, p.unit));
            ui.colored_label(theme::WARN, format!("{:+.3}%", c.change_pct));
        });
    }
    ui.label("Consistent positive trims may indicate underestimated airflow. Check leaks, fuel pressure and injector data first.");
    ui.colored_label(theme::WARN,"Applies immediately. Guard failures or expiry trigger a revert attempt. A lost connection or power can prevent recovery.");
}

fn range(ui: &mut Ui, label: &str, r: &Range, unit: &str) {
    if let (Some(lo), Some(hi), Some(mean)) = (r.low, r.high, r.mean) {
        ui.horizontal_wrapped(|ui| {
            ui.label(label);
            ui.monospace(format!("{lo:.2} – {hi:.2} {unit}"));
            ui.weak(format!("avg {mean:.2}  ·  n={}", r.samples));
        });
    }
}

fn evidence(ui: &mut Ui, a: &Analysis) {
    let r = &a.report;
    ui.horizontal_wrapped(|ui| {
        ui.strong(match a.source {
            "live" => "Live snapshot",
            "simulation" => "Simulation · analysis only",
            _ => "Saved CSV · analysis only",
        });
        ui.label(format!(
            "{} rows  ·  {:.1} s  ·  {} gaps",
            r.rows, r.seconds, r.gaps
        ));
        ui.label(format!(
            "{} closed loop  ·  {} open loop",
            r.closed_loop_rows, r.open_loop_rows
        ));
    });
    for h in &r.hazards {
        ui.colored_label(theme::BAD, *h);
    }
    if !r.missing.is_empty() {
        ui.colored_label(
            theme::WARN,
            format!(
                "Missing or incompatible channels · {}",
                r.missing.join(", ")
            ),
        );
    }
    if let Some(trim) = r.median_trim_pct {
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Median trim {trim:+.2}%"));
            ui.label(format!("{} steady samples", r.stable));
        });
    }
    range(ui, "Feedback knock", &r.feedback_deg, "°");
    range(ui, "Learned knock", &r.learned_deg, "°");
    range(ui, "IAM", &r.iam, "");
    match a.stage {
        "baseline" => {
            range(ui, "Coolant", &r.coolant_c, "°C");
            range(ui, "Battery", &r.battery_v, "V");
        }
        "injectors" => {
            range(ui, "Warm idle trim", &r.idle_trim_pct, "%");
            range(ui, "Pulse width", &r.pulse_ms, "ms");
        }
        "maf" => range(ui, "MAF", &r.maf_volts, "V"),
        "sd" => {
            range(ui, "VE", &r.ve, "");
            range(ui, "Fuel blend", &r.blend_ratio, "");
        }
        "open_loop" => {
            range(ui, "Wideband", &r.wideband_lambda, "λ");
            range(
                ui,
                "Open-loop error vs final base (pre-injector)",
                &r.open_base_error_pct,
                "%",
            );
            range(ui, "Injector duty", &r.injector_duty_pct, "%");
        }
        "boost" => {
            for (gear, stats) in &r.boost_error_psi_by_gear {
                range(ui, &format!("Gear {gear} · target − actual"), stats, "psi");
            }
        }
        "knock" => range(ui, "Timing", &r.timing_deg, "°"),
        "transient" => {
            range(ui, "Tip-in", &r.tip_in_pct, "%");
            range(ui, "Left − right cam", &r.cam_difference_deg, "°");
        }
        _ => range(
            ui,
            "Closed-loop error vs aligned target",
            &r.closed_lambda_error_pct,
            "%",
        ),
    }
    ui.collapsing("Channel details", |ui| {
        range(ui, "Coolant", &r.coolant_c, "°C");
        range(ui, "Intake", &r.intake_c, "°C");
        range(ui, "RPM", &r.rpm, "rpm");
        range(ui, "Load", &r.load_g_rev, "g/rev");
        range(ui, "Throttle", &r.throttle_pct, "%");
        range(ui, "Airflow", &r.airflow_g_s, "g/s");
        range(ui, "MAF", &r.maf_volts, "V");
        range(ui, "VE", &r.ve, "");
        range(ui, "Fuel blend", &r.blend_ratio, "");
        range(ui, "Ethanol signal", &r.ethanol_raw, "raw");
        range(ui, "Battery", &r.battery_v, "V");
        range(ui, "Warm idle trim", &r.idle_trim_pct, "%");
        range(ui, "Pulse width", &r.pulse_ms, "ms");
        range(ui, "Injector latency", &r.latency_ms, "ms");
        range(ui, "Injector duty", &r.injector_duty_pct, "%");
        range(ui, "Wideband", &r.wideband_lambda, "λ");
        range(
            ui,
            "Closed-loop error vs aligned target",
            &r.closed_lambda_error_pct,
            "%",
        );
        if let Some(ms) = a.delay_ms {
            ui.weak(format!("Wideband delay {ms} ms"));
        }
        range(
            ui,
            "Open-loop error vs final base (pre-injector)",
            &r.open_base_error_pct,
            "%",
        );
        range(ui, "Relative pressure", &r.boost_psi, "psi");
        for (gear, stats) in &r.boost_error_psi_by_gear {
            range(ui, &format!("Gear {gear} · target − actual"), stats, "psi");
        }
        range(ui, "Wastegate duty", &r.wastegate_pct, "%");
        range(ui, "Turbo dynamics integral", &r.turbo_integral_pct, "%");
        range(
            ui,
            "Turbo dynamics proportional",
            &r.turbo_proportional_pct,
            "%",
        );
        range(ui, "Timing", &r.timing_deg, "°");
        range(ui, "Tip-in", &r.tip_in_pct, "%");
        range(ui, "Left − right cam", &r.cam_difference_deg, "°");
    });
    for note in r.guidance.iter().skip(1) {
        ui.label(*note);
    }
}
