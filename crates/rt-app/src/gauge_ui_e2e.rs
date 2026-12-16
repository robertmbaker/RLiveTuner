use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Shape};
use rt_comms::worker::WorkerCommand;

use crate::{app::RtApp, session::Session, theme};

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn frame(ctx: &Context, app: &mut RtApp, events: Vec<Event>) -> FullOutput {
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1200., 960.))),
            events,
            ..Default::default()
        },
        |ui| app.draw_frame(ui),
    );
    out.textures_delta.clear();
    out
}

fn text<'a>(out: &'a FullOutput, target: &str) -> Option<&'a egui::epaint::TextShape> {
    out.shapes.iter().find_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == target && s.clip_rect.contains(t.pos) => Some(t),
        _ => None,
    })
}

fn click(ctx: &Context, app: &mut RtApp, label: &str) {
    let out = frame(ctx, app, vec![]);
    let t = text(&out, label).unwrap_or_else(|| panic!("{label:?} not visible"));
    let pos = Rect::from_min_size(t.pos, t.galley.rect.size()).center();
    for pressed in [true, false] {
        frame(
            ctx,
            app,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
}

fn drag(ctx: &Context, app: &mut RtApp, from: &str, to: &str) {
    let out = frame(ctx, app, vec![]);
    let point = |label| {
        let t = text(&out, label).unwrap_or_else(|| panic!("{label:?} not visible"));
        Rect::from_min_size(t.pos, t.galley.rect.size()).center()
    };
    let a = point(from);
    let b = point(to);
    let button = |pos, pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(ctx, app, vec![Event::PointerMoved(a), button(a, true)]);
    frame(ctx, app, vec![Event::PointerMoved(b)]);
    frame(ctx, app, vec![button(b, false)]);
}

#[test]
fn gauge_ui_adds_selected_channel_and_renders_fresh_alarm_then_stop() {
    let root = std::env::temp_dir().join(format!(
        "rt-gauge-ui-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let s = Session::start(60, None);
    let mut app = RtApp::new(Arc::clone(&s), "mock", "logger", "");
    *s.store_root.lock().unwrap() = root.clone();
    s.connect("mock").unwrap();
    until(|| s.worker.status.load().connected);
    let (channel, unit) = s
        .column_list()
        .into_iter()
        .find(|(name, _)| name == "RPM")
        .unwrap();
    s.command(WorkerCommand::ApplyParamSelection {
        names: vec![channel.clone(), "CLT".into()],
    });
    until(|| s.gauge_dashboard().is_ok_and(|v| v.choices.len() == 2));
    let ctx = Context::default();
    frame(&ctx, &mut app, vec![]);
    click(&ctx, &mut app, "Configure gauges");
    frame(&ctx, &mut app, vec![]);
    frame(&ctx, &mut app, vec![]);
    click(&ctx, &mut app, &format!("Add {channel} ({unit})"));
    drag(&ctx, &mut app, "Drag", "Drop a channel or tile here");
    click(&ctx, &mut app, "Save dashboard");
    let mut config = s.gauge_dashboard().unwrap().config;
    assert_eq!(config.gauges[0].channel, channel);
    assert_eq!(config.gauges[0].unit, unit);
    assert_eq!(config.gauges[1].channel, "CLT");
    assert!(std::fs::metadata(root.join("gauge-dashboard.json")).is_ok());
    config.gauges[0].high_critical = Some(1.);
    config.gauges[0].debounce_ms = 0;
    s.set_gauge_dashboard(config, None).unwrap();
    s.command(WorkerCommand::Start);
    until(|| s.gauge_dashboard().unwrap().readings[0].alarm_active);
    let out = frame(&ctx, &mut app, vec![]);
    let critical = text(&out, "Critical").unwrap();
    assert_eq!(critical.galley.job.sections[0].format.color, theme::BAD);
    assert!(text(&out, &unit).is_some());
    s.command(WorkerCommand::Stop);
    until(|| !s.worker.status.load().running);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(text(&out, "Critical").is_none());
    assert!(text(&out, "No fresh sample").is_some());
    let _ = std::fs::remove_dir_all(root);
}
