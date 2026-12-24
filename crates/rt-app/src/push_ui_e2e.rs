use std::time::{Duration, Instant};

use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Shape};
use rt_comms::{
    ecusim::EcuSim,
    mockphy::MockCanPhy,
    phy::{CanFrame, Framing, Phy},
    worker::WorkerCommand,
};
use rt_core::{dynamic_push_v2 as wire, error::Result};

use crate::{app::RtApp, session::Session};

#[test]
fn disconnected_logger_only_shows_poll() {
    let session = Session::start(30, None);
    let ctx = Context::default();
    let mut app = RtApp::new(session, "mock", "logger", "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Poll").next().is_some());
    assert!(texts(&out, "Push").next().is_none());
    assert!(texts(&out, "20 Hz").next().is_none());
    assert!(texts(&out, "Poll only").next().is_none());
    // The list fills the height: rows reach well below the middle.
    assert!(texts(&out, "Poll").any(|p| p.y > 540.0));
}

#[test]
fn fixed_broadcast_columns_are_not_added_to_live_logging() {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    assert!(
        !session
            .column_list()
            .iter()
            .any(|(name, _)| name.starts_with("BC "))
    );
    for tab in ["logger", "telemetry"] {
        let ctx = Context::default();
        let mut app = RtApp::new(session.clone(), "mock", tab, "");
        frame(&ctx, &mut app, vec![]);
        let out = frame(&ctx, &mut app, vec![]);
        assert!(!has_push_footer(&out));
        for name in [
            "BC Manifold Rel Pressure",
            "BC Ethanol",
            "BC Wideband Lambda",
        ] {
            assert!(texts(&out, name).next().is_none());
        }
    }
}

#[test]
fn historical_fixed_and_v1_columns_remain_visible_in_file_telemetry() {
    let session = Session::start(30, None);
    let dir = std::env::temp_dir().join(format!("rt-historical-push-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("old-take.csv");
    std::fs::write(
        &path,
        "sample,time,BC Ethanol [%],Push RPM [rpm]\n1,0,38,1000\n2,0.1,40,1100\n",
    )
    .unwrap();
    let ctx = Context::default();
    let mut app = RtApp::new(session, "mock", "telemetry", "");
    app.start_log_load(path);
    until(|| {
        frame(&ctx, &mut app, vec![]);
        app.log_data.is_some()
    });
    let out = frame(&ctx, &mut app, vec![]);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(texts(&out, "BC Ethanol").next().is_some());
    assert!(texts(&out, "Push RPM").next().is_some());
    assert!(!has_push_footer(&out));
}

struct BeaconPhy {
    mock: MockCanPhy,
    beacons: std::sync::mpsc::Receiver<[u8; 8]>,
    subscribed: bool,
}

impl Phy for BeaconPhy {
    fn initialize(&mut self) -> Result<()> {
        self.mock.initialize()
    }
    fn terminate(&mut self) {
        self.mock.terminate();
    }
    fn framing(&self) -> Framing {
        self.mock.framing()
    }
    fn read(&mut self, n: usize, timeout: u32) -> Vec<CanFrame> {
        self.mock.read(n, timeout)
    }
    fn write(&mut self, id: u32, data: &[u8], timeout: u32) -> Result<()> {
        self.mock.write(id, data, timeout)
    }
    fn clear_buffers(&mut self) {
        self.mock.clear_buffers();
    }
    fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
        assert_eq!(
            ids,
            [wire::DATA_ID],
            "default logging should subscribe to Push only"
        );
        self.subscribed = true;
        Ok(true)
    }
    fn take_raw(&mut self) -> Vec<CanFrame> {
        if !self.subscribed {
            return vec![];
        }
        self.beacons
            .try_iter()
            .map(|data| CanFrame {
                id: wire::DATA_ID,
                data: data.to_vec(),
            })
            .collect()
    }
}

fn attach_beacon_mock(session: &Session) -> std::sync::mpsc::Sender<[u8; 8]> {
    let (tx, beacons) = std::sync::mpsc::channel();
    let phy = BeaconPhy {
        mock: MockCanPhy::new(EcuSim::new()),
        beacons,
        subscribed: false,
    };
    session.command(WorkerCommand::Connect {
        phy: Box::new(phy),
        label: "push-test".into(),
    });
    until(|| session.worker.status.load().connected);
    tx
}

fn assert_poll_only(ctx: &Context, app: &mut RtApp) {
    let out = frame(ctx, app, vec![]);
    assert!(texts(&out, "Poll").next().is_some());
    assert!(texts(&out, "Push").next().is_none());
    assert!(!has_push_footer(&out));
}

#[test]
fn logger_discovers_compatible_push_while_hidden_and_stopped() {
    let session = Session::start(30, None);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock", "logger", "");
    frame(&ctx, &mut app, vec![]);
    let beacons = attach_beacon_mock(&session);
    assert_poll_only(&ctx, &mut app);

    beacons.send(rt_core::dynamic_push::CAPABILITY).unwrap();
    until(|| {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .diagnostics
            .v1_idle_beacons
            == 1
    });
    assert_poll_only(&ctx, &mut app);

    let mut other_catalog = wire::CAPABILITY;
    other_catalog[7] ^= 1;
    beacons.send(other_catalog).unwrap();
    until(|| {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .catalog_mismatch
    });
    assert_poll_only(&ctx, &mut app);

    beacons.send(wire::CAPABILITY).unwrap();
    until(|| {
        !session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .available
            .is_empty()
    });
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Push").next().is_some());
    assert!(!has_push_footer(&out));
    assert!(!session.worker.status.load().running);

    session
        .configure_dynamic_push_v2(vec![("RPM".into(), 100)])
        .unwrap();
    beacons.send(other_catalog).unwrap();
    until(|| {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .catalog_mismatch
    });
    assert!(
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .selected
            .is_empty(),
        "a mismatched catalog must not lock the Poll fallback on with no Push controls"
    );
    assert_poll_only(&ctx, &mut app);
}

#[test]
#[ignore = "set A2TB_KNOCK_SLOTS_XML to the recorder logger XML"]
fn bench_knock_beacon_offers_all_slots_in_logger() {
    let path = std::env::var_os("A2TB_KNOCK_SLOTS_XML").unwrap();
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let session = Session::start(30, Some(defs));
    let beacons = attach_beacon_mock(&session);
    // Captured on 0x643. The legacy idle beacon follows the v2 announcement.
    beacons
        .send([0xd3, 0x52, 0x4c, 0x82, 0x3e, 0xdd, 0x62, 0xf0])
        .unwrap();
    beacons.send(rt_core::dynamic_push::CAPABILITY).unwrap();
    until(|| {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .diagnostics
            .v1_idle_beacons
            > 0
    });
    let status = session.worker.status.load_full();
    let push = &status.dynamic_push_v2;
    assert!(push.capable && !push.catalog_mismatch);
    assert_eq!(push.available.len(), 64);
    for slot in 0..4 {
        assert!(
            push.available
                .contains(&(format!("A2TB Knock Edge Slot {slot}"), 61 + slot))
        );
    }
    let ctx = Context::default();
    let mut app = RtApp::new(session, "mock", "logger", "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Push").next().is_some());
}

#[test]
#[ignore = "set A2TB_KNOCK_SLOTS_XML to the recorder logger XML"]
fn a2tb_push_stage_profiles_follow_both_catalogs() {
    use rt_agent::registry::call;
    use rt_core::assist::STAGES;
    use serde_json::json;
    let path = std::env::var_os("A2TB_KNOCK_SLOTS_XML").unwrap();
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let session = Session::start(30, Some(defs));
    let beacons = attach_beacon_mock(&session);
    for catalog in [wire::CatalogId::A2Tb000n, wire::CatalogId::A2Tb000nKnock] {
        beacons.send(catalog.capability()).unwrap();
        let size = if catalog == wire::CatalogId::A2Tb000n {
            60
        } else {
            64
        };
        until(|| session.worker.status.load().dynamic_push_v2.available.len() == size);
        let status = session.worker.status.load_full();
        let available = &status.dynamic_push_v2.available;
        let list = call(&session, "list_logging_profiles", &json!({}), "ui").unwrap();
        for stage in STAGES {
            let name = stage.push_name();
            let pr = list["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .unwrap();
            let rates = pr["push"].as_object().unwrap();
            let params = pr["params"].as_array().unwrap();
            for param in params {
                let n = param.as_str().unwrap();
                assert!(!n.starts_with("A2TB Knock "));
                assert_eq!(rates.contains_key(n), available.iter().any(|(a, _)| a == n));
            }
            assert_eq!(rates["Engine Speed"], 100);
            assert_eq!(rates["Engine Load (4-Byte)*"], 100);
            assert_eq!(
                rates.values().filter(|v| **v == 100).count(),
                rates.len().min(12)
            );
            assert!(rates.values().all(|v| *v == 20 || *v == 100));
            let applied = call(&session, "apply_logging_profile", pr, "ui").unwrap();
            assert_eq!(applied["push"], rates.len());
            until(|| {
                let st = session.worker.status.load();
                let selected = &st.dynamic_push_v2.selected;
                selected.len() == rates.len() && selected.iter().all(|(n, hz)| rates[n] == *hz)
            });
        }
    }
}

#[test]
fn compatible_beacon_without_matching_definitions_keeps_push_hidden() {
    let defs = rt_core::loggerdef::LoggerDef::load_from_bytes(
        "test.xml",
        br#"
        <logger><ecuparam id="E999" name="Test Poll Channel">
          <ecu id="52125A5007"><address length="1">0xFF1234</address></ecu>
          <conversions><conversion units="test" expr="x"/></conversions>
        </ecuparam></logger>
    "#,
    )
    .unwrap();
    let session = Session::start(30, Some(defs));
    let beacons = attach_beacon_mock(&session);
    assert!(
        session
            .column_list()
            .iter()
            .any(|(name, _)| name == "Test Poll Channel")
    );
    beacons.send(wire::CAPABILITY).unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    assert!(
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .available
            .is_empty()
    );
    let ctx = Context::default();
    let mut app = RtApp::new(session, "mock", "logger", "");
    frame(&ctx, &mut app, vec![]);
    assert_poll_only(&ctx, &mut app);
}

fn until(mut pred: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !pred() {
        assert!(Instant::now() < end, "condition did not become true");
        std::thread::sleep(Duration::from_millis(10));
    }
}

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

fn texts<'a>(out: &'a FullOutput, expected: &'a str) -> impl Iterator<Item = Pos2> + 'a {
    out.shapes
        .iter()
        .filter_map(move |shape| match &shape.shape {
            Shape::Text(s) if s.galley.text() == expected => {
                let p = s.pos + s.galley.rect.center().to_vec2(); // right for any alignment
                shape.clip_rect.contains(p).then_some(p)
            }
            _ => None,
        })
}

fn has_push_footer(out: &FullOutput) -> bool {
    out.shapes.iter().any(|s| match &s.shape {
        Shape::Text(t) => {
            t.galley.text().starts_with("Push v2 ") || t.galley.text().starts_with("push ")
        }
        _ => false,
    })
}

fn click(ctx: &Context, app: &mut RtApp, pos: Pos2) -> FullOutput {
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
    frame(ctx, app, vec![Event::PointerMoved(pos)])
}

fn scroll_panel(ctx: &Context, app: &mut RtApp, point: Pos2) -> FullOutput {
    frame(ctx, app, vec![Event::PointerMoved(point)]);
    frame(
        ctx,
        app,
        vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Unknown,
            delta: egui::vec2(0.0, -1400.0),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        }],
    );
    frame(ctx, app, vec![])
}

/// The button with this text in a channel's row.
fn row_button(out: &FullOutput, channel: &str, text: &str) -> Option<Pos2> {
    let head = texts(out, "Channel").next()?;
    let row = texts(out, channel).find(|p| p.y > head.y && p.x < head.x + 300.0)?;
    texts(out, text).find(|p| p.x > row.x && (p.y - row.y).abs() < 18.0)
}

fn push_mock() -> (std::sync::Arc<Session>, Context, RtApp) {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock", "logger", "");
    // Not the store of whoever runs the tests: it may hold a gauge layout.
    *session.store_root.lock().unwrap() =
        std::env::temp_dir().join(format!("rt-push-no-store-{}", std::process::id()));
    frame(&ctx, &mut app, vec![]);
    (session, ctx, app)
}

fn poll_enabled(session: &Session, name: &str) -> bool {
    let i = session.column_list().iter().position(|c| c.0 == name);
    let gauges = session.worker.gauges.lock().unwrap();
    i.and_then(|i| gauges.enabled().get(i).copied())
        .unwrap_or(false)
}

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn expanded_catalog_rows_scroll_in_one_list_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let session = Session::start(30, Some(defs));
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.available.len() == 60);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock", "logger", "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    let first = session.column_list()[0].0.clone();
    assert!(texts(&out, "Poll only").next().is_some());
    let row = row_button(&out, &first, "Poll").expect("first row visible");
    let out = scroll_panel(&ctx, &mut app, row);
    assert!(
        row_button(&out, &first, "Poll").is_none(),
        "scrolled out of view"
    );
    let drawn = texts(&out, "Poll").count();
    assert!((5..60).contains(&drawn), "only rows in view: {drawn}");
}

#[test]
fn search_and_poll_menu_preserve_hidden_channels() {
    let (session, ctx, mut app) = push_mock();
    session.command(WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into()],
    });
    until(|| poll_enabled(&session, "RPM") && !poll_enabled(&session, "IAT"));
    let out = frame(&ctx, &mut app, vec![]);
    let find = texts(&out, "Find a channel").next().unwrap();
    click(&ctx, &mut app, find);
    frame(&ctx, &mut app, vec![Event::Text("\u{b0}c  iAt".into())]);
    let choose = |app: &mut RtApp, item: &str| {
        let out = frame(&ctx, app, vec![]);
        assert!(row_button(&out, "IAT", "Poll").is_some());
        assert!(row_button(&out, "RPM", "Poll").is_none());
        let menu = texts(&out, "Poll \u{25be}").next().unwrap();
        let out = click(&ctx, app, menu);
        let item = texts(&out, item).next().unwrap();
        click(&ctx, app, item);
    };
    choose(&mut app, "Poll all shown");
    until(|| poll_enabled(&session, "IAT"));
    assert!(poll_enabled(&session, "RPM"));
    choose(&mut app, "Poll none shown");
    until(|| !poll_enabled(&session, "IAT"));
    assert!(poll_enabled(&session, "RPM"));

    click(&ctx, &mut app, find);
    frame(&ctx, &mut app, vec![Event::Text("zz".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "No channels match.").next().is_some());
}

#[test]
fn channel_rows_stage_push_stop_and_fall_back_to_poll() {
    let (session, ctx, mut app) = push_mock();
    let selected = || {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .selected
            .clone()
    };
    let press = |app: &mut RtApp, channel: &str, text: &str| {
        let out = frame(&ctx, app, vec![]);
        let pos = row_button(&out, channel, text)
            .unwrap_or_else(|| panic!("no {text} button for {channel}"));
        click(&ctx, app, pos)
    };
    let apply = |app: &mut RtApp| {
        let out = frame(&ctx, app, vec![]);
        let pos = texts(&out, "Apply").next().expect("Apply button");
        click(&ctx, app, pos);
    };
    let out = frame(&ctx, &mut app, vec![]);
    assert!(row_button(&out, "IAT", "Poll only").is_some());
    assert!(row_button(&out, "IAT", "20 Hz").is_none());

    // One source per channel, and nothing is sent before Apply.
    press(&mut app, "RPM", "20 Hz");
    press(&mut app, "RPM", "100 Hz");
    let out = frame(&ctx, &mut app, vec![]); // the footer grew for Apply
    assert!(texts(&out, "1 Push change not sent yet").next().is_some());
    assert!(texts(&out, "100 messages/s").next().is_some());
    assert!(selected().is_empty());
    let undo = texts(&out, "Undo").next().unwrap();
    click(&ctx, &mut app, undo);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "0 messages/s").next().is_some());
    press(&mut app, "RPM", "100 Hz");
    apply(&mut app);
    until(|| selected() == [("RPM".into(), 100)]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Press Start to stream").next().is_some());
    assert!(
        texts(&out, "Push 100 Hz").next().is_some(),
        "gauge shows its source"
    );

    // Clicking Poll falls back to polling; clicking a lit button stops.
    press(&mut app, "RPM", "Poll");
    apply(&mut app);
    until(|| selected().is_empty());
    assert!(poll_enabled(&session, "RPM"));
    press(&mut app, "RPM", "100 Hz");
    apply(&mut app);
    until(|| selected().len() == 1);
    until(|| app_is_settled(&ctx, &mut app));
    press(&mut app, "RPM", "100 Hz");
    apply(&mut app);
    until(|| selected().is_empty() && !poll_enabled(&session, "RPM"));

    press(&mut app, "RPM", "100 Hz");
    apply(&mut app);
    until(|| selected().len() == 1);
    session.command(WorkerCommand::Start);
    until(|| session.worker.status.load().dynamic_push_v2.fresh == ["RPM"]);
    until(|| session.worker.status.load().push_hz > 0.0);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(has_push_footer(&out));
    session.disconnect().unwrap();
    until(|| !session.worker.status.load().connected);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Push").next().is_none());
    assert!(!has_push_footer(&out));
    let status = session.worker.status.load();
    assert_eq!(status.push_hz, 0.0);
    assert!(!status.dynamic_push_v2.active);
    assert!(status.dynamic_push_v2.available.is_empty());
    assert!(status.dynamic_push_v2.selected.is_empty());
    assert!(status.dynamic_push_v2.fresh.is_empty());
}

/// No staged change left on screen.
fn app_is_settled(ctx: &Context, app: &mut RtApp) -> bool {
    let out = frame(ctx, app, vec![]);
    texts(&out, "Apply").next().is_none()
}

#[test]
fn profiles_keep_push_rates_but_hide_without_push() {
    let root = std::env::temp_dir().join(format!("rt-push-profile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (session, ctx, mut app) = push_mock();
    *session.store_root.lock().unwrap() = root.clone();
    let store = || rt_core::tunestore::Store::open(&root).unwrap();
    app.use_test_store(store());
    session
        .configure_dynamic_push_v2(vec![("RPM".into(), 100)])
        .unwrap();
    session.command(WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into(), "IAT".into()],
    });
    until(|| poll_enabled(&session, "IAT"));
    frame(&ctx, &mut app, vec![]);
    assert!(app.save_profile_for_test("Pull"));
    let saved = store().get_profile("Pull").unwrap();
    assert_eq!(saved.params, ["IAT", "RPM"]);
    assert_eq!(saved.push.as_ref().unwrap()["RPM"], 100);

    // Loading restores both kinds.
    session.configure_dynamic_push_v2(vec![]).unwrap();
    session.command(WorkerCommand::ApplyParamSelection { names: vec![] });
    until(|| !poll_enabled(&session, "RPM"));
    app.load_profile_for_test("Pull");
    until(|| {
        session.worker.status.load().dynamic_push_v2.selected == [("RPM".into(), 100)]
            && poll_enabled(&session, "IAT")
    });
    // The list follows what the profile switched on.
    until(|| {
        let out = frame(&ctx, &mut app, vec![]);
        texts(&out, "Push 100 Hz · 1").next().is_some() && texts(&out, "Poll · 1").next().is_some()
    });

    // Hide built-in and personal Push choices without deleting the rates.
    session.disconnect().unwrap();
    until(|| !session.worker.status.load().connected);
    let beacons = attach_beacon_mock(&session);
    let out = frame(&ctx, &mut app, vec![]);
    let picker = texts(&out, "(none)").next().unwrap();
    let menu = click(&ctx, &mut app, picker);
    assert!(
        texts(&menu, "Built-in tuning profiles · Poll")
            .next()
            .is_some()
    );
    assert!(
        texts(&menu, "Built-in tuning profiles · Push")
            .next()
            .is_none()
    );
    assert!(texts(&menu, "Pull").next().is_none());
    assert_eq!(store().get_profile("Pull").unwrap().push, saved.push);
    click(&ctx, &mut app, picker);
    beacons.send(wire::CAPABILITY).unwrap();
    until(|| session.worker.status.load().push_available());
    let out = frame(&ctx, &mut app, vec![]);
    let picker = texts(&out, "(none)").next().unwrap();
    let menu = click(&ctx, &mut app, picker);
    assert!(
        texts(&menu, "Built-in tuning profiles · Push")
            .next()
            .is_some()
    );
    assert!(texts(&menu, "Pull").next().is_some());

    // Selecting a built-in Push profile applies Push rates; disconnecting hides it again.
    let push_stage = rt_core::assist::STAGES[0].push_name();
    let item = texts(&menu, &push_stage).next().unwrap();
    click(&ctx, &mut app, item);
    until(|| {
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .selected
            .iter()
            .any(|(n, hz)| n == "RPM" && *hz == 100)
    });
    session.disconnect().unwrap();
    until(|| !session.worker.status.load().connected);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, &push_stage).next().is_none());
    assert!(texts(&out, "(none)").next().is_some());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn ai_pane_collapses_remembers_and_still_shows_waiting_approvals() {
    let dir = std::env::temp_dir().join(format!("rt-ai-pane-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    std::fs::write(&config, r#"{"ai":{"model":"demo"}}"#).unwrap();
    let session = Session::start(30, None);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock", "manager", "");
    app.use_settings(config.clone());
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "agent policy:").next().is_some());

    let toggle = texts(&out, "« AI").next().unwrap();
    let out = click(&ctx, &mut app, toggle);
    assert!(texts(&out, "agent policy:").next().is_none());
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"ai":{"model":"demo"}, "ai_pane":{"open":false}})
    );

    // A restart keeps it hidden, but a request for approval is announced.
    let mut app = RtApp::new(session.clone(), "mock", "manager", "");
    app.use_settings(config);
    session.set_policy(rt_agent::policy::Policy::Confirm);
    let _ = rt_agent::registry::call(
        &session,
        "connect",
        &serde_json::json!({"driver": "mock"}),
        "agent",
    );
    assert_eq!(session.pending.lock().unwrap().len(), 1);
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    let badge = texts(&out, "» AI · 1 to approve").next().unwrap();
    let out = click(&ctx, &mut app, badge);
    assert!(texts(&out, "Approve").next().is_some());
    std::fs::remove_dir_all(dir).unwrap();
}
