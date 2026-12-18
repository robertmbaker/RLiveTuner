//! end-to-end Telemetry check through the REAL app UI code
//! (RtApp::draw_frame): connect the mock, start logging, click a parameter
//! NAME in the sidebar, and require the graph strip to replace the
//! "No graphs" hint. The user reported clicking names does nothing.

use egui::{Context, PointerButton, RawInput, Rect, Shape};
use rt_app::app::RtApp;
use rt_app::session::Session;

/// every text shape drawn this frame, as (text, rect) pairs
fn texts(out: &egui::FullOutput) -> Vec<(String, Rect)> {
    let mut v = Vec::new();
    for cs in &out.shapes {
        if let Shape::Text(ts) = &cs.shape {
            // galley.rect is LOCAL; the screen position is ts.pos + local
            let r = egui::Rect::from_min_size(ts.pos, ts.galley.rect.size());
            v.push((ts.galley.text().to_string(), r));
        }
    }
    v
}

fn find_text<'a>(out: &'a FullOutputAlias, needle: &str) -> Option<Rect> {
    let hits: Vec<Rect> = texts(out)
        .into_iter()
        .filter(|(t, _)| t == needle || t.contains(needle))
        .map(|(_, r)| r)
        .collect();
    hits.into_iter().next()
}

// tiny alias so the helper signature reads well
type FullOutputAlias = egui::FullOutput;

#[test]
fn telemetry_name_click_renders_graphs() {
    let session = Session::start(30, None);
    session.connect("mock").expect("connect mock");
    session.command(rt_comms::worker::WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "CLT".into()],
    });
    session.command(rt_comms::worker::WorkerCommand::Start);
    std::thread::sleep(std::time::Duration::from_millis(600));

    let mut app = RtApp::new(session, "mock".into(), "telemetry".into(), "");
    let ctx = Context::default();
    let mut input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    // frame 0: baseline. the hint must be there, no graphs yet
    let mut out0 = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out0.textures_delta.clear();
    let hint0 = find_text(&out0, "No graphs").is_some();
    let name = find_text(&out0, "RPM").expect("RPM name row visible");
    assert!(hint0, "expected 'No graphs' hint before selecting");
    // Telemetry lists ONLY logged params: CLT+RPM were selected, MapErr was not
    assert!(
        find_text(&out0, "CLT").is_some(),
        "logged param missing from Telemetry list"
    );
    assert!(
        find_text(&out0, "MapErr").is_none(),
        "Telemetry must not offer an unlogged param for graphing"
    );

    // tick the graph CHECKBOX just left of the name: move, press, release
    if std::env::var("TELEM_DEBUG").is_ok() {
        eprintln!("RPM text rect: {name:?}");
        for s in &out0.shapes {
            match &s.shape {
                egui::Shape::Rect(r)
                    if (r.rect.min.y - name.min.y).abs() < 24.0
                        && r.rect.min.x < name.min.x + 60.0 =>
                {
                    eprintln!("rect near row: {:?} fill={:?}", r.rect, r.fill);
                }
                egui::Shape::Text(t)
                    if {
                        let gr = egui::Rect::from_min_size(t.pos, t.galley.rect.size());
                        gr.center().y > name.min.y - 24.0
                            && gr.center().y < name.max.y + 24.0
                            && gr.min.x < name.min.x + 60.0
                    } =>
                {
                    let gr = egui::Rect::from_min_size(t.pos, t.galley.rect.size());
                    eprintln!("text near row: {:?} {:?}", gr, t.galley.text());
                }
                _ => {}
            }
        }
    }
    let pt = name.center();
    let mut out = out0;
    let evts: [Vec<egui::Event>; 4] = [
        vec![egui::Event::PointerMoved(pt)],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
        vec![egui::Event::PointerMoved(pt)],
    ];
    for ev in evts {
        input.events = ev;
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    input.events.clear();

    // the name click must have graphed RPM: hint gone + strip shapes present
    let hint_after = find_text(&out, "No graphs");
    // graph lines must be drawn in the graph panel (x > 700), not just
    // anywhere on screen: PathShape carries its points, bound them
    let has_line = out.shapes.iter().any(|cs| match &cs.shape {
        Shape::Path(p) if p.points.len() >= 10 => {
            let x_min = p.points.iter().map(|q| q.x).fold(f32::MAX, f32::min);
            let x_max = p.points.iter().map(|q| q.x).fold(f32::MIN, f32::max);
            // a series polyline spanning the graph panel (flat mock
            // values give y-range 0, so assert horizontal extent only)
            x_min > 700.0 && x_max - x_min > 100.0
        }
        _ => false,
    });
    assert!(
        hint_after.is_none(),
        "ticking the RPM checkbox did NOT graph it: hint text still present at {:?}",
        hint_after.map(|r| (r.min.x, r.min.y))
    );
    if std::env::var("TELEM_DEBUG").is_ok() {
        for cs in &out.shapes {
            if let Shape::Path(p) = &cs.shape {
                let xs: Vec<f32> = p.points.iter().map(|q| q.x).collect();
                let ys: Vec<f32> = p.points.iter().map(|q| q.y).collect();
                eprintln!(
                    "path n={} x=[{}..{}] y=[{}..{}]",
                    p.points.len(),
                    xs.iter().copied().fold(f32::MAX, f32::min),
                    xs.iter().copied().fold(f32::MIN, f32::max),
                    ys.iter().copied().fold(f32::MAX, f32::min),
                    ys.iter().copied().fold(f32::MIN, f32::max),
                );
            }
        }
    }
    assert!(has_line, "no line/path shapes drawn after graphing a param");
    drop(app);
}

/// same flow but with the real RomRaider defs loaded (392 columns) --
/// the configuration in the user's screenshot. A click on "Engine Load"
/// must graph it.
#[test]
fn telemetry_name_click_renders_graphs_with_defs() {
    let path = rt_core::loggerdef::find_logger_defs(std::path::Path::new(
        r"fixtures/SubaruDefs",
    ));
    let Some(path) = path else {
        eprintln!("defs repo not present; skipping");
        return;
    };
    let defs = rt_core::loggerdef::LoggerDef::load(&path).unwrap();
    let session = Session::start(30, Some(defs));
    session.connect("mock").expect("connect mock");
    std::thread::sleep(std::time::Duration::from_millis(500));
    // the worker upgrades the startup defs to the per-CAL MerpMod file
    // (~92 extra live params); wait for the corresponding column set
    let lg = rt_core::loggerdef::find_logger_defs_for_ecu(
        std::path::Path::new(r"fixtures/SubaruDefs"),
        "52125A5007",
        Some("A2TBAM16"),
        false,
    )
    .expect("per-CAL defs for mock ECU");
    let expect = lg
        .param_set_for_ecu("52125A5007", &rt_core::defs::builtin_param_set())
        .params
        .len();
    let settle = std::time::Instant::now() + std::time::Duration::from_millis(8000);
    while session.column_list().len() != expect && std::time::Instant::now() < settle {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(session.column_list().len(), expect, "defs must be active");
    // real def names come from the resolved column list: MerpMod defs
    // carry suffixes like '*' so hard-coded display names miss exactly
    let pick: Vec<String> = session
        .column_list()
        .iter()
        .filter(|(n, _)| n.contains("Engine Load") || n.contains("Coolant Temperature"))
        .take(4)
        .map(|(n, _)| n.clone())
        .collect();
    assert!(!pick.is_empty(), "defs yielded no selectable params");
    session.command(rt_comms::worker::WorkerCommand::ApplyParamSelection {
        names: pick.clone(),
    });
    session.command(rt_comms::worker::WorkerCommand::Start);
    std::thread::sleep(std::time::Duration::from_millis(500));

    let mut app = RtApp::new(session, "mock", "telemetry", "");
    let ctx = Context::default();
    let mut input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1100.0, 780.0),
        )),
        ..Default::default()
    };

    let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    let name = find_text(&out, &pick[0])
        .unwrap_or_else(|| panic!("{:?} row visible in Telemetry list", pick[0]));
    assert!(find_text(&out, "No graphs").is_some());

    let pt = name.center();
    for ev in [
        vec![egui::Event::PointerMoved(pt)],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
        vec![egui::Event::PointerMoved(pt)],
    ] {
        input.events = ev;
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }

    assert!(
        find_text(&out, "No graphs").is_none(),
        "defs mode: ticking the logged def param did NOT graph it"
    );
    // graph lines must be drawn in the graph panel (x > 700), not just
    // anywhere on screen: PathShape carries its points, bound them
    let has_line = out.shapes.iter().any(|cs| match &cs.shape {
        Shape::Path(p) if p.points.len() >= 10 => {
            let x_min = p.points.iter().map(|q| q.x).fold(f32::MAX, f32::min);
            let x_max = p.points.iter().map(|q| q.x).fold(f32::MIN, f32::max);
            // a series polyline spanning the graph panel (flat mock
            // values give y-range 0, so assert horizontal extent only)
            x_min > 700.0 && x_max - x_min > 100.0
        }
        _ => false,
    });
    assert!(
        has_line,
        "defs mode: no graph lines drawn in the graph panel"
    );
    // unlogged def params must not be offered in the Telemetry list
    assert!(
        find_text(&out, "Coolant Temperature").is_some(),
        "second logged param missing"
    );
}

// ---------------- bulk select/deselect (All / None) ----------------

/// move, press, release, settle: the app is redrawn every frame so
/// egui hit-tests the live widgets, as in the existing test above
fn click_at(
    ctx: &Context,
    input: &mut RawInput,
    app: &mut RtApp,
    pt: egui::Pos2,
) -> egui::FullOutput {
    let mut out = egui::FullOutput::default();
    for ev in [
        vec![egui::Event::PointerMoved(pt)],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
        vec![egui::Event::PointerMoved(pt)],
    ] {
        input.events = ev;
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    input.events.clear();
    out
}

/// graph series drawn in the graph panel (polylines spanning x>700)
fn series_count(out: &egui::FullOutput) -> usize {
    out.shapes
        .iter()
        .filter(|cs| match &cs.shape {
            Shape::Path(p) if p.points.len() >= 10 => {
                let x_min = p.points.iter().map(|q| q.x).fold(f32::MAX, f32::min);
                let x_max = p.points.iter().map(|q| q.x).fold(f32::MIN, f32::max);
                x_min > 700.0 && x_max - x_min > 100.0
            }
            _ => false,
        })
        .count()
}

#[test]
fn telemetry_all_none_graphs_every_logged_param() {
    let session = Session::start(30, None);
    session.connect("mock").expect("connect mock");
    session.command(rt_comms::worker::WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "CLT".into(), "Speed".into()],
    });
    session.command(rt_comms::worker::WorkerCommand::Start);
    std::thread::sleep(std::time::Duration::from_millis(800));

    let mut app = RtApp::new(session, "mock".into(), "telemetry".into(), "");
    let ctx = Context::default();
    let mut input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    assert!(
        find_text(&out, "No graphs").is_some(),
        "no graphs before bulk tick"
    );
    assert_eq!(series_count(&out), 0);

    // "All": every LOGGED param gets a lane
    let all = find_text(&out, "All").expect("All button on Telemetry sidebar");
    for _ in 0..3 {
        out = click_at(&ctx, &mut input, &mut app, all.center());
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    assert!(
        find_text(&out, "No graphs").is_none(),
        "All must start graphs"
    );
    // A channel that never changes is listed below the graphs instead.
    let constant = texts(&out)
        .iter()
        .find_map(|(t, _)| t.strip_prefix("Not changing \u{b7} ")?.parse().ok())
        .unwrap_or(0usize);
    assert_eq!(
        series_count(&out) + constant,
        3,
        "All must graph every logged param ({constant} constant)"
    );
    assert!(series_count(&out) >= 1);

    // "None": graphs clear, hint returns
    let none = find_text(&out, "None").expect("None button on Telemetry sidebar");
    for _ in 0..3 {
        out = click_at(&ctx, &mut input, &mut app, none.center());
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    assert_eq!(series_count(&out), 0, "None must clear all graphs");
    assert!(
        find_text(&out, "No graphs").is_some(),
        "hint must return after None"
    );
}

#[test]
fn logger_all_none_enables_every_column() {
    let session = Session::start(30, None);
    let s = session.clone();
    s.connect("mock").expect("connect mock");
    s.command(rt_comms::worker::WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "CLT".into()],
    });
    s.command(rt_comms::worker::WorkerCommand::Start);
    std::thread::sleep(std::time::Duration::from_millis(600));

    let mut app = RtApp::new(session, "mock".into(), "logger".into(), "");
    let ctx = Context::default();
    let mut input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    let on_count = || {
        let snap = s.worker.latest.load_full();
        snap.enabled.iter().filter(|&&v| v).count()
    };
    let total = s.column_list().len();
    assert!(total >= 3, "expected a real column set, got {total}");
    assert_eq!(on_count(), 2, "baseline selection must be RPM+CLT");

    let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    let menu = find_text(&out, "Poll \u{25be}").expect("Poll menu on the channel list");
    click_at(&ctx, &mut input, &mut app, menu.center());
    out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    let all = find_text(&out, "Poll all shown").expect("Poll all in the menu");
    click_at(&ctx, &mut input, &mut app, all.center());
    // worker applies the command on its own cadence; poll briefly
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
    while on_count() != total && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(on_count(), total, "All must enable every column");

    click_at(&ctx, &mut input, &mut app, menu.center());
    out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out.textures_delta.clear();
    let none = find_text(&out, "Poll none shown").expect("Poll none in the menu");
    click_at(&ctx, &mut input, &mut app, none.center());
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
    while on_count() != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        on_count(),
        0,
        "None must disable all Poll columns without applied Push"
    );
}
