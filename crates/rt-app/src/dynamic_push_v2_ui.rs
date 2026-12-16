use std::sync::Arc;

use crossbeam_channel::{Receiver, bounded};
use egui::{Id, ScrollArea, Ui};
use rt_agent::{hub::Session, registry};
use rt_core::{
    dynamic_push_v2::{MAX_FAST, MAX_SLOW},
    snapshot::WorkerStatus,
};
use serde_json::json;

#[derive(Clone, Default)]
struct Draft {
    connection_epoch: u64,
    catalog_mismatches: u64,
    catalog: Vec<(String, u8)>,
    base: Vec<(String, u8)>,
    selected: Vec<(String, u8)>,
    pending: Option<Receiver<Option<String>>>,
    error: Option<String>,
}

impl Draft {
    fn count(&self, hz: u8) -> u32 {
        self.selected.iter().filter(|(_, rate)| *rate == hz).count() as u32
    }
}

pub(crate) fn available(status: &WorkerStatus) -> bool {
    let push = &status.dynamic_push_v2;
    status.connected && push.capable && !push.catalog_mismatch && !push.available.is_empty()
}

fn draft_key() -> Id {
    Id::unique("logger_push_draft")
}

pub(crate) fn clear_draft(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove::<Draft>(draft_key()));
}

pub(crate) fn controls(
    ui: &mut Ui,
    session: &Arc<Session>,
    status: &WorkerStatus,
    filter: Option<&std::collections::HashSet<&str>>,
    reset_scroll: bool,
) {
    ui.heading("Push");
    let push = &status.dynamic_push_v2;
    let key = draft_key();
    let mut draft = ui
        .ctx()
        .data(|d| d.get_temp::<Draft>(key))
        .filter(|d| {
            d.connection_epoch == status.connection_epoch
                && d.catalog_mismatches == push.diagnostics.mismatched_capabilities
        })
        .unwrap_or_else(|| Draft {
            connection_epoch: status.connection_epoch,
            catalog_mismatches: push.diagnostics.mismatched_capabilities,
            ..Default::default()
        });
    if let Some(result) = draft.pending.as_ref().and_then(|rx| rx.try_recv().ok()) {
        draft.pending = None;
        draft.error = result;
    }
    if draft.catalog != push.available || (draft.pending.is_none() && draft.base != push.selected) {
        draft.catalog.clone_from(&push.available);
        draft.base.clone_from(&push.selected);
        draft.selected.clone_from(&push.selected);
        draft.selected.sort_unstable();
        draft.error = None;
    }
    ui.horizontal_wrapped(|ui| {
        if push.active {
            ui.label(format!(
                "Active · {}/{} fresh",
                push.fresh.len(),
                push.selected.len()
            ));
        } else {
            ui.label(if push.selected.is_empty() {
                "Off"
            } else if status.running {
                "Waiting for ECU samples"
            } else {
                "Staged (press Start)"
            });
        }
        if draft.pending.is_some() {
            ui.spinner();
        }
    });
    let editable = draft.pending.is_none();
    let mut applied = push.selected.clone();
    applied.sort_unstable();
    ui.horizontal(|ui| {
        let apply = ui
            .add_enabled(
                editable && draft.selected != applied,
                egui::Button::new("Apply Push"),
            )
            .on_hover_text(
                "Apply these rates. Push channels are also enabled for normal polling fallback.",
            );
        if apply.clicked() {
            let (tx, rx) = bounded(1);
            draft.pending = Some(rx);
            draft.error = None;
            let channels: Vec<_> = draft
                .selected
                .iter()
                .map(|(name, hz)| json!({"name": name, "hz": hz}))
                .collect();
            let ctx = ui.ctx().clone();
            let session = session.clone();
            std::thread::spawn(move || {
                let error = registry::call(
                    &session,
                    "set_dynamic_push_v2",
                    &json!({"channels": channels}),
                    "ui",
                )
                .err();
                let _ = tx.send(error);
                ctx.request_repaint();
            });
        }
        ui.label(format!(
            "20 Hz {}/{} · 100 Hz {}/{}",
            draft.count(20),
            MAX_SLOW,
            draft.count(100),
            MAX_FAST
        ));
    });
    if let Some(error) = draft.error.as_deref().or(push.error.as_deref()) {
        ui.colored_label(crate::theme::BAD, error);
    }
    let rows = ScrollArea::vertical()
        .id_salt("logger_push_rows")
        .auto_shrink([false, false]);
    let rows = if reset_scroll {
        rows.vertical_scroll_offset(0.0)
    } else {
        rows
    };
    rows.show(ui, |ui| {
        let mut visible = push
            .available
            .iter()
            .filter(|(name, _)| filter.is_none_or(|names| names.contains(name.as_str())))
            .peekable();
        if visible.peek().is_none() {
            ui.weak("No Push matches");
        }
        for (name, _) in visible {
            ui.push_id(name, |ui| {
                ui.horizontal(|ui| {
                    for (hz, cap, label) in [(20, MAX_SLOW, "20 Hz"), (100, MAX_FAST, "100 Hz")] {
                        let mut on = draft
                            .selected
                            .iter()
                            .any(|(n, rate)| n == name && *rate == hz);
                        let can_toggle =
                            editable && draft.pending.is_none() && (on || draft.count(hz) < cap);
                        if ui
                            .add_enabled(can_toggle, egui::Checkbox::new(&mut on, label))
                            .changed()
                        {
                            draft.selected.retain(|(n, _)| n != name);
                            if on {
                                draft.selected.push((name.clone(), hz));
                                draft.selected.sort_unstable();
                            }
                            draft.error = None;
                        }
                    }
                    ui.add_sized(
                        [ui.available_width(), 16.0],
                        egui::Label::new(name).truncate(),
                    )
                    .on_hover_text(name);
                })
            });
        }
    });
    ui.ctx().data_mut(|d| d.insert_temp(key, draft));
}
