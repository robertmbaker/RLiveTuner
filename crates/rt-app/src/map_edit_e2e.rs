use super::{RtApp, Session};
use egui::{Context, Event, Key, Pos2, RawInput, Rect, Shape};
use rt_agent::registry;
use serde_json::json;

fn fixture(tag: &str) -> (RtApp, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("rt-map-ui-{tag}-{}", std::process::id()));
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
    let app = RtApp::new(s, "mock".into(), "editor".into(), "");
    (app, root)
}

fn paint(
    ctx: &Context,
    size: egui::Vec2,
    events: Vec<Event>,
    draw: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            focused: true,
            events,
            ..Default::default()
        },
        draw,
    );
    out.textures_delta.clear();
    out
}

fn labels(out: &egui::FullOutput) -> Vec<(String, Pos2)> {
    out.shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            Shape::Text(t) => Some((
                t.galley.text().to_owned(),
                t.galley.rect.translate(t.pos.to_vec2()).center(),
            )),
            _ => None,
        })
        .collect()
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    }
}

fn click(
    app: &mut RtApp,
    pos: Pos2,
    frame: impl Fn(&mut RtApp, Vec<Event>) -> Vec<(String, Pos2)>,
) {
    frame(app, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(app, vec![button(pos, pressed)]);
    }
}

#[test]
fn single_click_opens_only_a_separate_map() {
    let (mut app, root) = fixture("list");
    app.table_filter = "Boost".into();
    let popup = std::rc::Rc::new(std::cell::Cell::new(false));
    let captured = popup.clone();
    Context::set_immediate_viewport_renderer(move |_, mut vp| {
        let mut out = Context::default().run_ui(RawInput::default(), |ui| (vp.viewport_ui_cb)(ui));
        captured.set(
            out.shapes
                .iter()
                .any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text()=="20")),
        );
        out.textures_delta.clear();
    });
    let ctx = Context::default();
    ctx.set_embed_viewports(false);
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            app.draw_frame(ui)
        }))
    };
    for _ in 0..3 {
        frame(&mut app, vec![]);
    }

    let labels = frame(&mut app, vec![]);
    let pos = labels
        .iter()
        .find(|(s, _)| s == "Test Boost")
        .expect("map in list")
        .1;
    click(&mut app, pos, frame);
    let labels = frame(&mut app, vec![]);
    assert_eq!(app.open_maps, vec![0]);
    assert!(popup.get());
    assert!(!labels.iter().any(|(s, _)| s == "20" || s == "Revert table"));
    click(&mut app, pos, frame);
    assert_eq!(app.open_maps, vec![0]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn maximized_map_never_requests_a_resize() {
    let (mut app, root) = fixture("maximize");
    let ctx = Context::default();
    let mut input = RawInput::default();
    let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
    viewport.maximized = Some(true);
    viewport.inner_rect = Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1600., 960.)));
    input.screen_rect = viewport.inner_rect;
    let grid = app.grid_snapshot(0).unwrap();
    let mut out = ctx.run_ui(input, |ui| {
        app.map_grid(ui, &grid);
    });
    out.textures_delta.clear();
    assert!(
        !out.viewport_output
            .values()
            .flat_map(|v| &v.commands)
            .any(|cmd| matches!(cmd, egui::ViewportCommand::InnerSize(_))),
        "map requested a resize while maximized"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn click_type_and_commit_map_cell_across_repaints() {
    let (mut app, root) = fixture("edit");
    let ctx = Context::default();
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            let grid = app.grid_snapshot(0).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    for _ in 0..3 {
        frame(&mut app, vec![]);
    }
    for (before, input, key, expected) in [
        ("20", "42", Some(Key::Enter), "42"),
        ("42", "66", Some(Key::Escape), "42"),
        ("42", "84", None, "84"),
        ("84", "20", Some(Key::Tab), "20"),
    ] {
        let labels = frame(&mut app, vec![]);
        let pos = labels
            .iter()
            .find(|(s, _)| s == before)
            .expect("map cell")
            .1;
        click(&mut app, pos, frame);
        for c in input.chars() {
            frame(&mut app, vec![Event::Text(c.to_string())]);
            frame(&mut app, vec![]);
        }
        assert!(
            frame(&mut app, vec![]).iter().any(|(s, _)| s == input),
            "draft should replace the original and survive repaint"
        );
        if let Some(key) = key {
            for pressed in [true, false] {
                frame(
                    &mut app,
                    vec![Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: Default::default(),
                    }],
                );
            }
        } else {
            click(&mut app, Pos2::new(1200., 800.), frame);
        }
        frame(&mut app, vec![]);
        assert_eq!(app.grid_snapshot(0).unwrap().cell_txt[0], expected);
    }
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn both_scrollbars_reach_the_last_map_cell() {
    let (mut app, root) = fixture("scroll");
    let mut grid = app.grid_snapshot(0).unwrap();
    grid.sizex = 24;
    grid.sizey = 36;
    grid.cell_txt = vec!["20".into(); grid.sizex * grid.sizey];
    *grid.cell_txt.last_mut().unwrap() = "9999".into();
    let ctx = Context::default();
    ctx.all_styles_mut(|s| s.animation_time = 0.0);
    let size = egui::vec2(600., 500.);
    let mut frame = |events| paint(&ctx, size, events, |ui| app.map_grid(ui, &grid));
    for _ in 0..4 {
        frame(vec![]);
    }
    let out = frame(vec![]);
    let visible = |out: &egui::FullOutput| {
        out.shapes.iter().any(|cs| matches!(&cs.shape,Shape::Text(t) if t.galley.text()=="9999" && cs.clip_rect.contains_rect(t.galley.rect.translate(t.pos.to_vec2()))))
    };
    assert!(!visible(&out));
    let bars: Vec<_> = out
        .shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            Shape::Rect(r)
                if r.rect.width().min(r.rect.height()) < 12.
                    && r.rect.right() > size.x - 15.
                    && r.rect.bottom() > size.y - 15. =>
            {
                Some(r.rect)
            }
            _ => None,
        })
        .collect();
    for axis in 0..2 {
        let track = bars
            .iter()
            .filter(|r| r.size()[1 - axis] < 12.)
            .max_by(|a, b| a.size()[axis].total_cmp(&b.size()[axis]))
            .unwrap_or_else(|| panic!("missing scrollbar {axis}: {bars:?}"));
        let mut pos = track.center();
        pos[axis] = track.max[axis] - 1.;
        frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(vec![button(pos, pressed)]);
        }
    }
    let end = frame(vec![]);
    assert!(
        visible(&end),
        "last cell not visible after using both bars: {bars:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}
