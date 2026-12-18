//! The Telemetry tab through the real app UI.

use std::time::{Duration, Instant};

use egui::{Context, Event, PointerButton, Pos2, RawInput, Rect, Shape};
use rt_comms::worker::WorkerCommand;

use crate::app::{RtApp, telemetry_ui::TelemView};
use crate::session::Session;

fn frame(ctx: &Context, app: &mut RtApp, events: Vec<Event>) -> egui::FullOutput {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1360.0, 890.0))),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    out
}

/// Screen areas of the visible texts that contain `needle`.
fn areas(out: &egui::FullOutput, needle: &str) -> Vec<Rect> {
    let mut found = Vec::new();
    for s in &out.shapes {
        if let Shape::Text(t) = &s.shape
            && t.galley.text().contains(needle)
        {
            found.push(
                t.galley
                    .rect
                    .translate(t.pos.to_vec2())
                    .intersect(s.clip_rect),
            );
        }
    }
    found.retain(|r| r.is_positive());
    found
}

fn click(ctx: &Context, app: &mut RtApp, at: Pos2) -> egui::FullOutput {
    for pressed in [true, false] {
        let button = Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(ctx, app, vec![Event::PointerMoved(at), button]);
    }
    frame(ctx, app, vec![])
}

fn press(ctx: &Context, app: &mut RtApp, text: &str) -> egui::FullOutput {
    let out = frame(ctx, app, vec![]);
    let area = *areas(&out, text)
        .first()
        .unwrap_or_else(|| panic!("no {text}"));
    click(ctx, app, area.center())
}

fn until(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < end, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn app(tag: &str) -> (std::sync::Arc<Session>, Context, RtApp, std::path::PathBuf) {
    let session = Session::start(30, None);
    let app = RtApp::new(session.clone(), "mock", "telemetry", "");
    let root = std::env::temp_dir().join(format!("rt-telem-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    *session.store_root.lock().unwrap() = root.clone();
    (session, Context::default(), app, root)
}

#[test]
fn pausing_holds_the_graphs_while_logging_continues() {
    let (session, ctx, mut app, root) = app("pause");
    session.connect("mock").unwrap();
    session.command(WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into()],
    });
    session.command(WorkerCommand::Start);
    until(|| session.history.lock().unwrap().len() > 20);
    press(&ctx, &mut app, "RPM");
    let out = press(&ctx, &mut app, "Pause");
    let held = |out: &egui::FullOutput| {
        out.shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(t) if t.galley.text().starts_with("Paused at") => {
                Some(t.galley.text().to_owned())
            }
            _ => None,
        })
    };
    let before = held(&out).expect("paused");
    let rows = session.history.lock().unwrap().len();
    until(|| session.history.lock().unwrap().len() > rows + 10);
    assert_eq!(held(&frame(&ctx, &mut app, vec![])), Some(before));
    let out = press(&ctx, &mut app, "Back to live");
    assert!(held(&out).is_none() && !areas(&out, "Latest values").is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_file_shows_values_under_the_pointer_and_lists_constants_once() {
    let (_session, ctx, mut app, root) = app("file");
    let path = root.join("pull.csv");
    let mut csv = String::from("sample,time,Boost [psi],Target Boost [psi],Idle Flag,Never\n");
    for i in 0..400 {
        csv += &format!("{i},{},{},{},1,\n", f64::from(i) / 10.0, i, 400 - i);
    }
    std::fs::write(&path, csv).unwrap();
    app.start_log_load(path);
    until(|| {
        frame(&ctx, &mut app, vec![]);
        app.log_data.is_some()
    });
    let out = frame(&ctx, &mut app, vec![]);
    assert!(
        areas(&out, "Never").is_empty(),
        "an empty column was listed"
    );
    let out = press(&ctx, &mut app, "All");
    assert_eq!(app.telem.graphs.0.len(), 3);
    assert!(!areas(&out, "Not changing · 1").is_empty());

    // both boost channels share a unit, so they can share a graph
    press(&ctx, &mut app, "+ Add");
    let out = frame(&ctx, &mut app, vec![]);
    let choice = areas(&out, "Target Boost").into_iter().next_back().unwrap();
    click(&ctx, &mut app, choice.center());
    assert_eq!(app.telem.graphs.0.len(), 2);

    // the window is 0 to 30 s; point at the middle of the plot
    let out = frame(&ctx, &mut app, vec![]);
    let lines: Vec<_> = out
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            Shape::Path(p) if p.points.len() > 100 => {
                Some((p.visual_bounding_rect(), p.stroke.color.clone()))
            }
            _ => None,
        })
        .collect();
    let lines: [_; 2] = lines.try_into().expect("two lines in one graph");
    assert_ne!(lines[0].1, lines[1].1, "both lines have one color");
    let lines = lines.map(|l| l.0);
    let at = Pos2::new(lines[0].center().x, lines[0].center().y);
    frame(&ctx, &mut app, vec![Event::PointerMoved(at)]);
    let out = frame(&ctx, &mut app, vec![]);
    let t = app.telem.cursor.expect("pointer time");
    assert!((14.0..16.0).contains(&t), "{t}");
    let shown = format!("{:.2} psi", (t * 10.0).floor());
    assert!(!areas(&out, &shown).is_empty(), "no {shown} at {t}");
    assert!(!areas(&out, &format!("Values at {t:.2} s")).is_empty());

    // the same graphs apply to the comparison of that file
    press(&ctx, &mut app, "Compare");
    assert!(app.telem.view == TelemView::Compare);
    until(|| !areas(&frame(&ctx, &mut app, vec![]), "target boost [psi]").is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn graph_layouts_are_saved_and_a_damaged_file_is_kept() {
    let (_session, ctx, mut app, root) = app("layouts");
    let boost = rt_comms::log_compare::Lane::from_header("Boost [psi]");
    app.telem.graphs.add(&boost);
    let out = press(&ctx, &mut app, "Graphs ▾");
    let label = areas(&out, "Save these graphs as")[0];
    click(&ctx, &mut app, label.left_bottom() + egui::vec2(40.0, 16.0));
    frame(&ctx, &mut app, vec![Event::Text("Pulls".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    let save = areas(&out, "Save").into_iter().next_back().unwrap();
    click(&ctx, &mut app, save.center());
    let file = root.join("graph_layouts.json");
    assert!(std::fs::read_to_string(&file).unwrap().contains("Pulls"));
    assert!(!areas(&frame(&ctx, &mut app, vec![]), "Graphs: Pulls").is_empty());

    // a new app reads it back
    let session = Session::start(30, None);
    let mut next = RtApp::new(session.clone(), "mock", "telemetry", "");
    *session.store_root.lock().unwrap() = root.clone();
    let ctx = Context::default();
    press(&ctx, &mut next, "Graphs ▾");
    press(&ctx, &mut next, "Pulls");
    assert!(next.telem.graphs.contains(&boost));

    std::fs::write(&file, "damaged").unwrap();
    let session = Session::start(30, None);
    let mut last = RtApp::new(session.clone(), "mock", "telemetry", "");
    *session.store_root.lock().unwrap() = root.clone();
    let ctx = Context::default();
    let out = press(&ctx, &mut last, "Graphs ▾");
    assert!(!areas(&out, "cannot be read").is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "damaged");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn status_bar_buttons_never_overlap() {
    let (session, ctx, mut app, root) = app("status");
    session.connect("mock").unwrap();
    session.command(WorkerCommand::Start);
    until(|| session.worker.status.load().running);
    for _ in 0..3 {
        frame(&ctx, &mut app, vec![]);
    }
    let out = frame(&ctx, &mut app, vec![]);
    let bottom: Vec<_> = ["Disconnect", "Stop", "Record", "27", "mock", "License"]
        .map(|t| {
            let mut all = areas(&out, t);
            all.retain(|r| r.top() > 850.0);
            (t, all.pop().unwrap_or_else(|| panic!("no {t}")))
        })
        .into();
    for (i, a) in bottom.iter().enumerate() {
        for b in &bottom[i + 1..] {
            assert!(!a.1.shrink(1.0).intersects(b.1), "{} covers {}", a.0, b.0);
        }
    }
    // the session buttons are in one place on every tab
    let buttons = ["Stop", "Record", "Add marker"];
    let at = |out: &egui::FullOutput| {
        buttons.map(|t| {
            let mut all = areas(out, t);
            all.retain(|r| r.top() > 850.0);
            all
        })
    };
    let here = at(&out);
    assert!(here.iter().all(|found| found.len() == 1));
    for tab in ["Vehicles", "Logger", "Editor", "Diagnostics", "SD LogCfg"] {
        press(&ctx, &mut app, tab);
        let out = frame(&ctx, &mut app, vec![]);
        for (a, b) in here.iter().zip(at(&out)) {
            assert_eq!(b.len(), 1, "{tab}");
            assert!((a[0].left() - b[0].left()).abs() < 1.0, "{tab}");
            assert!((a[0].top() - b[0].top()).abs() < 1.0, "{tab}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}
