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
    </table>
    <scaling name="switch" storagetype="bloblist"><data name="Disabled" value="0A14"/><data name="Enabled" value="0008"/></scaling>
    <scaling name="tiny" storagetype="uint16" toexpr="x/1000000" frexpr="x*1000000"/>
    <table name="Limits" category="Static" type="2D" address="d" scaling="tiny">
        <table type="Static Y Axis" elements="2"><data>On Above</data><data>Off Below</data></table>
    </table>
    <table name="Switch" category="Static" type="1D" address="9" scaling="switch"/>
    <table name="Thresholds" category="Static" type="2D" address="d" scaling="tiny">
        <table type="Static X Axis" elements="2"><data>High</data><data>Low</data></table>
    </table>
    </rom>"#).unwrap();
    let s = Session::start(30, None);
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":rom,"defs_path":defs}),
        "ui",
    )
    .unwrap();
    let app = RtApp::new(s, "mock", "editor", "");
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
    assert!(!labels.iter().any(|(s, _)| s == "20" || s == "Revert ▼"));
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
fn step_menu_sets_the_nudge_and_trace_step() {
    let (mut app, root) = fixture("step");
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            let grid = app.grid_snapshot(0).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    let press = |app: &mut RtApp, label: &str| {
        frame(app, vec![]);
        let labels = frame(app, vec![]);
        let pos = labels.iter().find(|(s, _)| s == label).expect(label).1;
        click(app, pos, frame);
        frame(app, vec![]);
    };
    let cell = |app: &RtApp| app.grid_snapshot(0).unwrap().cell_txt[0].clone();
    app.sel.insert(0, (0, 0, 0, 0));
    for (place, button, expected) in [
        (None, "+", "22"), // starts at Finest: this table stores steps of 2
        (Some("10"), "+", "32"),
        (None, "−", "22"),
        (Some("Finest"), "−", "20"),
        (Some("10"), "+", "30"),
    ] {
        if let Some(place) = place {
            press(&mut app, "Step ▼");
            press(&mut app, place);
        }
        press(&mut app, button);
        assert_eq!(
            cell(&app),
            expected,
            "{place:?} {button}: {}",
            app.editor_note
        );
    }
    // a typed step below what the table stores says so
    app.sel.insert(0, (0, 0, 0, 0));
    let grid = app.grid_snapshot(0).unwrap();
    app.edit_step.insert((0, 0), "0.1".into());
    app.step_selection(&grid, 1.0);
    assert_eq!(cell(&app), "30");
    assert!(
        app.editor_note.contains("changed nothing"),
        "{}",
        app.editor_note
    );

    app.trace_cells.insert(0, (0, 0));
    let grid = app.grid_snapshot(0).unwrap();
    for (step, expected) in [
        ("4", "34"),
        ("", "34"),
        ("-4", "34"),
        ("inf", "34"),
        ("x", "34"),
    ] {
        app.edit_step.insert((0, 0), step.into());
        app.trace_bump(&grid, 1.0);
        assert_eq!(cell(&app), expected, "trace step {step:?}");
        if step != "4" {
            app.step_selection(&grid, 1.0);
            assert_eq!(cell(&app), expected, "+ step {step:?}");
            assert!(app.editor_note.contains("above 0"), "{}", app.editor_note);
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn starting_step_fits_the_table() {
    let (app, root) = fixture("default-step");
    let mut grid = app.grid_snapshot(0).unwrap();
    assert_eq!(grid.resolution, Some(2.0));
    for (max, resolution, want) in [
        (0.651, Some(0.0001), "0.01"), // VE
        (20.0, Some(0.01), "0.1"),     // boost
        (45.0, Some(0.35), "Finest"),  // timing stored in coarse steps
        (100.0, Some(0.4), "1"),
        (7000.0, Some(1.0), "100"),
        (500_000.0, None, "100"),
        (0.0004, None, "Finest"),
        (0.0, Some(1.0), "Finest"),
        (f64::NAN, Some(1.0), "Finest"),
    ] {
        grid.cell_eng = vec![-max / 2.0, max];
        grid.resolution = resolution;
        assert_eq!(
            super::map_grid_ui::default_step(&grid),
            want,
            "{max} {resolution:?}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn toolbar_applies_blends_and_reverts() {
    let (mut app, root) = fixture("toolbar");
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            let grid = app.grid_snapshot(1).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    let press = |app: &mut RtApp, label: &str| {
        frame(app, vec![]);
        let labels = frame(app, vec![]);
        let pos = labels.iter().find(|(s, _)| s == label).expect(label).1;
        click(app, pos, frame);
        frame(app, vec![]);
    };
    let cells = |app: &RtApp| app.grid_snapshot(1).unwrap().cell_eng;
    assert_eq!(cells(&app), [20., 40., 60., 80.]);
    app.sel.insert(1, (0, 0, 0, 1));
    app.op_value = "10".into();
    press(&mut app, "Apply");
    assert_eq!(cells(&app), [10., 10., 60., 80.]);
    press(&mut app, "Set to");
    press(&mut app, "Multiply by");
    app.op_value = "2".into();
    press(&mut app, "Apply");
    assert_eq!(cells(&app), [20., 20., 60., 80.]);
    press(&mut app, "Revert ▼");
    press(&mut app, "Selected cells");
    assert_eq!(cells(&app), [20., 40., 60., 80.]);
    app.sel.insert(1, (0, 0, 0, 0));
    press(&mut app, "Blend ▼");
    press(&mut app, "Area"); // average of the right and lower neighbours
    assert_eq!(cells(&app), [50., 40., 60., 80.]);
    press(&mut app, "Revert ▼");
    press(&mut app, "Whole table");
    assert_eq!(cells(&app), [20., 40., 60., 80.]);
    std::fs::remove_dir_all(root).unwrap();
}

/// Publish axis readings for "Test Surface" as if sampled `age` ago.
fn publish_axes(app: &RtApp, load: f64, rpm: f64, age: std::time::Duration) {
    *app.session.columns.lock().unwrap() = vec![
        ("Load".into(), String::new()),
        ("RPM".into(), String::new()),
    ];
    let worker = &app.session.worker;
    worker
        .latest
        .store(std::sync::Arc::new(rt_core::snapshot::ParamSnapshot {
            t_micros: worker.markers.now_micros() - age.as_micros() as i64,
            values: vec![load, rpm],
            ..Default::default()
        }));
}

#[test]
fn trace_edits_only_the_live_cell_of_its_own_table() {
    let (mut app, root) = fixture("trace");
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let draw = |app: &mut RtApp, ti: usize, events| {
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            let grid = app.grid_snapshot(ti).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    let press_up = |app: &mut RtApp, ti: usize| {
        draw(app, ti, vec![]);
        let labels = draw(app, ti, vec![]);
        let pos = labels.iter().find(|(s, _)| s == "▲").unwrap().1;
        click(app, pos, |app, events| draw(app, ti, events));
    };
    let cells = |app: &RtApp, ti: usize| app.grid_snapshot(ti).unwrap().cell_txt;
    let now = std::time::Duration::ZERO;
    let grid = app.grid_snapshot(1).unwrap();
    let (load, rpm) = (grid.x_eng[1], grid.y_eng[1]);
    let (single, surface) = (cells(&app, 0), cells(&app, 1));
    app.tracing = true;
    app.edit_step.insert((0, 0), "2".into());
    app.edit_step.insert((1, 0), "2".into());

    // the live cell is [1,1]: only that cell moves
    publish_axes(&app, load, rpm, now);
    press_up(&mut app, 1);
    let mut want = surface.clone();
    want[3] = format!("{}", surface[3].parse::<i64>().unwrap() + 2);
    assert_eq!(cells(&app, 1), want, "{}", app.editor_note);

    // another open table has no live axes and must not borrow that cursor
    publish_axes(&app, load, rpm, now);
    press_up(&mut app, 0);
    assert_eq!(cells(&app, 0), single);
    let other = app.grid_snapshot(0).unwrap();
    app.trace_bump(&other, 1.0);
    assert_eq!(cells(&app, 0), single);

    // unlogged (NaN) or old readings give no cursor and edit nothing
    for (load, rpm, age) in [
        (f64::NAN, rpm, now),
        (load, f64::NAN, now),
        (load, rpm, std::time::Duration::from_secs(5)),
    ] {
        publish_axes(&app, load, rpm, age);
        press_up(&mut app, 1);
        assert_eq!(cells(&app, 1), want, "{load} {rpm} {age:?}");
        assert!(!app.trace_cells.contains_key(&1));
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// The 2x2 uint8 table "T" (all 100) open against a connected mock ECU.
fn mock_ecu(tag: &str) -> (RtApp, std::path::PathBuf) {
    use std::time::{Duration, Instant};

    let root = std::env::temp_dir().join(format!("rt-map-ui-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let (rom, defs) = (root.join("a.bin"), root.join("a.xml"));
    let mut image = vec![0u8; 0x10000];
    image[0x2000..0x2008].copy_from_slice(b"A2TBAM16");
    image[0x3000..0x3004].fill(100);
    std::fs::write(&rom, image).unwrap();
    std::fs::write(&defs, r#"<rom><romid><xmlid>A2TBAM16</xmlid><internalidaddress>2000</internalidaddress><internalidstring>A2TBAM16</internalidstring></romid>
<scaling name="raw" units="r" toexpr="x" frexpr="x" storagetype="uint8" endian="big"/>
<table name="T" type="3D" address="3000" scaling="raw">
<table name="X" type="X Axis" elements="2" address="2ff0" scaling="raw"/>
<table name="Y" type="Y Axis" elements="2" address="2ff8" scaling="raw"/></table></rom>"#).unwrap();
    let s = Session::start(30, None);
    s.connect("mock").unwrap();
    let t0 = Instant::now();
    while !s.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5), "mock connect");
        std::thread::sleep(Duration::from_millis(5));
    }
    let args = json!({"rom_path":rom,"defs_path":defs});
    registry::call(&s, "open_rom", &args, "ui").unwrap();
    (RtApp::new(s, "mock", "editor", ""), root)
}

/// Table T's staged RAM bytes once every queued command has run.
fn staged(app: &RtApp) -> Vec<u8> {
    let (reply, recv) = std::sync::mpsc::channel();
    app.session
        .command(rt_comms::worker::WorkerCommand::RamTuneBarrier { reply });
    let rt = recv
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let t = rt.tables.iter().find(|t| t.rom_addr == 0x3000).unwrap();
    t.staged.clone().unwrap()
}

#[test]
fn loading_to_ram_switches_the_view_and_marks_the_copy_in_use() {
    let (mut app, root) = mock_ecu("load");
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let frame = |app: &mut RtApp, events| {
        app.poll_ram_loading();
        labels(&paint(&ctx, egui::vec2(1360., 960.), events, |ui| {
            let grid = app.grid_snapshot(0).unwrap();
            app.map_grid(ui, &grid);
        }))
    };
    let press = |app: &mut RtApp, label: &str| {
        frame(app, vec![]);
        let labels = frame(app, vec![]);
        let pos = labels.iter().find(|(s, _)| s == label).expect(label).1;
        click(app, pos, frame);
        staged(app); // let the worker finish
        frame(app, vec![]);
    };
    let shows = |app: &mut RtApp, want: &[&str]| {
        let labels = frame(app, vec![]);
        for want in want {
            assert!(labels.iter().any(|(s, _)| s == want), "{want}: {labels:?}");
        }
    };
    let from_ram = |app: &RtApp| app.grid_snapshot(0).unwrap().from_ram;

    app.sel.insert(0, (0, 0, 0, 0));
    assert!(!from_ram(&app));
    press(&mut app, "Load to RAM");
    assert!(app.ram_loading.is_empty(), "{}", app.editor_note);
    assert!(from_ram(&app), "{}", app.editor_note);
    assert!(
        app.sel.is_empty(),
        "a ROM selection must not carry over to the ECU"
    );
    // loaded, but the ECU still runs the ROM copy
    shows(
        &mut app,
        &["▶ ROM", "ECU RAM", "▶ ECU is using ROM", "Run from RAM"],
    );
    press(&mut app, "Run from RAM");
    shows(
        &mut app,
        &["ROM", "▶ ECU RAM", "▶ ECU is using RAM", "Stop RAM run"],
    );

    let editor = Context::default();
    editor.all_styles_mut(|style| style.animation_time = 0.);
    app.table_filter = "T".into();
    let draw_editor = |app: &mut RtApp| {
        labels(&paint(&editor, egui::vec2(1362., 804.), vec![], |ui| {
            app.editor_tab(ui)
        }))
    };
    draw_editor(&mut app);
    let browser = draw_editor(&mut app);
    assert!(browser.iter().any(|(s, _)| s == "In RAM  1"), "{browser:?}");
    assert!(browser.iter().any(|(s, _)| s.ends_with(" B free")));
    assert!(browser.iter().any(|(s, _)| s == "T"));
    app.table_filter.clear();

    // edits and a whole-table revert stay in the copy on screen
    app.sel.insert(0, (0, 0, 0, 0));
    app.edit_step.insert((0, 0), "10".into());
    press(&mut app, "+");
    assert_eq!(staged(&app), [110, 100, 100, 100]);
    press(&mut app, "Revert ▼");
    press(&mut app, "Whole table");
    assert_eq!(staged(&app), [100; 4]);
    press(&mut app, "ROM");
    assert!(!from_ram(&app));
    assert_eq!(app.grid_snapshot(0).unwrap().cell_eng, [100.; 4]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copying_ram_asks_before_replacing_rom_edits() {
    let (app, root) = mock_ecu("ask");
    let name = json!({"name":"T"});
    registry::call(&app.session, "ramtune_load_table", &name, "ui").unwrap();
    staged(&app);
    let cells = || app.grid_snapshot(0).unwrap().cell_eng;
    let copy = |ask: &dyn Fn(&str) -> bool| {
        app.copy_ram("copy_ram_table_to_rom", name.clone(), |tables| ask(tables))
    };
    copy(&|_| panic!("nothing to lose")).unwrap();
    let edit = json!({"name":"T","x":0,"y":0,"value":50});
    registry::call(&app.session, "edit_map_cell", &edit, "ui").unwrap();
    let asked = |tables: &str| assert_eq!(tables, "T (1 cell)");
    let error = copy(&|t| {
        asked(t);
        false
    });
    assert!(error.unwrap_err().contains("kept"));
    assert_eq!(cells(), [50., 100., 100., 100.]);
    copy(&|t| {
        asked(t);
        true
    })
    .unwrap();
    assert_eq!(cells(), [100.; 4]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_load_to_ram_stays_on_the_rom() {
    let (mut app, root) = mock_ecu("load-fail");
    let (tx, rx) = std::sync::mpsc::channel();
    app.track_ram_loading(0x3000, 0, rx);
    tx.send(rt_core::snapshot::RamTuneSnapshot {
        last_error: Some("window full".into()),
        // Another ROM's table can be at the same address.
        tables: vec![rt_core::snapshot::RamTableStatus {
            rom_addr: 0x3000,
            allocated: true,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    app.poll_ram_loading();
    assert!(app.ram_loading.is_empty() && app.grid_ram.is_empty());
    assert!(
        app.editor_note.contains("window full"),
        "{}",
        app.editor_note
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn typed_ram_values_use_the_selected_scale() {
    let (mut app, root) = mock_ecu("scale");
    {
        // a second unit system: engineering = raw / 2
        let mut g = app.session.rom.lock().unwrap();
        let rs = g.as_mut().unwrap();
        let t = &mut rs.store.roms[rs.rom_def_idx].tables[0];
        let mut half = t.scalings[0].clone();
        half.expr = "x/2".into();
        half.to_byte = "x*2".into();
        t.scalings.push(half);
    }
    let args = json!({"name":"T"});
    registry::call(&app.session, "ramtune_load_table", &args, "ui").unwrap();
    staged(&app);
    app.grid_ram.insert(0, true);
    for (scale, raw) in [(0, 60), (1, 120)] {
        app.scale_sel.insert(0, scale);
        let grid = app.grid_snapshot(0).unwrap();
        assert!(grid.from_ram);
        app.commit_cell(&grid, 0, 0, "60");
        assert_eq!(staged(&app), [raw, 100, 100, 100], "scale {scale}");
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
                    && r.rect.right() > size.x - 30.
                    && r.rect.bottom() > size.y - 45. =>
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
    assert!(!surface.iter().any(|(s, _)| s == "Revert ▼"));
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

#[test]
fn unsaved_edits_show_until_saved_and_ask_before_they_are_dropped() {
    let (mut app, root) = fixture("unsaved");
    let ctx = Context::default();
    let size = egui::vec2(1000.0, 700.0);
    let note = |app: &mut RtApp| {
        let out = paint(&ctx, size, vec![], |ui| app.draw_frame(ui));
        let mut found = labels(&out).into_iter().map(|(text, _)| text);
        found.find(|t| t.contains("edited location(s)")).unwrap()
    };
    assert_eq!(note(&mut app), "0 edited location(s)");
    assert!(app.may_drop_rom_edits_if(|| panic!("nothing to lose")));

    let args = json!({"name":"Test Boost","op":"set","value":40.0,"cells":[[0,0]]});
    registry::call(&app.session, "edit_map_cells", &args, "ui").unwrap();
    assert_eq!(note(&mut app), "1 edited location(s) — unsaved");
    assert!(!app.may_drop_rom_edits_if(|| false));
    assert!(app.may_drop_rom_edits_if(|| true));

    app.save_rom_now(None);
    assert_eq!(note(&mut app), "1 edited location(s) — saved");
    assert!(app.may_drop_rom_edits_if(|| panic!("already saved")));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_failed_recording_is_reported_without_pressing_stop() {
    let (mut app, root) = fixture("rec-fail");
    // a folder cannot be opened as the CSV file
    app.session.record(true, || Ok(root.clone())).unwrap();
    let t0 = std::time::Instant::now();
    while app.rec_note.is_empty() {
        assert!(t0.elapsed().as_secs() < 5, "failure not shown");
        std::thread::sleep(std::time::Duration::from_millis(5));
        app.poll_files();
    }
    assert!(
        app.rec_note.contains("CSV write failed"),
        "{}",
        app.rec_note
    );
    app.poll_files();
    assert!(!app.session.recording() && app.live_rec.is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_rom_reader_that_dies_does_not_leave_the_editor_loading() {
    let (mut app, root) = fixture("rom-dead");
    app.rom_rx = crossbeam_channel::unbounded().1; // its sender is gone
    app.rom_loading = true;
    paint(&Context::default(), egui::vec2(900., 600.), vec![], |ui| {
        app.editor_tab(ui);
    });
    assert!(!app.rom_loading);
    assert!(app.editor_note.contains("stopped"), "{}", app.editor_note);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn static_rows_switches_and_rom_only_controls() {
    let (mut app, root) = fixture("static");
    let ctx = Context::default();
    let draw = |app: &mut RtApp, ti| {
        let gd = app.grid_snapshot(ti).unwrap();
        labels(&paint(&ctx, egui::vec2(1360., 960.), vec![], |ui| {
            app.map_grid(ui, &gd)
        }))
        .into_iter()
        .map(|(s, _)| s)
        .collect::<Vec<_>>()
    };
    for ti in [0, 2, 3] {
        let _ = draw(&mut app, ti);
        let labels = draw(&mut app, ti);
        assert!(labels.iter().any(|s| s == "ROM only"), "{labels:?}");
        assert!(!labels.iter().any(|s| s == "Load to RAM"));
        if ti == 2 {
            for name in ["On Above", "Off Below"] {
                assert!(labels.iter().any(|s| s == name), "{labels:?}");
            }
        }
        if ti == 3 {
            assert!(labels.iter().any(|s| s == "Disabled"), "{labels:?}");
        }
        let name = app.grid_snapshot(ti).unwrap().name;
        for tool in ["ramtune_load_table", "ramtune_enable"] {
            assert!(registry::call(&app.session, tool, &json!({"name":name}), "ui").is_err());
        }
    }
    let limits = registry::call(
        &app.session,
        "get_rom_table",
        &json!({"name":"Limits"}),
        "ui",
    )
    .unwrap();
    assert_eq!(limits["cells"], json!([[0.000258], [0.000772]]));
    assert_eq!(limits["y_labels"], json!(["On Above", "Off Below"]));
    let horizontal = app.grid_snapshot(4).unwrap();
    assert_eq!(horizontal.x_txt, ["High", "Low"]);
    assert_eq!((horizontal.sizex, horizontal.sizey), (2, 1));
    let switch = app.grid_snapshot(3).unwrap();
    app.commit_cell(&switch, 0, 0, "1");
    assert_eq!(app.grid_snapshot(3).unwrap().cell_eng, [0x0a14 as f64]);
    app.commit_cell(&switch, 0, 0, "8");
    {
        let mut g = app.session.rom.lock().unwrap();
        let doc = &mut g.as_mut().unwrap().doc;
        assert_eq!(doc.get(9, 3).unwrap(), &[0, 8, 30]);
        doc.set_bytes(13, &[1, 2, 3, 5]).unwrap();
    }
    assert_eq!(app.grid_snapshot(2).unwrap().cell_edited, [false, true]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn editor_category_limits_maps_and_survives_opening_a_window() {
    let (mut app, root) = fixture("editor-browser");
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let frame = |app: &mut RtApp, events| {
        labels(&paint(&ctx, egui::vec2(1362., 804.), events, |ui| {
            app.editor_tab(ui)
        }))
    };
    let find = |app: &mut RtApp, text: &str| {
        let rows = frame(app, vec![]);
        rows.iter()
            .find(|(s, _)| s == text)
            .unwrap_or_else(|| panic!("{text} missing: {rows:?}"))
            .1
    };
    frame(&mut app, vec![]);
    let left = find(&mut app, "Static");
    let center = find(&mut app, "Clear filters");
    let right = find(&mut app, "ECU RAM");
    find(&mut app, "Patch capability evidence");
    find(&mut app, "RAM live tuning");
    find(&mut app, "Push logging");
    assert_eq!(
        frame(&mut app, vec![])
            .iter()
            .filter(|(s, _)| s == "unknown")
            .count(),
        6
    );
    assert!(left.x < center.x && center.x < right.x && right.x < 1362.);
    find(&mut app, "Test Boost");
    find(&mut app, "Thresholds");
    click(&mut app, left, frame);
    find(&mut app, "All tables  3");
    let map = find(&mut app, "Thresholds");
    assert!(app.open_maps.is_empty());
    assert!(
        !frame(&mut app, vec![])
            .iter()
            .any(|(s, _)| s == "Test Boost")
    );
    click(&mut app, map, frame);
    assert_eq!(app.open_maps, vec![4]);
    assert_eq!(app.editor_category.as_deref(), Some("Static"));
    app.table_filter = "Boost".into();
    find(&mut app, "No tables match");
    click(&mut app, center, frame);
    find(&mut app, "Thresholds");
    let pending = find(&mut app, "Pending  0");
    click(&mut app, pending, frame);
    find(&mut app, "No tables match");
    let other = find(&mut app, "uncategorized");
    click(&mut app, other, frame);
    find(&mut app, "Test Boost");
    assert!(
        !frame(&mut app, vec![])
            .iter()
            .any(|(s, _)| s == "Thresholds")
    );
    let all = find(&mut app, "All categories");
    click(&mut app, all, frame);
    find(&mut app, "Thresholds");
    find(&mut app, "Test Boost");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_editor_keeps_browsing_and_ram_controls_accessible() {
    let (mut app, root) = fixture("narrow-editor");
    app.table_filter = "Boost".into();
    let ctx = Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.);
    for width in [620., 900.] {
        let frame = |app: &mut RtApp| {
            labels(&paint(&ctx, egui::vec2(width, 570.), vec![], |ui| {
                app.editor_tab(ui)
            }))
        };
        frame(&mut app);
        let rows = frame(&mut app);
        for label in ["ECU RAM & patch evidence", "Test Boost", "Clear filters"] {
            assert!(
                rows.iter()
                    .any(|(s, pos)| s == label && pos.x < width && pos.y < 570.),
                "{label}: {rows:?}"
            );
        }
        assert!(!rows.iter().any(|(s, _)| s == "● Ready"));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn scalar_map_header_keeps_rom_status_clear_of_controls() {
    let (mut app, root) = fixture("scalar-header");
    let ctx = Context::default();
    crate::theme::apply(&ctx);
    for ti in [3, 0] {
        let mut gd = app.grid_snapshot(ti).unwrap();
        gd.name = "(P0107) MAP SENSOR LOW INPUT".into();
        gd.addr = "0x9405d".into();
        for width in [620., 420., 320.] {
            for _ in 0..2 {
                let out = paint(&ctx, egui::vec2(width, 400.), vec![], |ui| {
                    app.map_grid(ui, &gd)
                });
                let texts: Vec<_> = out
                    .shapes
                    .iter()
                    .filter_map(|cs| match &cs.shape {
                        Shape::Text(t) if !t.galley.text().is_empty() => {
                            Some((t.galley.text(), t.galley.rect.translate(t.pos.to_vec2())))
                        }
                        _ => None,
                    })
                    .collect();
                assert!(!texts.iter().any(|(s, _)| *s == "3D Surface"));
                let status = texts.iter().find(|(s, _)| *s == "ROM only").unwrap().1;
                for (name, rect) in &texts {
                    if *name != "ROM only" {
                        assert!(
                            !status.intersect(*rect).is_positive(),
                            "{width} {name}: {rect:?} overlaps {status:?}"
                        );
                    }
                }
            }
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}
