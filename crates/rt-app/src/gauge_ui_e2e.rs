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

fn press(ctx: &Context, app: &mut RtApp, pos: Pos2) {
    for pressed in [true, false] {
        let button = Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(ctx, app, vec![Event::PointerMoved(pos), button]);
    }
}

fn click(ctx: &Context, app: &mut RtApp, label: &str) {
    let out = frame(ctx, app, vec![]);
    let t = text(&out, label).unwrap_or_else(|| panic!("{label:?} not visible"));
    let pos = Rect::from_min_size(t.pos, t.galley.rect.size()).center();
    press(ctx, app, pos);
}

/// Where the gauges, right of the AI pane and channel list, show this text.
fn gauge_texts(out: &FullOutput, target: &str) -> Vec<Pos2> {
    let found = out.shapes.iter().filter_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == target && t.pos.x > 770.0 => Some(t.pos),
        _ => None,
    });
    found.collect()
}

#[test]
fn every_selected_channel_has_a_gauge_with_optional_limits() {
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
    let select = |names: &[&str]| {
        s.command(WorkerCommand::ApplyParamSelection {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        });
        until(|| {
            s.gauge_dashboard()
                .is_ok_and(|v| v.choices.len() == names.len())
        });
    };
    let names = ["CLT", "MAP", "RPM", "Speed", "IAT", "TPS", "Volts"];
    select(&names);
    let ctx = Context::default();
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    let at = names.map(|name| {
        let found = gauge_texts(&out, name);
        assert_eq!(found.len(), 1, "{name}");
        found[0]
    });
    // rows fill up from the left, and columns line up
    let per_row = at.iter().filter(|p| p.y == at[0].y).count();
    assert!((2..names.len()).contains(&per_row), "{per_row} in a row");
    for (i, p) in at.iter().enumerate() {
        assert_eq!(p.x, at[i % per_row].x);
        assert_eq!(p.y, at[i / per_row * per_row].y);
        assert!(p.x < 1200.0);
    }

    let source = gauge_texts(&out, "Poll")[0];
    let below = source - at[0];
    assert!(below.x.abs() < 1.0 && below.y > 30.0, "{below:?} from name");

    // limits are set by clicking the gauge
    press(&ctx, &mut app, at[2] + egui::vec2(4.0, 4.0));
    frame(&ctx, &mut app, vec![]);
    click(&ctx, &mut app, "Critical above");
    click(&ctx, &mut app, "Save limits");
    let mut config = s.gauge_dashboard().unwrap().config;
    assert_eq!(config.gauges.len(), 1);
    assert_eq!(config.gauges[0].channel, "RPM");
    assert_eq!(config.gauges[0].high_critical, Some(8000.));
    assert!(root.join("gauge-dashboard.json").is_file());
    let out = frame(&ctx, &mut app, vec![]);
    for name in names {
        assert_eq!(gauge_texts(&out, name).len(), 1, "{name} after saving");
    }
    assert_eq!(gauge_texts(&out, "—").len(), names.len(), "not logging yet");

    config.gauges[0].high_critical = Some(1.);
    config.gauges[0].debounce_ms = 0;
    s.set_gauge_dashboard(config, None).unwrap();
    s.command(WorkerCommand::Start);
    until(|| s.gauge_dashboard().unwrap().readings[0].alarm_active);
    until(|| gauge_texts(&frame(&ctx, &mut app, vec![]), "—").is_empty());
    let out = frame(&ctx, &mut app, vec![]);
    let critical = text(&out, "Critical").unwrap();
    assert_eq!(critical.galley.job.sections[0].format.color, theme::BAD);

    // the gauges follow the selection, whatever has limits
    select(&["CLT", "MAP"]);
    until(|| gauge_texts(&frame(&ctx, &mut app, vec![]), "RPM").is_empty());
    let out = frame(&ctx, &mut app, vec![]);
    assert_eq!(gauge_texts(&out, "MAP").len(), 1);

    s.command(WorkerCommand::Stop);
    until(|| !s.worker.status.load().running);
    let out = frame(&ctx, &mut app, vec![]);
    assert_eq!(gauge_texts(&out, "—").len(), 2, "blank when stopped");
    let _ = std::fs::remove_dir_all(root);
}
