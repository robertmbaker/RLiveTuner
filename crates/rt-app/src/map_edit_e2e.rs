use super::{RtApp, Session};
use egui::{Context, Event, Key, Pos2, RawInput, Rect, Shape};
use rt_agent::registry;
use serde_json::json;

fn fixture(tag: &str) -> (RtApp, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("rt-map-ui-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let rom = root.join("test.bin");
    let defs = root.join("test.xml");
    std::fs::write(&rom, b"TEST0001\x0a\x0a\x14\x1e\x28\x01\x02\x03\x04").unwrap();
    std::fs::write(&defs, r#"<rom><romid><xmlid>test</xmlid><internalidaddress>0</internalidaddress><internalidstring>TEST0001</internalidstring></romid><scaling name="scaled" units="psi" toexpr="x*2" frexpr="x/2" storagetype="uint8" endian="big"/><table name="Test Boost" type="1D" address="8" scaling="scaled"/>
    <table name="Test Surface" type="3D" address="9" scaling="scaled">
        <table name="Load" type="X Axis" elements="2" address="d" scaling="scaled"/>
        <table name="RPM" type="Y Axis" elements="2" address="f" scaling="scaled"/>
    </table></rom>"#).unwrap();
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

#[test]
fn surface_switch_commits_draft_and_displays_scaled_values() {
    let (mut app, root) = fixture("surface");
    let ctx = Context::default();
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(900., 600.), events, |ui| {
            let grid = app.grid_snapshot(1).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    let find = |app: &mut RtApp, name: &str| {
        frame(app, vec![])
            .into_iter()
            .find(|(s, _)| s == name)
            .unwrap()
            .1
    };
    for _ in 0..3 {
        frame(&mut app, vec![]);
    }
    let pos = find(&mut app, "20");
    click(&mut app, pos, frame);
    frame(&mut app, vec![Event::Text("32".into())]);
    let pos = find(&mut app, "3D Surface");
    click(&mut app, pos, frame);
    assert_eq!(app.grid_snapshot(1).unwrap().cell_eng, [32., 40., 60., 80.]);
    let surface = frame(&mut app, vec![]);
    assert!(surface.iter().any(|(s, _)| s == "80 psi"));
    assert!(!surface.iter().any(|(s, _)| s == "Revert table"));
    let center = Pos2::new(450., 350.);
    frame(&mut app, vec![Event::PointerMoved(center)]);
    frame(&mut app, vec![Event::Zoom(1.5)]);
    find(&mut app, "150%");
    let pos = find(&mut app, "Reset view");
    click(&mut app, pos, frame);
    find(&mut app, "100%");
    let pos = find(&mut app, "Grid");
    click(&mut app, pos, frame);
    find(&mut app, "32");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn surface_handles_flat_and_missing_samples() {
    let (app, root) = fixture("surface-values");
    let mut grid = app.grid_snapshot(1).unwrap();
    let ctx = Context::default();
    let mut view = super::map_surface::View::default();
    grid.cell_eng.fill(20.);
    grid.heat_max = 20.;
    for missing in 0..=4 {
        grid.cell_eng[..missing].fill(f64::NAN);
        if missing == 4 {
            grid.heat_min = f64::INFINITY;
            grid.heat_max = f64::NEG_INFINITY;
        }
        let out = paint(&ctx, egui::vec2(500., 400.), vec![], |ui| {
            view.draw(ui, &grid)
        });
        let mut triangles = 0;
        for shape in &out.shapes {
            if let Shape::Mesh(mesh) = &shape.shape {
                assert!(
                    mesh.vertices
                        .iter()
                        .all(|v| v.pos.is_finite() && v.color == super::map_grid_ui::heat_tint(0.5))
                );
                triangles += mesh.indices.len() / 3;
            }
        }
        assert_eq!(triangles, 2usize.saturating_sub(missing));
        assert_eq!(
            labels(&out)
                .iter()
                .any(|(s, _)| s == "No finite values to plot"),
            missing == 4
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn definitions_preference_round_trips_without_overwriting_other_settings() {
    let root = std::env::temp_dir().join(format!("rt-defs-pref-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.json");
    let read =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap();
    super::editor_ui::save_defs_path(&path, "SubaruDefs/subaru standard").unwrap();
    assert_eq!(
        super::default_defs_path(Some(&read())).as_deref(),
        Some("SubaruDefs/subaru standard")
    );
    let original = json!({"manager":{"last_vehicle":"demo"}, "editor":{"zoom": 2}});
    std::fs::write(&path, original.to_string()).unwrap();
    for selection in ["C:/Subaru Definitions", "C:/Subaru Definitions/demo.xml"] {
        super::editor_ui::save_defs_path(&path, selection).unwrap();
        assert_eq!(
            super::default_defs_path(Some(&read())).as_deref(),
            Some(selection)
        );
    }
    super::editor_ui::save_defs_path(&path, " ").unwrap();
    assert_eq!(read(), original);
    std::fs::write(&path, "{invalid").unwrap();
    assert!(super::editor_ui::save_defs_path(&path, "demo.xml").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{invalid");
    std::fs::remove_dir_all(root).unwrap();
}
