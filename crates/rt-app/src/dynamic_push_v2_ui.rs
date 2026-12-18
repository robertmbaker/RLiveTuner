//! Push v2 choices on the Logger tab: how each channel is collected, and the
//! rate changes that wait for Apply.
use std::collections::BTreeSet;
use std::sync::Arc;

use crossbeam_channel::{Receiver, bounded};
use egui::{Color32, Ui};
use rt_agent::{hub::Session, registry};
use rt_comms::worker::WorkerCommand;
use rt_core::{
    dynamic_push_v2::{MAX_FAST, MAX_SLOW},
    snapshot::WorkerStatus,
};
use serde_json::json;

use crate::theme;

/// How a channel is collected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Push100,
    Push20,
    Poll,
}

impl Source {
    /// Display order of the groups.
    pub const ALL: [Self; 3] = [Self::Push100, Self::Push20, Self::Poll];

    pub fn label(self) -> &'static str {
        match self {
            Self::Push100 => "Push 100 Hz",
            Self::Push20 => "Push 20 Hz",
            Self::Poll => "Poll",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Self::Push100 => theme::PUSH_100,
            Self::Push20 => theme::PUSH_20,
            Self::Poll => theme::POLL,
        }
    }

    pub fn hz(self) -> Option<u8> {
        match self {
            Self::Push100 => Some(100),
            Self::Push20 => Some(20),
            Self::Poll => None,
        }
    }

    pub fn from_hz(hz: u8) -> Self {
        if hz == 100 {
            Self::Push100
        } else {
            Self::Push20
        }
    }
}

pub(crate) fn available(status: &WorkerStatus) -> bool {
    let push = &status.dynamic_push_v2;
    status.connected && push.capable && !push.catalog_mismatch && !push.available.is_empty()
}

/// The applied Push source of a channel, if any.
pub(crate) fn applied(status: &WorkerStatus, name: &str) -> Option<Source> {
    let selected = &status.dynamic_push_v2.selected;
    let (_, hz) = selected.iter().find(|(n, _)| n == name)?;
    Some(Source::from_hz(*hz))
}

/// How a channel chosen for Push reaches us now: it is polled while logging
/// runs and the ECU is not sending it.
pub(crate) fn pushed_now(status: &WorkerStatus, name: &str) -> Option<Source> {
    let source = applied(status, name)?;
    let fresh = status.dynamic_push_v2.fresh.iter().any(|n| n == name);
    Some(if status.running && !fresh {
        Source::Poll
    } else {
        source
    })
}

#[derive(Default)]
pub(crate) struct PushDraft {
    connection_epoch: u64,
    catalog_mismatches: u64,
    catalog: Vec<(String, u8)>,
    base: Vec<(String, u8)>,
    selected: Vec<(String, u8)>,
    /// applied Push channels to stop collecting altogether on Apply
    off: BTreeSet<String>,
    pending: Option<Receiver<Option<String>>>,
    error: Option<String>,
}

impl PushDraft {
    /// Follow the connection: the draft only survives while it still applies.
    pub fn sync(&mut self, status: &WorkerStatus) {
        let push = &status.dynamic_push_v2;
        let mismatches = push.diagnostics.mismatched_capabilities;
        if !available(status)
            || self.connection_epoch != status.connection_epoch
            || self.catalog_mismatches != mismatches
        {
            *self = Self {
                connection_epoch: status.connection_epoch,
                catalog_mismatches: mismatches,
                ..Self::default()
            };
        }
        if !available(status) {
            return;
        }
        if let Some(result) = self.pending.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.pending = None;
            self.error = result;
        }
        if self.catalog != push.available || (self.pending.is_none() && self.base != push.selected)
        {
            self.catalog.clone_from(&push.available);
            self.base.clone_from(&push.selected);
            self.undo();
        }
    }

    pub fn undo(&mut self) {
        self.selected.clone_from(&self.base);
        self.off.clear();
        self.error = None;
    }

    pub fn supports(&self, name: &str) -> bool {
        self.catalog.iter().any(|(n, _)| n == name)
    }

    pub fn source(&self, name: &str) -> Option<Source> {
        let (_, hz) = self.selected.iter().find(|(n, _)| n == name)?;
        Some(Source::from_hz(*hz))
    }

    /// True when Apply will stop collecting this channel.
    pub fn stops(&self, name: &str) -> bool {
        self.off.contains(name)
    }

    pub fn editable(&self) -> bool {
        self.pending.is_none()
    }

    pub fn has_room(&self, hz: u8) -> bool {
        self.count(hz) < if hz == 100 { MAX_FAST } else { MAX_SLOW }
    }

    /// Stage a rate, or with `None` no Push. `stop` also ends collection of a
    /// channel that is being pushed now; otherwise it falls back to Poll.
    pub fn set(&mut self, name: &str, hz: Option<u8>, stop: bool) {
        self.selected.retain(|(n, _)| n != name);
        self.off.remove(name);
        if let Some(hz) = hz {
            self.selected.push((name.to_owned(), hz));
        } else if stop && self.base.iter().any(|(n, _)| n == name) {
            self.off.insert(name.to_owned());
        }
        self.error = None;
    }

    pub fn rates(&self) -> impl Iterator<Item = &(String, u8)> {
        self.selected.iter()
    }

    fn count(&self, hz: u8) -> u32 {
        self.selected.iter().filter(|(_, rate)| *rate == hz).count() as u32
    }

    /// Channels whose Push rate differs from what the ECU was asked for.
    fn changes(&self) -> usize {
        let missing = |a: &[(String, u8)], b: &[(String, u8)]| {
            a.iter()
                .filter(|(n, hz)| !b.iter().any(|(m, rate)| n == m && hz == rate))
                .map(|(n, _)| n.clone())
                .collect::<BTreeSet<_>>()
        };
        let mut names = missing(&self.selected, &self.base);
        names.extend(missing(&self.base, &self.selected));
        names.len()
    }

    fn apply(&mut self, session: &Arc<Session>, ctx: &egui::Context) {
        let (tx, rx) = bounded(1);
        self.pending = Some(rx);
        self.error = None;
        let channels: Vec<_> = self
            .selected
            .iter()
            .map(|(name, hz)| json!({"name": name, "hz": hz}))
            .collect();
        let off = self.off.clone();
        let (ctx, session) = (ctx.clone(), session.clone());
        std::thread::spawn(move || {
            let error = registry::call(
                &session,
                "set_dynamic_push_v2",
                &json!({"channels": channels}),
                "ui",
            )
            .err();
            if error.is_none() {
                for name in off {
                    session.command(WorkerCommand::SetParamEnabled {
                        name,
                        enabled: false,
                    });
                }
            }
            let _ = tx.send(error);
            ctx.request_repaint();
        });
    }

    /// Unsent changes, the load they add up to, and the stream state.
    pub fn footer(&mut self, ui: &mut Ui, session: &Arc<Session>, status: &WorkerStatus) {
        let push = &status.dynamic_push_v2;
        let changes = self.changes();
        if changes > 0 || !self.editable() {
            egui::Frame::new()
                .fill(Color32::from_rgb(0x3A, 0x33, 0x20))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let s = if changes == 1 { "" } else { "s" };
                        ui.label(format!("{changes} Push change{s} not sent yet"));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !self.editable() {
                                ui.spinner();
                                return;
                            }
                            if ui.button("Undo").clicked() {
                                self.undo();
                            }
                            if ui
                                .add(theme::primary_button("Apply"))
                                .on_hover_text(
                                    "Send these rates to the ECU. Poll stays on as a fallback.",
                                )
                                .clicked()
                            {
                                self.apply(session, ui.ctx());
                            }
                        });
                    });
                });
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::BAD, error);
        } else if let Some(error) = &push.error {
            let text = format!("The ECU is not sending Push data, so it is polled. {error}");
            ui.add(egui::Label::new(egui::RichText::new(text).color(theme::BAD)).wrap());
        }
        // Each message carries up to three channels of one rate.
        let (fast, slow) = (self.count(100), self.count(20));
        let (fast_load, slow_load) = (fast.div_ceil(3) * 100, slow.div_ceil(3) * 20);
        let full = MAX_FAST.div_ceil(3) * 100 + MAX_SLOW.div_ceil(3) * 20;
        ui.horizontal(|ui| {
            ui.label("Push load");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{} messages/s", fast_load + slow_load));
            });
        });
        let (bar, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
        ui.painter().rect_filled(bar, 4.0, theme::BUTTON);
        let mut x = bar.left();
        for (load, source) in [(fast_load, Source::Push100), (slow_load, Source::Push20)] {
            let end = x + bar.width() * load as f32 / full as f32;
            let part =
                egui::Rect::from_min_max(egui::pos2(x, bar.top()), egui::pos2(end, bar.bottom()));
            ui.painter().rect_filled(part, 2.0, source.color());
            x = end;
        }
        ui.horizontal(|ui| {
            for (count, cap, hz) in [(fast, MAX_FAST, 100), (slow, MAX_SLOW, 20)] {
                let color = Source::from_hz(hz).color();
                ui.colored_label(color, format!("{count}/{cap} at {hz} Hz"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(if push.active {
                    format!(
                        "Active · {}/{} fresh",
                        push.fresh.len(),
                        push.selected.len()
                    )
                } else if push.selected.is_empty() {
                    "Push off".into()
                } else if status.running {
                    "Not streaming · polling".into()
                } else {
                    "Press Start to stream".into()
                });
            });
        });
        if !rt_core::dynamic_push_v2::has_expanded_catalog() {
            ui.colored_label(theme::WARN, "Only built-in Push channels are available.")
                .on_hover_text(format!(
                    "For the full list, put {} in {} and restart RLiveTuner.",
                    rt_core::dynamic_push_v2::CATALOG_FILE,
                    rt_agent::hub::app_dir().display()
                ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(selected: &[(&str, u8)]) -> WorkerStatus {
        let mut st = WorkerStatus {
            connected: true,
            connection_epoch: 1,
            ..Default::default()
        };
        st.dynamic_push_v2.capable = true;
        st.dynamic_push_v2.available = vec![("RPM".into(), 1), ("CLT".into(), 4)];
        st.dynamic_push_v2.selected = selected
            .iter()
            .map(|(n, hz)| ((*n).to_owned(), *hz))
            .collect();
        st
    }

    #[test]
    fn a_pushed_channel_reads_as_polled_until_its_data_arrives() {
        let mut st = status(&[("RPM", 100)]);
        assert_eq!(pushed_now(&st, "RPM"), Some(Source::Push100));
        st.running = true;
        assert_eq!(pushed_now(&st, "RPM"), Some(Source::Poll));
        st.dynamic_push_v2.fresh = vec!["RPM".into()];
        assert_eq!(pushed_now(&st, "RPM"), Some(Source::Push100));
        assert_eq!(pushed_now(&st, "CLT"), None);
    }

    #[test]
    fn draft_counts_changes_and_tells_stop_from_fallback() {
        let mut d = PushDraft::default();
        d.sync(&status(&[("RPM", 100)]));
        assert_eq!(d.changes(), 0);
        d.set("RPM", Some(20), false);
        assert_eq!((d.source("RPM"), d.changes()), (Some(Source::Push20), 1));
        d.set("RPM", None, false);
        assert!(!d.stops("RPM"), "back to Poll");
        d.set("RPM", None, true);
        assert!(d.stops("RPM"));
        d.set("CLT", Some(20), false);
        d.set("CLT", None, true);
        assert!(!d.stops("CLT"), "never applied, so nothing to stop");
        assert_eq!(d.changes(), 1);
        // The same status keeps the draft; a new connection drops it.
        d.sync(&status(&[("RPM", 100)]));
        assert_eq!(d.changes(), 1);
        let mut other = status(&[("RPM", 100)]);
        other.connection_epoch = 2;
        d.sync(&other);
        assert_eq!((d.source("RPM"), d.changes()), (Some(Source::Push100), 0));
        d.sync(&WorkerStatus::default());
        assert!(d.source("RPM").is_none() && !d.supports("RPM"));
    }
}
