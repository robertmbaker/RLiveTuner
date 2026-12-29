use std::time::{Duration, Instant};

use crate::{app::RtApp, session::Session};
use egui::{Context, FullOutput, Pos2, RawInput, Rect, Shape};
use rt_agent::registry;
use serde_json::json;

fn find(out: &FullOutput, label: &str) -> Option<Pos2> {
    out.shapes.iter().find_map(|cs| match &cs.shape {
        Shape::Text(ts) if ts.galley.text() == label => {
            Some(Rect::from_min_size(ts.pos, ts.galley.size()).center())
        }
        _ => None,
    })
}

#[test]
fn editor_compares_open_baseline_and_renders_signed_heat_delta() {
    let root = std::env::temp_dir().join(format!("rt-rom-ui-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let rom = root.join("test.bin");
    let defs = root.join("test.xml");
    std::fs::write(&rom, b"TEST0001\x0a").unwrap();
    std::fs::write(&defs, r#"<rom><romid><xmlid>test</xmlid><internalidaddress>0</internalidaddress><internalidstring>TEST0001</internalidstring></romid><scaling name="scaled" units="psi" toexpr="x*2" frexpr="x/2" storagetype="uint8" endian="big"/><table name="Test Boost" type="1D" address="8" scaling="scaled"/></rom>"#).unwrap();
    let s = Session::start(30, None);
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":rom,"defs_path":defs}),
        "ui",
    )
    .unwrap();
    registry::call(
        &s,
        "edit_map_cell",
        &json!({"name":"Test Boost","x":0,"y":0,"value":22}),
        "ui",
    )
    .unwrap();
    let mut app = RtApp::new(s, "mock", "editor", "");
    app.table_sel = Some(0);
    let ctx = Context::default();
    let mut frame = |events| {
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1360., 960.))),
                events,
                ..Default::default()
            },
            |ui| app.draw_frame(ui),
        );
        out.textures_delta.clear();
        out
    };
    let mut out = frame(vec![]);
    let mut click = |pt| {
        frame(vec![egui::Event::PointerMoved(pt)]);
        for pressed in [true, false] {
            frame(vec![egui::Event::PointerButton {
                pos: pt,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }]);
        }
        for _ in 0..4 {
            frame(vec![]);
        }
        frame(vec![])
    };
    let open = find(&out, "Compare ROM…").expect("Editor compare button");
    out = click(open);
    let run = find(&out, "Compare revisions").unwrap_or_else(|| {
        let labels: Vec<_> = out
            .shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                Shape::Text(ts) => Some(ts.galley.text()),
                _ => None,
            })
            .collect();
        panic!("comparison window not rendered: {labels:?}");
    });
    out = click(run);
    let until = Instant::now() + Duration::from_secs(3);
    while find(&out, "1 cell").is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
        out = click(Pos2::ZERO);
    }
    // The Editor selection must not open a table by itself.
    assert!(find(&out, "Select a table to see its data.").is_some());
    assert!(find(&out, "+2.000").is_none());
    let row = find(&out, "1 cell").expect("changed table in the list");
    out = click(row);
    let until = Instant::now() + Duration::from_secs(3);
    while find(&out, "+2.000").is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
        out = frame(vec![]);
    }
    let delta = find(&out, "+2.000").expect("signed engineering delta cell");
    assert!(out.shapes.iter().any(|cs| matches!(&cs.shape, Shape::Rect(r) if r.rect.contains(delta) && r.fill.r().saturating_sub(r.fill.b()) > 40)));
    std::fs::remove_dir_all(root).unwrap();
}
