use std::time::{Duration, Instant};

use egui::{Context, Event, FullOutput, Modifiers, Pos2, RawInput, Rect, Shape};
use rt_agent::registry;
use serde_json::json;

use super::{RtApp, Session};

fn frame(ctx: &Context, app: &mut RtApp, events: Vec<Event>) -> FullOutput {
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1440.0, 900.0))),
            focused: true,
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

fn click(ctx: &Context, app: &mut RtApp, text: &str) {
    let pos = label(&frame(ctx, app, vec![]), text).unwrap_or_else(|| panic!("missing {text}"));
    frame(ctx, app, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(
            ctx,
            app,
            vec![Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }],
        );
    }
}

fn wait_for_label(ctx: &Context, app: &mut RtApp, text: &str) {
    let end = Instant::now() + Duration::from_secs(3);
    while label(&frame(ctx, app, vec![]), text).is_none() {
        assert!(Instant::now() < end, "missing {text}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn diagnostics_ui_reads_and_requires_explicit_clear() {
    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "diagnostics".into(), "");
    app.mgr_vehicle = None; // not the one saved on this computer
    let ctx = Context::default();
    wait_for_label(&ctx, &mut app, "Open a saved vehicle in Vehicles first.");
    s.connect("mock").unwrap();
    wait_for_label(&ctx, &mut app, "Simulation only — not vehicle data.");
    let main = frame(&ctx, &mut app, vec![]);
    for hidden in [
        "Read stored DTCs",
        "Read freeze frames",
        "Stored diagnostics (mock only)",
        "Active DTCs",
        "P0301",
    ] {
        assert!(label(&main, hidden).is_none());
    }
    click(&ctx, &mut app, "Clear stored codes…");
    wait_for_label(&ctx, &mut app, "Confirm clear");
    let st = s.worker.status.load_full();
    let args = json!({"expected_ecu_id":st.ecu_id,"connection_epoch":st.connection_epoch});
    let dtcs =
        || registry::call(&s, "read_stored_dtcs", &args, "ui").unwrap()["stored_dtcs"].clone();
    assert_eq!(dtcs(), json!(["P0301", "P0171"]));
    click(&ctx, &mut app, "Cancel");
    assert_eq!(dtcs(), json!(["P0301", "P0171"]));
    click(&ctx, &mut app, "Clear stored codes…");
    click(&ctx, &mut app, "Confirm clear");
    wait_for_label(&ctx, &mut app, "Cleared 2 stored DTCs and 1 freeze frame.");
    assert_eq!(dtcs(), json!([]));
    click(&ctx, &mut app, "Reset learned values…");
    click(&ctx, &mut app, "Confirm reset");
    wait_for_label(&ctx, &mut app, "Simulated learned values reset.");

    click(&ctx, &mut app, "Clear stored codes…");
    wait_for_label(&ctx, &mut app, "Confirm clear");
    s.connect("mock").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while s.worker.status.load().connection_epoch == st.connection_epoch {
        assert!(Instant::now() < end, "replacement link did not connect");
        std::thread::sleep(Duration::from_millis(5));
    }
    wait_for_label(&ctx, &mut app, "Clear stored codes…");
    assert!(label(&frame(&ctx, &mut app, vec![]), "Confirm clear").is_none());
}

#[test]
fn diagnostics_ui_captures_and_displays_vehicle_history_with_and_without_mileage() {
    use super::Tab;
    use rt_core::tunestore::Store;

    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "diagnostics".into(), "");
    let ctx = Context::default();
    let root = std::env::temp_dir().join(format!("dtc-ui-{}", std::process::id()));
    let store = Store::open(&root).unwrap();
    *s.store_root.lock().unwrap() = root.clone();
    app.mgr_store = Some(Store::open(&root).unwrap());
    app.mgr_vehicle = None;
    wait_for_label(&ctx, &mut app, "Open a saved vehicle in Vehicles first.");
    let mut car = store.create_vehicle("Subaru", "Test", "2005");
    car.ecu_id = "52125A5007".into();
    store.update_vehicle(car.clone()).unwrap();
    let other = store.create_vehicle("Other", "Vehicle", "2007");
    app.mgr_vehicle = Some(car.id.clone());
    let mut ecu = rt_comms::ecusim::EcuSim::new();
    ecu.set_dtc(0x54, 0, true); // P0171 also appears in stored memory.
    s.command(rt_comms::worker::WorkerCommand::Connect {
        phy: Box::new(rt_comms::mockphy::MockCanPhy::new(ecu)),
        label: "mock".into(),
    });
    wait_for_label(&ctx, &mut app, "Simulation only — not vehicle data.");
    click(&ctx, &mut app, "Scan DTCs…");
    wait_for_label(&ctx, &mut app, "Mileage (optional)");
    click(&ctx, &mut app, "e.g. 123456");
    frame(&ctx, &mut app, vec![Event::Text("12345".into())]);
    click(&ctx, &mut app, "Scan and save");
    let row = |report: &rt_core::tunestore::DtcReport| {
        let time = chrono::DateTime::from_timestamp(report.captured_at, 0).unwrap();
        let time = time.with_timezone(&chrono::Local);
        time.format("%b %-d, %-I:%M %p").to_string()
    };
    // The new report opens beside the list.
    wait_for_label(&ctx, &mut app, "Report saved.");
    let first = store.dtc_reports(&car.id).unwrap().remove(0);
    for text in [
        "2 codes",
        "12345 mi · 1 active, 2 stored",
        "12345 mi",
        "Simulated scan",
        "Active + stored",
        "P0301",
        "Stored",
        "Freeze frame: 2240 rpm, 88 °C, 54 km/h",
        "All 2",
        "Active 1",
        "Stored 2",
    ] {
        wait_for_label(&ctx, &mut app, text);
    }
    let out = frame(&ctx, &mut app, vec![]);
    assert!(label(&out, "New since last scan").is_none(), "first scan");
    click(&ctx, &mut app, "Active 1");
    assert!(label(&frame(&ctx, &mut app, vec![]), "P0301").is_none());
    click(&ctx, &mut app, "All 2");
    click(&ctx, &mut app, "Find a code or description");
    frame(&ctx, &mut app, vec![Event::Text("p0301".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(label(&out, "P0301").is_some() && label(&out, "P0171").is_none());

    click(&ctx, &mut app, "Clear stored codes…");
    click(&ctx, &mut app, "Confirm clear");
    wait_for_label(&ctx, &mut app, "Cleared 2 stored DTCs and 1 freeze frame.");
    // Scans are ordered by the second.
    std::thread::sleep(Duration::from_millis(1100));
    click(&ctx, &mut app, "Scan DTCs…");
    click(&ctx, &mut app, "Scan and save");
    wait_for_label(&ctx, &mut app, "Report saved.");
    let reports = store.dtc_reports(&car.id).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].mileage_mi.is_none());

    // Compared with the scan before: P0171 is still active, P0301 is gone.
    app.active_dtcs = Default::default();
    wait_for_label(&ctx, &mut app, "1 code");
    let out = frame(&ctx, &mut app, vec![]);
    for text in ["New 0", "Same", "Gone since last scan", "P0171", "P0301"] {
        assert!(label(&out, text).is_some(), "{text}");
    }

    // Deleting takes two clicks and keeps the other report.
    click(&ctx, &mut app, "Delete");
    assert_eq!(store.dtc_reports(&car.id).unwrap().len(), 2);
    click(&ctx, &mut app, "Click again to delete");
    let left = store.dtc_reports(&car.id).unwrap();
    assert!(left.len() == 1 && left[0].id == first.id);
    wait_for_label(&ctx, &mut app, "Freeze frame: 2240 rpm, 88 °C, 54 km/h");
    std::thread::sleep(Duration::from_millis(1100));

    // A legacy scan without a descriptions field must still open offline.
    let old = store
        .file_dtc_report(
            &car.id,
            &car.ecu_id,
            None,
            rt_core::tunestore::DtcSource::Mock,
            vec!["P0171".into(), "P0301".into(), "P0335".into()],
            Default::default(),
            Default::default(),
        )
        .unwrap();
    let mut legacy = serde_json::to_value(&old).unwrap();
    legacy.as_object_mut().unwrap().remove("descriptions");
    legacy.as_object_mut().unwrap().remove("stored");
    let path = root
        .join("vehicles")
        .join(&car.id)
        .join("dtc-reports")
        .join(format!("{}.json", old.id));
    std::fs::write(path, legacy.to_string()).unwrap();
    s.disconnect().unwrap();
    wait_for_label(&ctx, &mut app, "Connect to an identified ECU to read DTCs.");
    app.active_dtcs = Default::default();
    wait_for_label(&ctx, &mut app, "3 codes");
    wait_for_label(&ctx, &mut app, "Mileage not recorded");
    wait_for_label(
        &ctx,
        &mut app,
        "Stored codes were not recorded in this older report.",
    );
    wait_for_label(&ctx, &mut app, "P0171");
    wait_for_label(&ctx, &mut app, "System Too Lean (Bank 1)");
    let mut other = other;
    other.ecu_id = car.ecu_id.clone();
    store.update_vehicle(other.clone()).unwrap();
    app.mgr_vehicle = Some(other.id.clone());
    let switched = frame(&ctx, &mut app, vec![]);
    assert!(label(&switched, "No saved DTC reports.").is_some());
    assert!(label(&switched, "P0171").is_none());
    app.mgr_vehicle = Some(car.id.clone());
    wait_for_label(&ctx, &mut app, "3 codes");
    // An older report opens from the list.
    let older = format!("{} mi", first.mileage_mi.unwrap());
    let out = frame(&ctx, &mut app, vec![]);
    assert!(label(&out, &older).is_none());
    let detail = label(&out, "12345 mi · 1 active, 2 stored").unwrap();
    assert!(label(&out, &row(&first)).is_some());
    for pressed in [true, false] {
        let button = Event::PointerButton {
            pos: detail,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(&ctx, &mut app, vec![Event::PointerMoved(detail), button]);
    }
    wait_for_label(&ctx, &mut app, &older);
    assert!(app.tab == Tab::Diagnostics);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn kernel_browser_resets_on_mock_connect() {
    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "vehicles".into(), "");
    let ctx = Context::default();
    app.start_ecu_read(None);
    wait_for_label(&ctx, &mut app, "Choose a kernel…");
    click(&ctx, &mut app, "Choose a kernel…");
    wait_for_label(&ctx, &mut app, "SH7058 · K-Line · Reference");
    click(
        &ctx,
        &mut app,
        "Filter by vehicle example, processor or transport",
    );
    frame(&ctx, &mut app, vec![Event::Text("impreza k-line".into())]);
    assert!(
        label(
            &frame(&ctx, &mut app, vec![]),
            "SH7055 · K-Line · Reference"
        )
        .is_none()
    );
    click(&ctx, &mut app, "SH7058 · K-Line · Reference");
    wait_for_label(&ctx, &mut app, "SH7058 · K-Line");
    s.connect("mock").unwrap();
    wait_for_label(&ctx, &mut app, "Choose a kernel…");
    let args = json!({"profile":rt_comms::ssm_can::denso_backup::BackupProfile::BUNDLED_READ});
    let err = registry::call(&s, "backup_ecu_flash", &args, "mcp").unwrap_err();
    assert!(err.contains("manual selection"));
}

#[test]
fn startup_opens_vehicles_and_preserves_explicit_choices_without_connecting() {
    let s = Session::start(30, None);
    let app = RtApp::new(s.clone(), "openport", "", "");
    assert!(app.tab == super::Tab::Manager);
    assert_eq!(app.adapter_sel, "openport");
    assert!(s.worker.status.load().interface.is_empty());
    let logger = RtApp::new(s.clone(), "mock", "logger", "");
    assert!(logger.tab == super::Tab::Logger);
    assert_eq!(logger.adapter_sel, "mock");
    assert!(s.worker.status.load().interface.is_empty());
}

#[test]
fn legacy_bench_prefers_verified_local_writes_and_keeps_bundled_reads() {
    let s = Session::start(30, None);
    let mut panel = super::flash_backup_ui::FlashBackupPanel::default();
    let ctx = Context::default();
    let target = rt_core::snapshot::WorkerStatus {
        connected: true,
        ecu_id: "52125A5007".into(),
        denso_backup: Some(rt_comms::ssm_can::denso_backup::BackupProfile::NAME_SH7058),
        ..Default::default()
    };
    let mut draw = |events| {
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(980.0, 900.0))),
                focused: true,
                events,
                ..Default::default()
            },
            |ui| panel.show_status(ui, &s, &target),
        );
        out.textures_delta.clear();
        out
    };
    let out = draw(vec![]);
    assert!(label(&out, "Read full ECU flash").is_some());
    let verified = rt_comms::ssm_can::denso_backup::BackupProfile::Sh7058DensoCan1MiB
        .check_kernel()
        .is_ok();
    let selected = if verified {
        "SH7058 · ISO 15765 · Verified local read/write"
    } else {
        "SH7058 · ISO 15765"
    };
    assert_eq!(label(&out, "Dry run (flash untouched)").is_some(), verified);
    assert_eq!(label(&out, "WRITE ECU FLASH (real)").is_some(), verified);
    let pos = label(&out, selected).unwrap();
    draw(vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        draw(vec![Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }]);
    }
    let menu = draw(vec![]);
    assert!(label(&menu, "SH7058 · ISO 15765 · Bundled read").is_some());
    assert!(label(&menu, "SH7058 / SH7058S · Raw CAN · Reference").is_none());
}

#[test]
fn rom_file_write_is_reviewed_and_returns_to_vehicles() {
    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "vehicles".into(), "");
    let ctx = Context::default();
    app.start_file_write("C:/no/such/image.bin".into());
    assert!(app.tab == super::Tab::Editor);
    wait_for_label(&ctx, &mut app, "Write ROM file");
    // Nothing can be written without a matching ECU.
    let out = frame(&ctx, &mut app, vec![]);
    assert!(label(&out, "WRITE ECU FLASH (real)").is_none());
    click(&ctx, &mut app, "← Back to Vehicles");
    assert!(app.tab == super::Tab::Manager);

    app.tab = super::Tab::Diagnostics;
    let out = frame(&ctx, &mut app, vec![]);
    for moved in [
        "Subaru ECU flash kernel",
        "ECU flash write (physical, gated)",
    ] {
        assert!(label(&out, moved).is_none(), "{moved}");
    }
}
