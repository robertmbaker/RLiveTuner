use crate::{app::RtApp, session::Session};
use egui::{Context, Event, PointerButton, RawInput, Rect, Shape};

fn find(out: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
    out.shapes.iter().find_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == text => Some(t.pos + t.galley.rect.size() / 2.),
        _ => None,
    })
}

#[test]
fn offline_overlay_draws_b_dashed_and_switches_to_signed_delta() {
    let dir = std::env::temp_dir().join(format!("rlt-compare-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let paths: Vec<_> = ["one.csv", "two.csv", "three.csv"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let p = dir.join(name);
            std::fs::write(
                &p,
                format!(
                    "sample,time,Boost(psi)\n1,3,{}\n2,3.1,{}\n3,3.2,{}\n",
                    10 + i,
                    9 + 3 * i,
                    11 + i
                ),
            )
            .unwrap();
            p
        })
        .collect();
    let mut app = RtApp::new(
        Session::start(30, None),
        "mock".into(),
        "telemetry".into(),
        "",
    );
    app.start_log_overlay(paths);
    let ctx = Context::default();
    let frame = |app: &mut RtApp, events| {
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1450., 850.),
                )),
                events,
                ..Default::default()
            },
            |ui| app.draw_frame(ui),
        );
        out.textures_delta.clear();
        out
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let out = loop {
        let out = frame(&mut app, vec![]);
        if find(&out, "boost [psi]").is_some() {
            break out;
        }
        assert!(std::time::Instant::now() < deadline, "overlay never loaded");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(find(&out, "three.csv").is_some());
    let paths = |out: &egui::FullOutput| {
        out.shapes
            .iter()
            .filter(|s| matches!(&s.shape, Shape::Path(p) if !p.closed && p.points.len() == 3 && p.points[0].x > 700.0))
            .count()
    };
    // A and the third recording are solid lines. B is dashed.
    assert_eq!(paths(&out), 2);
    let dashes = |out: &egui::FullOutput| {
        let long = |p: &[egui::Pos2; 2]| p[0].x > 700.0 && p[0].x != p[1].x && p[0].y != p[1].y;
        out.shapes
            .iter()
            .filter(|s| matches!(&s.shape, Shape::LineSegment { points, .. } if long(points)))
            .count()
    };
    assert!(dashes(&out) > 10, "B is missing: {}", dashes(&out));
    let click = |app: &mut RtApp, pos| {
        for pressed in [true, false] {
            frame(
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
    };
    click(&mut app, find(&out, "A − B").expect("diff toggle"));
    let out = frame(&mut app, vec![]);
    assert!(find(&out, "A − B: boost [psi]").is_some());
    assert_eq!(paths(&out), 1);
    assert_eq!(dashes(&out), 0);
    click(
        &mut app,
        find(&out, "Session delta report").expect("report expander"),
    );
    let out = frame(&mut app, vec![]);
    assert!(find(&out, "Draft copilot narration").is_some());
    assert!(out.shapes.iter().any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text().starts_with("Peak boost A: 11.000 psi"))));
    std::fs::remove_dir_all(dir).unwrap();
}
