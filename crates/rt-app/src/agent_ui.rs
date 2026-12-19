//! Agent chat and confirmations, in the collapsible left pane.

use crossbeam_channel::unbounded;
use egui::{Color32, Ui};
use serde_json::{Value, json};

use rt_agent::policy::Policy;
use rt_agent::registry;

use super::RtApp;
use crate::theme;

/// Paint `key value` as ONE unit: same line if the rest of the line
/// can hold the pair; if not, the WHOLE pair moves down together; key
/// and value only end up on different lines when even a full line of
/// the pane is too narrow for the pair. The NBSP between key and value
/// makes the joined label unbreakable at word level.
pub(super) fn kv(ui: &mut Ui, color: Color32, key: &str, value: &str) {
    let joined = format!("{key}\u{A0}{value}");
    let font = ui.style().text_styles[&egui::TextStyle::Body].clone();
    let w = ui
        .painter()
        .layout_no_wrap(joined.clone(), font, color)
        .size()
        .x;
    if w <= ui.available_width() {
        ui.colored_label(color, joined);
    } else {
        // pair cannot share the rest of this line — try the full next line
        ui.end_row();
        if w <= ui.available_width() {
            ui.colored_label(color, joined);
        } else {
            // pane too small even alone: only now split key from value
            ui.colored_label(color, format!("{key} {value}"));
        }
    }
}

impl RtApp {
    /// Keep settings in `config`, and restore the pane state from it.
    pub fn use_settings(&mut self, config: std::path::PathBuf) {
        self.ai_open = std::fs::read(&config)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|c| c["ai_pane"]["open"].as_bool())
            .unwrap_or(true);
        self.config_path = Some(config);
    }

    pub(super) fn set_ai_open(&mut self, open: bool) {
        if self.ai_open == open {
            return;
        }
        self.ai_open = open;
        if let Some(path) = &self.config_path
            && let Err(e) =
                super::editor_ui::save_setting(path, "ai_pane", "open", Some(json!(open)))
        {
            log::warn!("AI pane state not saved: {e}");
        }
    }

    /// Tab-bar button for the pane. While the pane is hidden it counts the
    /// agent actions that are waiting for Approve or Deny.
    pub(super) fn ai_toggle(&mut self, ui: &mut Ui) {
        let waiting = self.session.pending.lock().unwrap().len();
        let (text, hover) = if self.ai_open {
            (egui::RichText::new("« AI"), "Hide the AI pane")
        } else if waiting > 0 {
            (
                egui::RichText::new(format!("» AI · {waiting} to approve")).color(theme::WARN),
                "The agent is waiting for your approval. Show the AI pane",
            )
        } else {
            (egui::RichText::new("» AI"), "Show the AI pane")
        };
        if ui.button(text).on_hover_text(hover).clicked() {
            self.set_ai_open(!self.ai_open);
        }
    }

    /// Drain async chat replies, also while the pane is hidden.
    pub(super) fn poll_chat(&mut self) {
        while let Ok(r) = self.chat_rx.try_recv() {
            self.chat_busy = false;
            let text = match r {
                Ok(t) => t,
                Err(e) => format!("[provider error] {e}"),
            };
            self.chat_msgs
                .push(json!({"role": "assistant", "content": text}));
        }
    }

    pub(super) fn ai_tab(&mut self, ui: &mut Ui) {
        self.policy_row(ui);
        ui.separator();
        if !self.session.pending.lock().unwrap().is_empty() {
            egui::ScrollArea::vertical()
                .id_salt("agent_approvals")
                .max_height((ui.available_height() * 0.52).max(90.))
                .show(ui, |ui| self.approval_cards(ui));
        }
        self.transcript(ui);
        ui.separator();
        self.composer(ui);
    }

    /// Action-tool policy picker + MCP status (wrapped: the pane is narrow
    /// and a plain horizontal row overflowed into overlap).
    fn policy_row(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label("agent policy:");
            let cur = self.session.policy();
            for (pol, label) in [
                (Policy::ReadOnly, "read-only"),
                (Policy::Confirm, "confirm"),
                (Policy::Unattended, "unattended"),
            ] {
                if ui.selectable_label(cur == pol, label).clicked() {
                    self.session.set_policy(pol);
                }
            }
            // each status is ONE label — key and value can never land
            // on different lines unless the pane is too narrow for the
            // whole pair (a right_to_left sub-layout here used to
            // overlap the MCP label instead of wrapping)
            let port = self
                .session
                .mcp_port
                .load(std::sync::atomic::Ordering::Relaxed);
            kv(ui, theme::MUTED, "MCP:", &format!("127.0.0.1:{port}"));
            match self.provider.as_ref() {
                Some(p) => kv(ui, theme::GOOD, "model:", &p.model),
                None => kv(ui, theme::WARN, "offline:", "RLIVETUNER_AI_KEY unset"),
            }
        });
    }

    /// Agent actions waiting for Approve or Deny.
    fn approval_cards(&mut self, ui: &mut Ui) {
        let waiting: Vec<(u64, String, Value)> = self
            .session
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.id, c.tool.clone(), c.args.clone()))
            .collect();
        for (id, tool, args) in waiting {
            let frame = egui::Frame::new()
                .fill(Color32::from_rgb(0x2D, 0x24, 0x14))
                .inner_margin(egui::Margin::same(6));
            frame.show(ui, |ui| {
                // key+value as one label per line: the long args JSON
                // gets the full pane width instead of overflowing, and
                // the buttons never collide with either
                ui.colored_label(theme::WARN, format!("agent requests: {tool}"));
                let valid = if tool == rt_agent::tune_assist::REQUEST {
                    let review = rt_agent::tune_assist::review(
                        &self.session,
                        args["proposal_id"].as_str().unwrap_or(""),
                    );
                    if let Some(p) = review {
                        super::tune_assist_ui::review_details(ui, &p);
                        self.session.policy() != Policy::ReadOnly
                    } else {
                        ui.colored_label(
                            theme::WARN,
                            "Expired or superseded. Deny and analyze fresh data.",
                        );
                        false
                    }
                } else if matches!(
                    tool.as_str(),
                    rt_agent::tune_assist::REVERT | rt_agent::tune_assist::ACCEPT
                ) {
                    let t = self.session.worker.trial.load();
                    let matching =
                        Some(t.id.as_str()) == args["proposal_id"].as_str() && t.blocks_commit();
                    if matching {
                        ui.label(format!(
                            "{} · {}/{} cells improved",
                            t.table, t.validated, t.total
                        ));
                        ui.label(&t.message);
                    } else {
                        ui.colored_label(
                            theme::WARN,
                            "Trial ended or replaced. Deny this request.",
                        );
                    }
                    matching
                        && (tool == rt_agent::tune_assist::REVERT
                            || t.ready && self.session.policy() != Policy::ReadOnly)
                } else {
                    ui.colored_label(theme::MUTED, args.to_string());
                    true
                };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(valid, egui::Button::new("Approve"))
                        .clicked()
                    {
                        self.approve(id);
                    }
                    if ui.button("Deny").clicked() {
                        if tool == rt_agent::tune_assist::REQUEST {
                            rt_agent::tune_assist::dismiss(
                                &self.session,
                                args["proposal_id"].as_str().unwrap_or(""),
                            );
                        }
                        self.session.take_confirmation(id, false);
                    }
                });
            });
        }
    }

    /// Run a waiting agent action in the background.
    fn approve(&self, id: u64) {
        let Some(c) = self.session.take_confirmation(id, true) else {
            return;
        };
        let s = self.session.clone();
        std::thread::spawn(move || match registry::run_approved(&s, &c.tool, &c.args) {
            Ok(v) => log::info!("approved agent action {} -> ok: {v}", c.tool),
            Err(e) => log::warn!("approved agent action {} failed: {e}", c.tool),
        });
    }

    /// The chat so far. Its height is capped so the composer row below stays
    /// visible (an uncapped auto_shrink ScrollArea claims the whole remaining
    /// pane and clips the input row off-screen).
    fn transcript(&self, ui: &mut Ui) {
        let composer_h = if self.assist.explanation.is_some() {
            128.0
        } else {
            64.0
        };
        egui::ScrollArea::vertical()
            .id_salt("chat_scroll")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height((ui.available_height() - composer_h).max(80.0))
            .show(ui, |ui| {
                for m in &self.chat_msgs {
                    let content = m["content"].as_str().unwrap_or("");
                    match m["role"].as_str() {
                        Some("user") => {
                            ui.colored_label(theme::ACCENT, format!("you: {content}"));
                        }
                        Some("assistant") => {
                            ui.label(content);
                        }
                        _ => {}
                    }
                }
                if self.chat_busy {
                    ui.colored_label(
                        theme::MUTED,
                        "thinking… (tool rounds run against the same registry the MCP server serves)",
                    );
                }
            });
    }

    fn composer(&mut self, ui: &mut Ui) {
        if self.assist.explanation.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.weak("Send includes the Tune Assist summary. Tools off.");
                if ui.button("Remove summary").clicked() {
                    self.assist.explanation = None;
                }
            });
        }
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 130.0).max(120.0);
            let re = ui.add_sized(
                [w, 22.0],
                egui::TextEdit::singleline(&mut self.chat_input)
                    .hint_text("ask about logs, params, or tuning…"),
            );
            let label = if self.chat_busy { "…" } else { "Send" };
            let send = ui.button(label).clicked()
                || (re.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if send && !self.chat_busy && !self.chat_input.trim().is_empty() {
                self.send_chat();
            }
        });
    }

    /// Ask the model in the background; `poll_chat` picks the reply up.
    fn send_chat(&mut self) {
        let text = std::mem::take(&mut self.chat_input);
        let explanation = self.assist.explanation.take();
        self.chat_msgs
            .push(json!({"role": "user", "content": text}));
        let Some(p) = self.provider.clone() else {
            self.chat_msgs.push(json!({"role": "assistant", "content":
                "no model configured: set RLIVETUNER_AI_KEY (and optionally RLIVETUNER_AI_BASE / RLIVETUNER_AI_MODEL), \
                 or an ai:{base_url,model} block in %APPDATA%\\RLiveTuner\\config.json (keyless local servers OK). \
                 External agents can already drive the app over MCP on the tool registry."}));
            return;
        };
        self.chat_busy = true;
        let s = self.session.clone();
        let mut msgs = self.chat_msgs.clone();
        let (tx, rx) = unbounded();
        self.chat_rx = rx;
        std::thread::spawn(move || {
            let out = if let Some(summary) = explanation {
                p.explain_tune(&text, &summary)
            } else {
                p.chat(&s, &mut msgs)
            };
            let _ = tx.send(out);
        });
    }
}
