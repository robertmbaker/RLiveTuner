use std::time::{Duration, Instant};

use egui::{Context, Event, FullOutput, Key, Modifiers, Pos2, RawInput, Rect, Shape};
use rt_comms::worker::read_log_csv;
use rt_core::{marker::MarkerTrigger, tunestore::Store};

use super::{RtApp, Session, Tab, theme};

fn frame(ctx: &Context, app: &mut RtApp, focused: bool, events: Vec<Event>) -> FullOutput {
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1440.0, 900.0))),
            focused,
            events,
            ..Default::default()
        },
        |ui| app.draw_frame(ui),
    );
    out.textures_delta.clear();
    out
}

fn label(out: &FullOutput, text: &str) -> Option<Pos2> {
    out.shapes.iter().find_map(|clipped| match &clipped.shape {
        Shape::Text(t) if t.galley.text() == text => {
            Some(Rect::from_min_size(t.pos, t.galley.size()).center())
        }
        _ => None,
    })
}

fn key(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn click(ctx: &Context, app: &mut RtApp, pos: Pos2) {
    frame(ctx, app, true, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(
            ctx,
            app,
            true,
            vec![Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }],
        );
    }
}

#[test]
fn marker_ui_uses_configured_key_once_per_press_and_accepts_manual_markers_with_trigger_off() {
    let root = std::env::temp_dir().join(format!("rt-marker-ui-{}", std::process::id()));
    let store = Store::open(&root).unwrap();
    let v = store.create_vehicle("Marker", "UI", "2005");
    store
        .save_marker_trigger(&v.id, &MarkerTrigger::Keyboard { key: "F9".into() })
        .unwrap();
    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "logger".into(), "");
    *s.store_root.lock().unwrap() = root.clone();
    app.mgr_store = Some(store);
    app.mgr_vehicle = Some(v.id);
    app.logger_setup = true;
    let ctx = Context::default();
    frame(&ctx, &mut app, true, vec![]);
    let out = frame(&ctx, &mut app, true, vec![]);
    assert!(label(&out, "Keyboard: F9").is_some());
    click(
        &ctx,
        &mut app,
        label(&out, "Test trigger").expect("test button"),
    );
    assert!(s.marker_status().testing);
    let out = frame(&ctx, &mut app, true, vec![key(Key::F9, true)]);
    assert!(label(&out, "Pressed").is_some());
    assert!(s.worker.markers.events().is_empty());
    // Starting REC cancels Test. A repeated event for the already-held key does not mark.
    s.set_recording(true).unwrap();
    frame(
        &ctx,
        &mut app,
        true,
        vec![key(Key::F9, true), key(Key::F8, true)],
    );
    assert!(s.worker.markers.events().is_empty());
    frame(
        &ctx,
        &mut app,
        true,
        vec![key(Key::F9, false), key(Key::F9, true), key(Key::F9, true)],
    );
    assert_eq!(s.worker.markers.events().len(), 1);
    frame(&ctx, &mut app, false, vec![Event::WindowFocused(false)]);
    frame(
        &ctx,
        &mut app,
        true,
        vec![Event::WindowFocused(true), key(Key::F9, true)],
    );
    assert_eq!(
        s.worker.markers.events().len(),
        1,
        "still-held key on focus return"
    );
    frame(
        &ctx,
        &mut app,
        true,
        vec![key(Key::F9, false), key(Key::F9, true)],
    );
    assert_eq!(s.worker.markers.events().len(), 2);

    s.save_marker_trigger(None, MarkerTrigger::Off).unwrap();
    app.marker.label = "Manual pull".into();
    let out = frame(&ctx, &mut app, true, vec![]);
    let add = label(&out, "Add marker").expect("manual button in Off mode");
    click(&ctx, &mut app, add);
    assert_eq!(s.worker.markers.events()[2].label, "Manual pull");

    s.set_recording(false).unwrap();
    let path = s.csv_path();
    let deadline = Instant::now() + Duration::from_secs(3);
    while s.csv_write_result(&path).is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = read_log_csv(&path).unwrap();
    assert_eq!(
        log.markers
            .iter()
            .map(|m| m.label.as_str())
            .collect::<Vec<_>>(),
        ["Keyboard F9", "Keyboard F9", "Manual pull"]
    );
    assert!(log.times_ms.is_empty());

    app.tab = Tab::Telemetry;
    let live = frame(&ctx, &mut app, true, vec![]);
    assert!(
        label(&live, "Manual pull").is_some(),
        "live timeline with no graph channels"
    );
    app.start_log_load(path.clone());
    let deadline = Instant::now() + Duration::from_secs(3);
    let file = loop {
        let out = frame(&ctx, &mut app, true, vec![]);
        if app.log_data.is_some() {
            break out;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(app.log_data.as_ref().unwrap().markers.len(), 3);
    assert!(file.shapes.iter().any(|s| matches!(&s.shape, Shape::LineSegment { stroke, .. } if stroke.width == 2.0 && stroke.color == theme::GOOD)), "saved log renders a marker tick even without numeric samples");
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
