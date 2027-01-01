//! Headless e2e tests for Editor RAM-tune enumeration on ROM load and the
//! loading-to-RAM pinwheel in the real RtApp UI.

use std::time::{Duration, Instant};

use egui::{Context, RawInput, Rect, Shape};
use rt_app::app::RtApp;
use rt_app::session::Session;
use rt_comms::worker::WorkerCommand;

fn texts(out: &egui::FullOutput) -> Vec<(String, Rect)> {
    let mut v = Vec::new();
    for cs in &out.shapes {
        if let Shape::Text(ts) = &cs.shape {
            let r = Rect::from_min_size(ts.pos, ts.galley.rect.size());
            v.push((ts.galley.text().to_string(), r));
        }
    }
    v
}

fn has_text(out: &egui::FullOutput, needle: &str) -> bool {
    texts(out)
        .iter()
        .any(|(t, _)| t == needle || t.contains(needle))
}

fn make_test_rom_and_defs(cal_id: &str, tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    assert_eq!(cal_id.len(), 8);
    let dir = std::env::temp_dir().join(format!(
        "rt_editor_ramtune_e2e_{}_{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::create_dir_all(&dir);
    let rom_path = dir.join("test_a2tb.hex");
    let defs_path = dir.join("test_a2tb.xml");

    // 64 KiB synthetic ROM with calibration ID at 0x2000 and
    // three 2x2 uint8 tables at 0x3000, 0x3100, 0x3200 (with 2-byte X/Y axes).
    let mut rom = vec![0u8; 0x10000];
    rom[0x2000..0x2008].copy_from_slice(cal_id.as_bytes());
    for base in [0x3000usize, 0x3100, 0x3200] {
        rom[base - 4..base - 2].copy_from_slice(&[10, 20]); // X axis
        rom[base - 2..base].copy_from_slice(&[1, 2]); // Y axis
        rom[base..base + 4].copy_from_slice(&[10, 20, 30, 40]); // 2x2 cells
    }
    std::fs::write(&rom_path, &rom).unwrap();

    let xml = format!(
        r#"<roms>
  <rom>
    <romid>
      <xmlid>{cal_id}</xmlid>
      <internalidaddress>2000</internalidaddress>
      <internalidstring>{cal_id}</internalidstring>
      <memmodel>SH7058</memmodel>
      <flashmethod>subarucan</flashmethod>
    </romid>
    <scaling name="u8" units="raw" toexpr="x" frexpr="x" format="%.0f" min="0" max="255" inc="1" storagetype="uint8" endian="big"/>
    <table name="Table In RAM" category="Fuel" type="3D" address="3000" scaling="u8">
      <table name="X" type="X Axis" elements="2" address="2ffc" scaling="u8"/>
      <table name="Y" type="Y Axis" elements="2" address="2ffe" scaling="u8"/>
    </table>
    <table name="Table Running RAM" category="Fuel" type="3D" address="3100" scaling="u8">
      <table name="X" type="X Axis" elements="2" address="30fc" scaling="u8"/>
      <table name="Y" type="Y Axis" elements="2" address="30fe" scaling="u8"/>
    </table>
    <table name="Table ROM Only" category="Fuel" type="3D" address="3200" scaling="u8">
      <table name="X" type="X Axis" elements="2" address="31fc" scaling="u8"/>
      <table name="Y" type="Y Axis" elements="2" address="31fe" scaling="u8"/>
    </table>
  </rom>
</roms>"#
    );
    std::fs::write(&defs_path, xml).unwrap();
    (rom_path, defs_path)
}

#[test]
fn editor_rom_load_enumerates_ecu_ram_tables_and_shows_correct_ui_states() {
    let (rom_path, defs_path) = make_test_rom_and_defs("A2TBAM16", "match");

    let session = Session::start(30, None);
    let session_ref = std::sync::Arc::clone(&session);
    session.connect("mock").expect("connect mock");
    let t0 = Instant::now();
    while !session.worker.status.load().connected {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "mock connect timeout"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Pre-populate the connected mock ECU with two tables BEFORE opening the ROM:
    //  - 0x3000 ("Table In RAM"): allocated in RAM, NOT running from RAM
    //  - 0x3100 ("Table Running RAM"): allocated in RAM AND running from RAM
    session.command(WorkerCommand::RamTuneRegister {
        name: "pre_a".into(),
        rom_addr: 0x3000,
        rom_bytes: vec![11, 22, 33, 44],
    });
    session.command(WorkerCommand::RamTuneAllocate {
        rom_addr: 0x3000,
        on: true,
    });
    session.command(WorkerCommand::RamTuneRegister {
        name: "pre_b".into(),
        rom_addr: 0x3100,
        rom_bytes: vec![55, 66, 77, 88],
    });
    session.command(WorkerCommand::RamTuneAllocate {
        rom_addr: 0x3100,
        on: true,
    });
    session.command(WorkerCommand::RamTuneActivate {
        rom_addr: 0x3100,
        on: true,
    });
    let (reply, recv) = std::sync::mpsc::channel();
    session.command(WorkerCommand::RamTuneBarrier { reply });
    let pre = recv
        .recv_timeout(Duration::from_secs(5))
        .expect("pre-populate barrier");
    assert!(
        pre.tables
            .iter()
            .any(|t| t.rom_addr == 0x3000 && t.allocated && !t.active)
    );
    assert!(
        pre.tables
            .iter()
            .any(|t| t.rom_addr == 0x3100 && t.allocated && t.active)
    );

    // Simulate a fresh UI session opening the ROM while the ECU already has
    // those two tables in RAM (clear the published snapshot first to prove
    // open_rom_now() actually probes & enumerates from the ECU).
    session.worker.ramtune.store(std::sync::Arc::new(
        rt_core::snapshot::RamTuneSnapshot::default(),
    ));

    let mut app = RtApp::new(session, "mock", "editor", "");
    app.rom_path_text = rom_path.display().to_string();
    app.defs_path_text = defs_path.display().to_string();
    app.open_rom_now();

    let ctx = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1800.0, 1100.0),
        )),
        ..Default::default()
    };

    // Drive frames until open_rom_now + ECU RAM enumeration completes
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if has_text(&out, "ECU RAM: 2 in RAM (1 running)") {
            assert!(has_text(&out, "Patch capability evidence"));
            assert!(has_text(&out, "2 allocated"));
            assert!(has_text(&out, "1 active"));
            assert!(has_text(&out, "0 pending"));
            assert!(has_text(&out, "B free"));
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "timed out waiting for ROM load + ECU RAM enumeration; texts: {:?}",
            texts(&out).into_iter().map(|(t, _)| t).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Refresh uses the existing guarded sync workflow and does not write RAM.
    let before = session_ref.worker.ramtune.load().pull_seq;
    let click_text = |app: &mut RtApp, label: &str| {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        let button = texts(&out)
            .into_iter()
            .find(|(s, _)| s == label)
            .unwrap_or_else(|| panic!("missing {label}: {:?}", texts(&out)))
            .1
            .center();
        for pressed in [true, false] {
            let mut click = input.clone();
            click.events = vec![
                egui::Event::PointerMoved(button),
                egui::Event::PointerButton {
                    pos: button,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            ctx.run_ui(click, |ui| app.draw_frame(ui))
                .textures_delta
                .clear();
        }
    };
    click_text(&mut app, "Refresh & adopt RAM tables");
    let t0 = Instant::now();
    loop {
        ctx.run_ui(input.clone(), |ui| app.draw_frame(ui))
            .textures_delta
            .clear();
        let rt = session_ref.worker.ramtune.load();
        if rt.pull_seq > before
            && rt
                .tables
                .iter()
                .any(|t| t.name == "Table Running RAM" && t.active)
        {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "RAM manager refresh did not complete"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // The RAM table tree starts expanded.
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if [
            "Allocated (running from ROM)",
            "Table Running RAM",
            "Table In RAM",
        ]
        .iter()
        .all(|text| has_text(&out, text))
        {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "RAM tree rows did not render: {:?}",
            texts(&out)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    click_text(&mut app, "RAM table tree");

    // Capture native map renders separately from the main window. The last
    // opened table renders last, even when several windows remain open.
    ctx.set_embed_viewports(false);
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
    let child = captured.clone();
    let child_input = input.clone();
    Context::set_immediate_viewport_renderer(move |_, mut vp| {
        let mut out = Context::default().run_ui(child_input.clone(), |ui| (vp.viewport_ui_cb)(ui));
        out.textures_delta.clear();
        child.replace(Some(out));
    });
    let map_frame = |app: &mut RtApp| {
        captured.take();
        let mut main = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        main.textures_delta.clear();
        assert!(!has_text(&main, "Revert ▼"));
        captured.take().expect("separate map window")
    };
    click_text(&mut app, "Fuel");
    // Table In RAM: loaded in RAM, NOT running -> "ECU is using ROM",
    // "Run from RAM" and the ROM / ECU RAM switch (and NOT "Load to RAM")
    click_text(&mut app, "Table In RAM");
    let out0 = map_frame(&mut app);
    assert!(
        has_text(&out0, "ECU is using ROM"),
        "expected 'ECU is using ROM' status"
    );
    assert!(
        has_text(&out0, "Run from RAM"),
        "expected 'Run from RAM' button"
    );
    assert!(has_text(&out0, "▶ ROM"), "ROM must be marked as in use");
    assert!(has_text(&out0, "ECU RAM"), "expected the ECU RAM switch");
    assert!(
        !has_text(&out0, "Load to RAM"),
        "must NOT show 'Load to RAM' for table already in RAM"
    );

    // Table Running RAM: running from RAM -> "ECU is using RAM",
    // "Stop RAM run" and the switch (and NOT "Load to RAM")
    click_text(&mut app, "Table Running RAM");
    let out1 = map_frame(&mut app);
    assert!(
        has_text(&out1, "ECU is using RAM"),
        "expected 'ECU is using RAM' status; texts: {:?}",
        texts(&out1).into_iter().map(|(t, _)| t).collect::<Vec<_>>()
    );
    assert!(
        has_text(&out1, "Stop RAM run"),
        "expected 'Stop RAM run' button"
    );
    assert!(has_text(&out1, "▶ ECU RAM"), "RAM must be marked as in use");
    assert!(
        !has_text(&out1, "Load to RAM"),
        "must NOT show 'Load to RAM' for table running from RAM"
    );

    // Table ROM Only: not in RAM -> "Load to RAM"
    click_text(&mut app, "Table ROM Only");
    let out2 = map_frame(&mut app);
    assert!(
        has_text(&out2, "Load to RAM"),
        "expected 'Load to RAM' for ROM-only table"
    );
    assert!(
        !has_text(&out2, "loading to RAM"),
        "must not show loading spinner before load"
    );

    // Pinwheel / loading indicator while Table 2 is loading into RAM:
    // hold a barrier channel open to assert the in-flight spinner + disabled button,
    // then release it and assert the spinner clears.
    let (tx, rx) = std::sync::mpsc::channel();
    app.track_ram_loading(0x3200, 2, rx);
    let out_loading = map_frame(&mut app);
    assert!(
        has_text(&out_loading, "loading to RAM"),
        "expected 'loading to RAM…' label while loading"
    );
    assert!(
        has_text(&out_loading, "Loading…"),
        "expected disabled 'Loading…' button while loading"
    );
    assert!(
        !has_text(&out_loading, "Load to RAM"),
        "must replace 'Load to RAM' while loading"
    );

    drop(tx);
    let out_done = map_frame(&mut app);
    assert!(
        !has_text(&out_done, "loading to RAM"),
        "spinner must clear once barrier completes"
    );
    assert!(
        has_text(&out_done, "Load to RAM"),
        "button must return after barrier completes"
    );
}

#[test]
fn disconnect_reconnect_revalidates_matching_rom_and_skips_mismatched_rom() {
    let (match_rom, match_defs) = make_test_rom_and_defs("A2TBAM16", "reconn_match");
    let (other_rom, other_defs) = make_test_rom_and_defs("OTHERROM", "reconn_mismatch");

    let session = Session::start(30, None);
    let session_ref = std::sync::Arc::clone(&session);
    session.connect("mock").expect("connect mock");
    let t0 = Instant::now();
    while !session.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut app = RtApp::new(session, "mock", "editor", "");
    app.rom_path_text = match_rom.display().to_string();
    app.defs_path_text = match_defs.display().to_string();
    app.open_rom_now();

    let ctx = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    // Wait for initial ROM load + RAM-tune ready
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if has_text(&out, "ECU RAM tuning ready") {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session_ref.worker.ramtune.load().supported);

    // Disconnect while ROM stays open in the editor
    session_ref.disconnect().expect("disconnect");
    let t0 = Instant::now();
    while session_ref.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut out_disc = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out_disc.textures_delta.clear();
    assert!(!session_ref.worker.ramtune.load().probed);

    // Reconnect to a matching A2TBAM16 mock ECU -> draw_frame must detect the
    // transition, verify the ROM ID matches, and re-validate dynamic RAM tuning
    session_ref.connect("mock").expect("reconnect mock");
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if has_text(&out, "ECU connected · ECU RAM tuning ready") {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "expected reconnect RAM-tune validation; texts: {:?}",
            texts(&out).into_iter().map(|(t, _)| t).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session_ref.worker.ramtune.load().probed);
    assert!(session_ref.worker.ramtune.load().supported);

    // Now load a DIFFERENT ROM ("OTHERROM") while connected to the A2TBAM16 ECU,
    // then disconnect & reconnect -> no RAM-tuning checks should run
    app.rom_path_text = other_rom.display().to_string();
    app.defs_path_text = other_defs.display().to_string();
    app.open_rom_now();
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if has_text(
            &out,
            "connected ECU ROM does not match (RAM tuning skipped)",
        ) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!session_ref.worker.ramtune.load().probed);
    assert!(!session_ref.worker.ramtune.load().supported);

    // Disconnect + reconnect with the mismatched ROM still open -> still skipped
    session_ref.disconnect().expect("disconnect");
    let t0 = Instant::now();
    while session_ref.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut out_disc2 = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out_disc2.textures_delta.clear();

    session_ref.connect("mock").expect("reconnect mock 2");
    let t0 = Instant::now();
    loop {
        let mut out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        if has_text(
            &out,
            "ECU connected · connected ECU ROM does not match (RAM tuning skipped)",
        ) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!session_ref.worker.ramtune.load().probed);
    assert!(!session_ref.worker.ramtune.load().supported);
}

#[test]
fn another_revision_of_the_ecus_rom_can_be_written_but_not_ram_tuned_until_accepted() {
    use egui::{Event, Modifiers, PointerButton};
    let (rom, defs) = make_test_rom_and_defs("A2TBAM16", "revision");
    let mut image = std::fs::read(&rom).unwrap();
    image.resize(0x10_0000, 0);
    image[0xFFB80..0xFFB84].copy_from_slice(&0x2000u32.to_be_bytes());
    image[0xFFB84..0xFFB88].copy_from_slice(&0xF_FAF7u32.to_be_bytes());
    std::fs::write(&rom, image).unwrap();

    let session = Session::start(30, None);
    session.connect("mock").expect("connect mock");
    let t0 = Instant::now();
    while !session.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut app = RtApp::new(session, "mock", "editor", "");
    app.rom_path_text = rom.display().to_string();
    app.defs_path_text = defs.display().to_string();
    app.open_rom_now();

    let ctx = Context::default();
    let frame = |app: &mut RtApp, events: Vec<Event>| {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(
                egui::Pos2::ZERO,
                egui::pos2(1800.0, 1100.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.draw_frame(ui));
        out.textures_delta.clear();
        out
    };
    let wait = |app: &mut RtApp, text: &str| {
        let t0 = Instant::now();
        loop {
            let out = frame(app, vec![]);
            if has_text(&out, text) {
                return out;
            }
            let seen: Vec<_> = texts(&out).into_iter().map(|(t, _)| t).collect();
            assert!(t0.elapsed() < Duration::from_secs(10), "{text}: {seen:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let out = wait(
        &mut app,
        "has another revision of this ROM (RAM tuning off)",
    );
    assert!(has_text(&out, "RAM tuning is off"));
    let out = wait(&mut app, "Use this ROM anyway");
    let (_, button) = texts(&out)
        .into_iter()
        .find(|(t, _)| t == "Use this ROM anyway")
        .unwrap();
    let pos = button.center();
    frame(&mut app, vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let click = Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(&mut app, vec![click]);
    }
    let out = wait(&mut app, "ECU RAM tuning ready");
    assert!(has_text(&out, "You chose to use this one anyway"));
    assert!(!has_text(&out, "Use this ROM anyway"));
}
