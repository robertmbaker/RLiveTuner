use super::super::Tab;
use super::*;
use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Shape};
use rt_agent::hub::Session;
use rt_comms::worker::assist::TrialStatus;
use rt_core::assist::{Cell, Report};
use std::sync::Arc;

struct Screen {
    ctx: Context,
    app: RtApp,
    width: f32,
}
impl Screen {
    fn new(width: f32) -> Self {
        let s = Session::start(30, None);
        let mut app = RtApp::new(s, "mock", "logger", "");
        app.ai_open = false;
        app.provider = None;
        let mut screen = Self {
            ctx: Context::default(),
            app,
            width,
        };
        screen.frame(vec![]);
        screen
    }
    fn frame(&mut self, events: Vec<Event>) -> FullOutput {
        let mut output = self.ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(self.width, 720.),
                )),
                events,
                ..Default::default()
            },
            |ui| self.app.draw_frame(ui),
        );
        output.textures_delta.clear();
        output
    }
    fn pos(&mut self, needle: &str) -> Option<Pos2> {
        self.frame(vec![])
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(t) if t.galley.text() == needle => {
                    let p = t.pos + t.galley.rect.center().to_vec2();
                    shape.clip_rect.contains(p).then_some(p)
                }
                _ => None,
            })
    }
    fn click(&mut self, needle: &str) {
        let pos = self
            .pos(needle)
            .unwrap_or_else(|| panic!("not visible: {needle} at {}", self.width));
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }]);
        }
        self.frame(vec![]);
    }
    fn set_phase(&self, phase: Phase) {
        self.app.session.worker.trial.store(Arc::new(TrialStatus {
            phase,
            id: "1".repeat(64),
            table: "MAF Sensor Scaling".into(),
            message: "Verify the ECU before continuing.".into(),
            deadline_us: 30_000_000,
            total: 1,
            ..Default::default()
        }));
    }
}

fn analysis() -> Analysis {
    Analysis {
        stage: "maf",
        profile: STAGES[2].name,
        source: "live",
        delay_ms: None,
        blocked: None,
        report: Report {
            rows: 31,
            stable: 30,
            median_trim_pct: Some(4.),
            ..Default::default()
        },
        proposal: Some(Review {
            id: "e".repeat(64),
            table: "MAF Sensor Scaling".into(),
            unit: "g/s",
            cap_pct: 1.,
            connection_epoch: 500,
            expires_us: 0,
            trial_seconds: 30,
            cells: vec![Cell {
                x: 0,
                y: 5,
                axis: 1.55,
                rpm: None,
                samples: 30,
                trim_pct: 4.,
                before: 10.,
                after: 10.09999,
                change_pct: 0.9999,
            }],
        }),
    }
}

#[test]
fn logger_navigation_and_global_revert_work_across_tabs() {
    for width in [1024., 1440.] {
        let mut screen = Screen::new(width);
        screen.click("Tune Assist");
        assert!(screen.app.assist.shown);
        assert!(screen.pos("Apply Poll profile").is_some());
        assert!(screen.pos("Analyze").is_some());
        screen.click("Setup");
        assert!(screen.app.logger_setup && !screen.app.assist.shown);
        screen.click("Live");
        assert!(!screen.app.logger_setup && !screen.app.assist.shown);
        screen.set_phase(Phase::Monitoring);
        for tab in [
            Tab::Logger,
            Tab::Telemetry,
            Tab::Manager,
            Tab::Editor,
            Tab::Patching,
            Tab::Diagnostics,
            Tab::LogCfg,
        ] {
            screen.app.tab = tab;
            screen.frame(vec![]);
            assert!(screen.pos("Revert now").is_some());
            assert!(screen.pos("Keep in RAM").is_some());
        }
        screen.set_phase(Phase::Unverified);
        assert!(screen.pos("RAM unverified").is_some());
        assert!(screen.pos("Verify / retry revert").is_some());
        assert!(screen.pos("Keep in RAM").is_none());
        assert!(screen.pos("Dismiss").is_none());
    }
}

#[test]
fn expired_proposal_is_inert_and_ai_explanation_is_a_private_draft() {
    let mut screen = Screen::new(1440.);
    screen.click("Tune Assist");
    screen.app.assist.stage = "maf";
    screen.app.assist.result = Some(analysis());
    assert!(screen.pos("Median trim +4.00%").is_some());
    assert!(screen.pos("1.550 V").is_some());
    screen.click("Approve RAM trial");
    assert!(screen.app.assist.action.is_none());
    assert_eq!(screen.app.session.worker.trial.load().phase, Phase::Idle);
    screen.click("Ask AI to explain");
    assert!(screen.app.ai_open && !screen.app.chat_busy);
    assert!(screen.app.chat_msgs.is_empty());
    let summary = screen.app.assist.explanation.as_ref().unwrap().to_string();
    assert!(summary.contains("MAF Sensor Scaling") && summary.contains("median_trim_pct"));
    for sensitive in [
        "proposal_id",
        "connection_epoch",
        "expires_us",
        "addresses",
        "path",
        &"e".repeat(64),
    ] {
        assert!(!summary.contains(sensitive));
    }
    assert!(screen.pos("Send").is_some());
    screen.click("Remove summary");
    assert!(screen.app.assist.explanation.is_none());
}

#[test]
fn csv_never_falls_through_to_live_and_source_switch_drops_old_evidence() {
    let mut screen = Screen::new(1180.);
    screen.click("Tune Assist");
    screen.app.assist.result = Some(analysis());
    screen.click("Telemetry CSV");
    assert!(screen.app.assist.result.is_none());
    screen.click("Analyze");
    assert!(screen.app.assist.analyzing.is_none() && screen.app.assist.result.is_none());
    assert!(screen.pos("Open a CSV in Telemetry first.").is_some());
    screen.click("Live log");
    screen.click("Analyze");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while screen.app.assist.analyzing.is_some() && std::time::Instant::now() < until {
        screen.frame(vec![]);
    }
    let report = screen.app.assist.result.as_ref().unwrap();
    assert_eq!(report.source, "live");
    assert!(report.proposal.is_none() && report.blocked.is_some());
}
