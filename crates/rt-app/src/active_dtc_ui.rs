//! Diagnostics tab: scan for trouble codes, and the open vehicle's reports.
use std::collections::BTreeSet;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use egui::{Align, Color32, Label, Layout, RichText, Sense, Ui, UiBuilder, vec2};
use rt_agent::{
    hub::{DtcHistory, DtcTarget, Session},
    registry,
};
use rt_core::tunestore::{DtcReport, DtcSource, StoredScan};
use serde_json::Value;

use super::diagnostics_ui::DiagnosticsPanel;
use super::theme;

const ROW_H: f32 = 44.0;
const CODE_W: f32 = 76.0;
const STATE_W: f32 = 120.0;
const SINCE_W: f32 = 100.0;
const NEW: Color32 = Color32::from_rgb(0x8C, 0xC8, 0xFF);

#[derive(Clone, Copy, Default, PartialEq)]
enum Filter {
    #[default]
    All,
    Active,
    Stored,
    New,
}

#[derive(Default)]
pub(super) struct ActiveDtcPanel {
    key: Option<(u64, u64, bool)>,
    refresh_at: Option<Instant>,
    history: Option<Result<DtcHistory, String>>,
    /// Report being read. The newest one when unset.
    selected: Option<String>,
    filter: Filter,
    find: String,
    confirm_delete: Option<String>,
    prompt: Option<DtcTarget>,
    mileage: String,
    running: Option<mpsc::Receiver<Result<Value, String>>>,
    note: Option<Result<String, String>>,
}

fn codes(report: &DtcReport) -> BTreeSet<&str> {
    let all = report.codes.iter().chain(report.stored.codes());
    all.map(String::as_str).collect()
}

/// Whether the ECU had this code, or `None` when the scan cannot tell because
/// its stored codes were not read.
fn had(report: &DtcReport, code: &str) -> Option<bool> {
    if codes(report).contains(code) {
        return Some(true);
    }
    matches!(report.stored, StoredScan::Read { .. }).then_some(false)
}

/// Codes of `before` that `report` shows are no longer there.
fn gone<'a>(report: &DtcReport, before: &'a DtcReport) -> Vec<&'a str> {
    let mut all: Vec<_> = codes(before).into_iter().collect();
    all.retain(|code| had(report, code) == Some(false));
    all
}

fn local(report: &DtcReport, format: &str) -> String {
    chrono::DateTime::from_timestamp(report.captured_at, 0).map_or_else(
        || format!("Unix time {}", report.captured_at),
        |t| t.with_timezone(&chrono::Local).format(format).to_string(),
    )
}

fn count(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn miles(report: &DtcReport) -> String {
    let miles = report.mileage_mi;
    miles.map_or_else(|| "Mileage not recorded".into(), |mi| format!("{mi} mi"))
}

fn description<'a>(report: &'a DtcReport, code: &str) -> &'a str {
    let text = report.descriptions.get(code).map(String::as_str);
    text.unwrap_or("Description unavailable for this ECU.")
}

impl ActiveDtcPanel {
    pub(super) fn cancel_prompt(&mut self) {
        self.prompt = None;
        self.confirm_delete = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        session: &Arc<Session>,
        vehicle_epoch: u64,
        controls: &mut DiagnosticsPanel,
    ) {
        self.update(session, vehicle_epoch);
        egui::Panel::top("diagnostics_tools").show(ui, |ui| {
            ui.add_space(4.0);
            self.tools(ui, session, vehicle_epoch, controls);
            ui.add_space(4.0);
        });
        let history = match self.history.take() {
            Some(Ok(history)) => history,
            other => {
                theme::main_area(ui, |ui| {
                    if let Some(Err(error)) = &other {
                        ui.weak(error);
                    }
                });
                self.history = other;
                return;
            }
        };
        egui::Panel::left("diagnostics_reports")
            .resizable(true)
            .default_size(290.0)
            .size_range(230.0..=460.0)
            .show(ui, |ui| self.report_list(ui, &history));
        theme::main_area(ui, |ui| {
            let reports = &history.reports;
            let at = self.open_report(reports);
            match reports.get(at) {
                Some(report) => self.report(
                    ui,
                    session,
                    &history.vehicle_id,
                    report,
                    reports.get(at + 1),
                ),
                None => {
                    ui.weak("Scan the vehicle to save its first report.");
                }
            }
        });
        self.history = Some(Ok(history));
    }

    /// Index of the report being read. Reports are newest first.
    fn open_report(&self, reports: &[DtcReport]) -> usize {
        let id = self.selected.as_ref();
        id.and_then(|id| reports.iter().position(|r| r.id == *id))
            .unwrap_or(0)
    }

    fn update(&mut self, session: &Arc<Session>, vehicle_epoch: u64) {
        let st = session.worker.status.load_full();
        let key = (vehicle_epoch, st.connection_epoch, st.connected);
        if self.key != Some(key) {
            if self.key.is_none_or(|old| old.0 != vehicle_epoch) {
                self.selected = None;
            }
            self.key = Some(key);
            self.cancel_prompt();
            self.note = None;
            self.refresh_at = None;
            self.running = None;
        }
        if let Some(rx) = &self.running {
            let result = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Scan result unavailable".into()))
                }
                Ok(result) => Some(result),
            };
            if let Some(result) = result {
                self.running = None;
                self.refresh_at = None;
                if result.is_ok() {
                    self.selected = None;
                }
                let saved = result.map(|report| {
                    if report["stored"]["status"] == "unavailable" {
                        "Report saved, but the stored codes could not be read.".into()
                    } else {
                        "Report saved.".into()
                    }
                });
                self.note = Some(saved.map_err(|e| format!("Scan not saved: {e}")));
            }
        }
        let now = Instant::now();
        if self.refresh_at.is_none_or(|at| at <= now) {
            // Refresh also picks up captures made through MCP or the copilot.
            self.history = Some(session.dtc_history());
            self.refresh_at = Some(now + Duration::from_secs(1));
        }
    }

    fn tools(
        &mut self,
        ui: &mut Ui,
        session: &Arc<Session>,
        vehicle_epoch: u64,
        controls: &mut DiagnosticsPanel,
    ) {
        let history = self.history.as_ref().and_then(|h| h.as_ref().ok());
        let target = history.and_then(|h| h.capture_target.clone());
        let name = history.map(|h| h.vehicle_name.clone()).unwrap_or_default();
        let blocked = history.and_then(|h| h.capture_unavailable);
        if self.prompt != target {
            self.prompt = None;
        }
        if let Some(target) = self.prompt.clone() {
            self.scan_prompt(ui, session, target);
        } else {
            let idle = self.running.is_none() && !controls.busy();
            ui.horizontal(|ui| {
                let scan = theme::primary_button("Scan DTCs…");
                if ui.add_enabled(target.is_some() && idle, scan).clicked() {
                    self.prompt = target;
                    self.mileage.clear();
                    self.note = None;
                }
                ui.colored_label(theme::GOOD, name);
                if let Some(reason) = blocked {
                    ui.weak(reason);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(self.running.is_none(), |ui| {
                        controls.buttons(ui, session, vehicle_epoch);
                    });
                });
            });
        }
        if self.running.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading active and stored codes…");
            });
        }
        match &self.note {
            Some(Ok(text)) => {
                ui.label(text);
            }
            Some(Err(error)) => {
                ui.colored_label(theme::BAD, error);
            }
            None => {}
        }
        controls.messages(ui, session);
    }

    fn scan_prompt(&mut self, ui: &mut Ui, session: &Arc<Session>, target: DtcTarget) {
        let mileage = match self.mileage.trim() {
            "" => Ok(None),
            text => text.replace(',', "").parse::<u64>().map(Some),
        };
        ui.horizontal(|ui| {
            ui.label("Mileage (optional)");
            let field = egui::TextEdit::singleline(&mut self.mileage)
                .hint_text("e.g. 123456")
                .desired_width(100.0);
            theme::text_field(ui, field);
            ui.weak("miles");
            let scan = theme::primary_button("Scan and save");
            if ui.add_enabled(mileage.is_ok(), scan).clicked() {
                let mut args = serde_json::json!(target);
                if let Ok(Some(miles)) = mileage {
                    args["mileage_mi"] = serde_json::json!(miles);
                }
                let (tx, rx) = mpsc::channel();
                let session = session.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(registry::call(&session, "capture_active_dtcs", &args, "ui"));
                });
                self.running = Some(rx);
                self.prompt = None;
            }
            if ui.button("Cancel scan").clicked() {
                self.prompt = None;
            }
            if mileage.is_err() {
                ui.colored_label(theme::BAD, "Enter whole miles or leave this blank.");
            }
        });
    }

    fn report_list(&mut self, ui: &mut Ui, history: &DtcHistory) {
        let reports = &history.reports;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong("Reports");
            ui.weak(format!("· {}", reports.len()));
        });
        let damaged = history.damaged_files.len();
        if damaged > 0 {
            ui.colored_label(theme::WARN, format!("Damaged report files: {damaged}"))
                .on_hover_text(history.damaged_files.join("\n"));
        }
        if reports.is_empty() {
            ui.weak("No saved DTC reports.");
            return;
        }
        let open = self.open_report(reports);
        egui::ScrollArea::vertical()
            .id_salt("dtc_reports")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut month = String::new();
                for (i, report) in reports.iter().enumerate() {
                    let this = local(report, "%B %Y");
                    if this != month {
                        ui.add_space(6.0);
                        ui.colored_label(theme::MUTED, &this);
                        ui.add_space(3.0);
                        month = this;
                    }
                    if report_row(ui, report, i == open) {
                        self.selected = Some(report.id.clone());
                        self.filter = Filter::All;
                        self.find.clear();
                        self.confirm_delete = None;
                    }
                }
            });
    }

    fn report(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        vehicle_id: &str,
        report: &DtcReport,
        before: Option<&DtcReport>,
    ) {
        self.report_title(ui, session, vehicle_id, report, before);
        let scan = Scan::new(report, before);
        ui.add_space(6.0);
        scan.counts(ui);
        match &report.stored {
            StoredScan::NotScanned => {
                ui.weak("Stored codes were not recorded in this older report.");
            }
            StoredScan::Unavailable { reason } => {
                ui.colored_label(theme::BAD, format!("Stored codes unavailable: {reason}"));
            }
            StoredScan::Read { .. } => {}
        }
        ui.add_space(6.0);
        if scan.all.is_empty() {
            ui.label("No codes found in this scan.");
        } else {
            self.filter_row(ui, &scan);
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt(("dtc_report", &report.id))
            .auto_shrink([false, false])
            .show(ui, |ui| self.code_list(ui, &scan));
    }

    /// When and where the scan was taken, and the Delete button.
    fn report_title(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        vehicle_id: &str,
        report: &DtcReport,
        before: Option<&DtcReport>,
    ) {
        ui.horizontal(|ui| {
            let title = RichText::new(local(report, "%b %-d, %Y, %-I:%M %p"));
            ui.label(title.size(16.0).strong());
            ui.weak(miles(report));
            ui.weak(format!("ECU {}", report.ecu_id));
            if report.source == DtcSource::Mock {
                ui.colored_label(theme::WARN, "Simulated scan");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !theme::confirm_delete(ui, &mut self.confirm_delete, &report.id, "Delete") {
                    return;
                }
                self.note = Some(match session.delete_dtc_report(vehicle_id, &report.id) {
                    Ok(()) => {
                        self.selected = before.map(|r| r.id.clone());
                        self.refresh_at = None;
                        Ok("Report deleted.".into())
                    }
                    Err(error) => Err(format!("Delete failed: {error}")),
                });
            });
        });
    }

    fn filter_row(&mut self, ui: &mut Ui, scan: &Scan) {
        ui.horizontal(|ui| {
            let find = egui::TextEdit::singleline(&mut self.find)
                .hint_text("Find a code or description")
                .desired_width(210.0);
            theme::text_field(ui, find);
            for (filter, label) in [
                (Filter::All, "All"),
                (Filter::Active, "Active"),
                (Filter::Stored, "Stored"),
                (Filter::New, "New"),
            ] {
                if filter == Filter::New && scan.before.is_none() {
                    continue;
                }
                let text = format!("{label} {}", scan.count(filter));
                ui.selectable_value(&mut self.filter, filter, text);
            }
        });
    }

    /// The codes that pass the filter, and those gone since the last scan.
    fn code_list(&self, ui: &mut Ui, scan: &Scan) {
        let find = self.find.to_lowercase();
        for &code in &scan.all {
            let text = format!("{code} {}", description(scan.report, code)).to_lowercase();
            if !scan.has(self.filter, code)
                || !find.split_whitespace().all(|word| text.contains(word))
            {
                continue;
            }
            let state = match (scan.active.contains(code), scan.stored.contains(code)) {
                (true, true) => ("Active + stored", theme::BAD),
                (true, false) => ("Active", theme::BAD),
                _ => ("Stored", theme::WARN),
            };
            let since = match scan.before.map(|b| had(b, code)) {
                Some(Some(true)) => ("Same", theme::MUTED),
                Some(Some(false)) => ("New", NEW),
                _ => ("", theme::MUTED),
            };
            code_row(ui, code, description(scan.report, code), state, since);
            freeze_frames(ui, scan.report, code);
            ui.separator();
        }
        if let StoredScan::Read {
            frame_error: Some(error),
            ..
        } = &scan.report.stored
        {
            ui.weak(format!("Freeze frame unavailable: {error}"));
        }
        if let Some(before) = scan.before
            && !scan.gone.is_empty()
            && self.filter == Filter::All
            && find.is_empty()
        {
            ui.add_space(6.0);
            ui.strong("Gone since last scan");
            for &code in &scan.gone {
                let none = ("", theme::MUTED);
                code_row(ui, code, description(before, code), none, none);
            }
        }
    }
}

/// A report's codes, compared with the scan before it.
struct Scan<'a> {
    report: &'a DtcReport,
    before: Option<&'a DtcReport>,
    active: BTreeSet<&'a str>,
    stored: BTreeSet<&'a str>,
    /// Active codes first.
    all: Vec<&'a str>,
    gone: Vec<&'a str>,
}

impl<'a> Scan<'a> {
    fn new(report: &'a DtcReport, before: Option<&'a DtcReport>) -> Self {
        let active: BTreeSet<_> = report.codes.iter().map(String::as_str).collect();
        let mut all: Vec<_> = codes(report).into_iter().collect();
        all.sort_by_key(|code| (!active.contains(code), *code));
        Self {
            report,
            before,
            active,
            stored: report.stored.codes().iter().map(String::as_str).collect(),
            all,
            gone: before.map(|b| gone(report, b)).unwrap_or_default(),
        }
    }

    fn has(&self, filter: Filter, code: &str) -> bool {
        match filter {
            Filter::All => true,
            Filter::Active => self.active.contains(code),
            Filter::Stored => self.stored.contains(code),
            Filter::New => self.before.and_then(|b| had(b, code)) == Some(false),
        }
    }

    fn count(&self, filter: Filter) -> usize {
        self.all.iter().filter(|c| self.has(filter, c)).count()
    }

    fn counts(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 24.0;
            let mut stat = |n: usize, label: &str, color: Color32| {
                ui.vertical(|ui| {
                    let ink = if n == 0 { theme::MUTED } else { color };
                    ui.label(RichText::new(n.to_string()).size(22.0).color(ink));
                    ui.weak(label);
                });
            };
            stat(self.count(Filter::Active), "Active", theme::BAD);
            stat(self.count(Filter::Stored), "Stored", theme::WARN);
            if self.before.is_some() {
                stat(self.count(Filter::New), "New since last scan", NEW);
                stat(self.gone.len(), "Gone since last scan", theme::GOOD);
            }
        });
    }
}

/// One saved scan in the list. True when clicked.
fn report_row(ui: &mut Ui, report: &DtcReport, open: bool) -> bool {
    let size = vec2(ui.available_width(), ROW_H);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if !ui.is_rect_visible(rect) {
        return response.clicked();
    }
    let fill = if open {
        ui.visuals().selection.bg_fill.gamma_multiply(0.6)
    } else if response.hovered() {
        ui.visuals().faint_bg_color
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 3.0, fill);
    let inner = rect.shrink2(vec2(8.0, 5.0));
    let stacked = Layout::top_down(Align::Min);
    let ui = &mut ui.new_child(UiBuilder::new().max_rect(inner).layout(stacked));
    let text = |text: RichText| Label::new(text).selectable(false).truncate();
    let total = codes(report).len();
    ui.horizontal(|ui| {
        ui.add(text(RichText::new(local(report, "%b %-d, %-I:%M %p"))));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(text(if total == 0 {
                RichText::new("No codes").color(theme::GOOD)
            } else {
                RichText::new(count(total, "code")).strong()
            }));
        });
    });
    let mut detail = miles(report);
    if total > 0 {
        let (active, stored) = (report.codes.len(), report.stored.codes().len());
        detail.push_str(&format!(" · {active} active"));
        if matches!(report.stored, StoredScan::Read { .. }) {
            detail.push_str(&format!(", {stored} stored"));
        }
    }
    ui.add(text(RichText::new(detail).size(12.0).color(theme::MUTED)));
    response.clicked()
}

fn code_row(
    ui: &mut Ui,
    code: &str,
    description: &str,
    state: (&str, Color32),
    since: (&str, Color32),
) {
    let gaps = 3.0 * ui.spacing().item_spacing.x;
    let rest = ui.available_width() - CODE_W - STATE_W - SINCE_W - gaps;
    ui.horizontal(|ui| {
        let mut cell = |width: f32, text: RichText| {
            let size = vec2(width.max(40.0), 20.0);
            let left = Layout::left_to_right(Align::Center);
            ui.allocate_ui_with_layout(size, left, |ui| {
                ui.set_min_width(size.x);
                ui.add(Label::new(text).truncate())
            })
            .inner
        };
        cell(CODE_W, RichText::new(code).monospace().size(14.0).strong());
        cell(rest, RichText::new(description)).on_hover_text(description);
        cell(STATE_W, RichText::new(state.0).color(state.1));
        cell(SINCE_W, RichText::new(since.0).color(since.1));
    });
}

fn freeze_frames(ui: &mut Ui, report: &DtcReport, code: &str) {
    let StoredScan::Read { frames, .. } = &report.stored else {
        return;
    };
    for f in frames.iter().filter(|f| f.code == code) {
        ui.horizontal(|ui| {
            ui.add_space(CODE_W + ui.spacing().item_spacing.x);
            ui.label(
                RichText::new(format!(
                    "Freeze frame: {} rpm, {} °C, {} km/h",
                    f.rpm, f.coolant_c, f.vehicle_speed_kph
                ))
                .color(theme::MUTED),
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(active: &[&str], stored: Option<&[&str]>) -> DtcReport {
        let own = |codes: &[&str]| codes.iter().map(|c| (*c).to_owned()).collect();
        DtcReport {
            stored: stored.map_or(StoredScan::NotScanned, |codes| StoredScan::Read {
                codes: own(codes),
                frames: vec![],
                frame_error: None,
            }),
            id: "1".into(),
            captured_at: 0,
            ecu_id: String::new(),
            mileage_mi: None,
            source: DtcSource::Mock,
            codes: own(active),
            descriptions: Default::default(),
        }
    }

    #[test]
    fn changes_are_claimed_only_when_the_scans_show_them() {
        let before = scan(&["P0171"], Some(&["P0171", "P0456"]));
        let now = scan(&["P0102"], Some(&["P0171"]));
        assert_eq!(had(&before, "P0102"), Some(false));
        assert_eq!(had(&before, "P0171"), Some(true));
        assert_eq!(gone(&now, &before), ["P0456"]);
        // without the stored codes, a missing code may still be stored
        let partial = scan(&["P0102"], None);
        assert_eq!(had(&partial, "P0171"), None);
        assert!(gone(&partial, &before).is_empty());
    }
}
