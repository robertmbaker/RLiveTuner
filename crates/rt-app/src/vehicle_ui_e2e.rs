//! Vehicles tab driven through real frames, with a throwaway store.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Shape};
use rt_core::tunestore::Store;

use super::{RtApp, Session, Tab};

fn frame(ctx: &Context, app: &mut RtApp, events: Vec<Event>) -> FullOutput {
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1360.0, 900.0))),
            events,
            ..Default::default()
        },
        |ui| app.draw_frame(ui),
    );
    out.textures_delta.clear();
    out
}

fn label(out: &FullOutput, text: &str) -> Option<Pos2> {
    out.shapes.iter().find_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == text => {
            let pos = Rect::from_min_size(t.pos, t.galley.size()).center();
            s.clip_rect.contains(pos).then_some(pos)
        }
        _ => None,
    })
}

fn click(ctx: &Context, app: &mut RtApp, text: &str) {
    frame(ctx, app, vec![]);
    let out = frame(ctx, app, vec![]);
    let pos = label(&out, text).unwrap_or_else(|| panic!("{text:?} not visible"));
    frame(ctx, app, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(
            ctx,
            app,
            vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }],
        );
    }
}

fn setup(name: &str) -> (PathBuf, Store, RtApp, Context) {
    let root = std::env::temp_dir().join(format!("rt-vehicles-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let session = Session::start(30, None);
    let mut app = RtApp::new(session.clone(), "mock", "vehicles", "");
    *session.store_root.lock().unwrap() = root.clone();
    app.mgr_store = Some(Store::open(&root).unwrap());
    app.mgr_vehicle = None;
    app.mgr_draft = Default::default();
    app.defs_path_text.clear();
    (
        root.clone(),
        Store::open(&root).unwrap(),
        app,
        Context::default(),
    )
}

fn source(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn vehicles_switch_views_and_edit_in_place() {
    let (root, store, mut app, ctx) = setup("views");
    let mut a = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    a.rom_id = "CALID001".into();
    store.update_vehicle(a.clone()).unwrap();
    store.create_vehicle("Subaru", "Forester", "2005").unwrap();
    let rom = source(&root, "a.bin", b"first rom");
    store
        .add_tune(&a.id, &rom, "Baseline", "stock", "import", "CALID001")
        .unwrap();
    click(&ctx, &mut app, "2008 Subaru Legacy");
    assert_eq!(app.mgr_vehicle.as_deref(), Some(a.id.as_str()));
    assert!(app.tab == Tab::Manager, "choosing a vehicle stays here");
    let out = frame(&ctx, &mut app, vec![]);
    for text in ["Tunes (1)", "Logs (0)", "Baseline", "Not connected"] {
        assert!(label(&out, text).is_some(), "{text}");
    }

    click(&ctx, &mut app, "Notes");
    app.mgr_edit.as_mut().unwrap().label = "Stock read".into();
    click(&ctx, &mut app, "Save");
    assert_eq!(store.list_tunes(&a.id).unwrap()[0].label, "Stock read");
    assert_eq!(store.list_tunes(&a.id).unwrap()[0].notes, "stock");

    // Deleting takes two clicks.
    click(&ctx, &mut app, "…");
    click(&ctx, &mut app, "Delete");
    assert_eq!(store.list_tunes(&a.id).unwrap().len(), 1);
    click(&ctx, &mut app, "Click again to delete");
    assert!(store.list_tunes(&a.id).unwrap().is_empty());

    // Unsaved details are not lost by switching.
    click(&ctx, &mut app, "Details");
    app.mgr_draft.vin = " demo0000000000001 ".into();
    click(&ctx, &mut app, "2005 Subaru Forester");
    assert_eq!(app.mgr_vehicle.as_deref(), Some(a.id.as_str()));
    click(&ctx, &mut app, "Save");
    assert_eq!(store.get_vehicle(&a.id).unwrap().vin, "DEMO0000000000001");
    click(&ctx, &mut app, "2005 Subaru Forester");
    assert_ne!(app.mgr_vehicle.as_deref(), Some(a.id.as_str()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn new_vehicle_takes_the_connected_ecu_and_lists_its_log() {
    let (root, store, mut app, ctx) = setup("new");
    click(&ctx, &mut app, "+ New vehicle");
    app.mgr_new.make = "Subaru".into();
    app.mgr_new.model = "Legacy".into();
    app.mgr_new.owner = "Sam".into();
    // A folder that cannot be written keeps the form, and says why.
    let vehicles = root.join("vehicles");
    std::fs::remove_dir(&vehicles).unwrap();
    std::fs::write(&vehicles, "").unwrap();
    click(&ctx, &mut app, "Create");
    assert!(app.mgr_note.contains("not saved"), "{}", app.mgr_note);
    assert!(label(&frame(&ctx, &mut app, vec![]), &app.mgr_note).is_some());
    std::fs::remove_file(&vehicles).unwrap();
    std::fs::create_dir(&vehicles).unwrap();
    click(&ctx, &mut app, "Create");
    let v = store.list_vehicles().pop().unwrap();
    assert_eq!((&*v.owner, &*v.ecu_id), ("Sam", ""));

    app.session.connect("mock").unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !app.session.worker.status.load().connected {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    let ecu = app.session.worker.status.load().ecu_id.clone();
    frame(&ctx, &mut app, vec![]);
    let v = store.get_vehicle(&v.id).unwrap();
    assert_eq!(v.ecu_id, ecu);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(label(&out, "● The connected ECU matches this vehicle's ECU ID").is_some());

    let csv = source(&root, "pull.csv", b"time,rpm\n0,800\n");
    app.import_log(&v, &csv);
    click(&ctx, &mut app, "Logs (1)");
    click(&ctx, &mut app, "…");
    click(&ctx, &mut app, "Edit note");
    app.mgr_edit.as_mut().unwrap().notes = "Third gear".into();
    click(&ctx, &mut app, "Save");
    assert_eq!(store.list_logs(&v.id).unwrap()[0].note, "Third gear");
    click(&ctx, &mut app, "View");
    assert!(app.tab == Tab::Telemetry);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn files_that_belong_to_the_vehicle_end_up_in_its_folder() {
    let (root, store, mut app, ctx) = setup("folder");
    app.session.connect("mock").unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !app.session.worker.status.load().connected {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    v.ecu_id = app.session.worker.status.load().ecu_id.clone();
    v.rom_id = "TEST0001".into();
    let v = store.update_vehicle(v).unwrap();
    let folder = root.join("vehicles").join(&v.id);
    // An ECU backup that no list mentions is shown, and takes notes.
    std::fs::write(folder.join("roms/ecu.ecu-flash.bin"), b"backup").unwrap();
    click(&ctx, &mut app, "2008 Subaru Legacy");
    app.mgr_list.refresh();
    click(&ctx, &mut app, "Notes");
    app.mgr_edit.as_mut().unwrap().notes = "Before the new injectors\nRuns well".into();
    click(&ctx, &mut app, "Save");
    let tunes = store.list_tunes(&v.id).unwrap();
    assert_eq!(tunes[0].notes, "Before the new injectors\nRuns well");
    let out = frame(&ctx, &mut app, vec![]);
    let shown = |text: &str| {
        out.shapes.iter().any(|s| match &s.shape {
            Shape::Text(t) => t.galley.job.text.contains(text),
            _ => false,
        })
    };
    assert!(shown("Before the new injectors Runs well"));
    assert!(shown("Open vehicle folder"));

    // A ROM saved somewhere else leaves a copy.
    let rom = source(&root, "mine.bin", b"TEST0001\x0a\x0b");
    let defs = source(
        &root,
        "defs.xml",
        br#"<rom><romid><xmlid>test</xmlid><internalidaddress>0</internalidaddress><internalidstring>TEST0001</internalidstring></romid><scaling name="raw" toexpr="x" frexpr="x" storagetype="uint8" endian="big"/><table name="Boost" type="1D" address="8" scaling="raw"/></rom>"#,
    );
    let call = |app: &RtApp, tool: &str, args: serde_json::Value| {
        rt_agent::registry::call(&app.session, tool, &args, "ui").unwrap()
    };
    let paths = serde_json::json!({"rom_path": rom, "defs_path": defs});
    call(&app, "open_rom", paths);
    let edit = serde_json::json!({"name": "Boost", "x": 0, "y": 0, "value": 20});
    call(&app, "edit_map_cell", edit);
    let elsewhere = root.join("stage 1.bin");
    app.save_rom_now(Some(elsewhere.display().to_string()));
    assert!(app.editor_note.contains("copy"), "{}", app.editor_note);
    let tunes = store.list_tunes(&v.id).unwrap();
    assert_eq!((tunes.len(), &*tunes[1].label), (2, "stage 1"));
    let copy = std::fs::read(store.tune_path(&v.id, &tunes[1])).unwrap();
    assert_eq!(copy, std::fs::read(&elsewhere).unwrap());

    // So does an SD card setup.
    let card = root.join("logcfg-card.txt");
    app.session.save_logcfg(&card, "type=iso15765").unwrap();
    let copy = std::fs::read_to_string(folder.join("logcfg.txt")).unwrap();
    assert_eq!(copy, "type=iso15765");

    // A recording that the window did not start is filed all the same.
    let take = root.join("take.csv");
    app.session.record(true, || Ok(take.clone())).unwrap();
    frame(&ctx, &mut app, vec![]);
    app.session.finish_recording();
    frame(&ctx, &mut app, vec![]);
    assert_eq!(store.list_logs(&v.id).unwrap().len(), 1, "{}", app.rec_note);
    assert!(!take.exists());

    // Closing the app during a recording files it too.
    app.session.record(true, || Ok(take.clone())).unwrap();
    frame(&ctx, &mut app, vec![]);
    eframe::App::on_exit(&mut app);
    assert_eq!(store.list_logs(&v.id).unwrap().len(), 2, "{}", app.rec_note);
    std::fs::remove_dir_all(root).unwrap();
}
