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
    let mut app = RtApp::new(session, "mock".into(), "logger".into(), "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Poll").next().is_some());
    assert!(texts(&out, "Push").next().is_none());
    // Check the rendered Poll list below its old half-height clipping boundary.
    assert!(out.shapes.iter().any(|s| matches!(&s.shape, Shape::Text(t)
        if t.pos.y > 540.0 && s.clip_rect.contains(t.pos) && t.pos.x < 300.0)));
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
        let mut app = RtApp::new(session.clone(), "mock".into(), tab.into(), "");
        frame(&ctx, &mut app, vec![]);
        let out = frame(&ctx, &mut app, vec![]);
        assert!(!has_push_footer(&out));
        for field in rt_core::broadcastdef::layout_a2tbam16()
            .iter()
            .flat_map(|msg| msg.fields)
        {
            assert!(texts(&out, field.name).next().is_none());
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
    let mut app = RtApp::new(session, "mock".into(), "telemetry".into(), "");
    app.start_log_load(path);
    until(|| {
        frame(&ctx, &mut app, vec![]);
        app.telem_source_file
    });
    let out = frame(&ctx, &mut app, vec![]);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(texts(&out, "BC Ethanol [%]").next().is_some());
    assert!(texts(&out, "Push RPM [rpm]").next().is_some());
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
    let mut app = RtApp::new(session.clone(), "mock".into(), "logger".into(), "");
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
    let mut app = RtApp::new(session, "mock".into(), "logger".into(), "");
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
                let p = Rect::from_min_size(s.pos, s.galley.size()).center();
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

#[test]
fn expanded_logger_poll_and_push_scroll_independently() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        return;
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let session = Session::start(30, Some(defs));
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.available.len() == 60);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock".into(), "logger".into(), "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    let push_head = texts(&out, "Push").next().unwrap();
    let push_row = texts(&out, "20 Hz").next().unwrap();
    let first_name = session.column_list()[0].0.clone();
    let poll_row = |out: &FullOutput| {
        texts(out, &first_name).find(|p| p.y < push_head.y && p.x > push_head.x - 40.0)
    };
    let first_poll = poll_row(&out).expect("first Poll row visible");
    let first_push_name = session.worker.status.load().dynamic_push_v2.available[0]
        .0
        .clone();
    let first_push = |out: &FullOutput| texts(out, &first_push_name).find(|p| p.y > push_head.y);
    assert!(first_push(&out).is_some());
    let out = scroll_panel(&ctx, &mut app, first_poll);
    assert!(
        poll_row(&out).is_none(),
        "Poll wheel scrolls the top row away"
    );
    assert_eq!(texts(&out, "20 Hz").next(), Some(push_row));
    assert!(
        first_push(&out).is_some(),
        "Poll wheel does not scroll Push"
    );
    let out = scroll_panel(&ctx, &mut app, push_row);
    assert!(
        first_push(&out).is_none(),
        "Push wheel scrolls its first row away"
    );
    assert!(poll_row(&out).is_none(), "Push wheel does not reset Poll");
}

#[test]
fn filtered_poll_bulk_actions_preserve_hidden_channels() {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().connected);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock".into(), "logger".into(), "");
    let cols = session.column_list();
    let index = |name: &str| cols.iter().position(|c| c.0 == name).unwrap();
    let enabled = |name: &str| {
        session
            .worker
            .latest
            .load()
            .enabled
            .get(index(name))
            .copied()
    };
    session.command(WorkerCommand::ApplyParamSelection {
        names: vec!["RPM".into()],
    });
    session.command(WorkerCommand::Start);
    until(|| enabled("RPM") == Some(true) && enabled("IAT") == Some(false));
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    click(
        &ctx,
        &mut app,
        texts(&out, "Filter parameters…").next().unwrap(),
    );
    frame(&ctx, &mut app, vec![Event::Text("°c  iAt".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "1 shown").next().is_some());
    let out = click(&ctx, &mut app, texts(&out, "All shown").next().unwrap());
    until(|| enabled("IAT") == Some(true));
    assert_eq!(enabled("RPM"), Some(true));
    click(&ctx, &mut app, texts(&out, "None shown").next().unwrap());
    until(|| enabled("IAT") == Some(false));
    assert_eq!(enabled("RPM"), Some(true));
}

#[test]
fn logger_search_filters_both_lists_without_losing_push_drafts() {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock".into(), "logger".into(), "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    click(
        &ctx,
        &mut app,
        texts(&out, "Filter parameters…").next().unwrap(),
    );
    frame(&ctx, &mut app, vec![Event::Text("rPm".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    let x = texts(&out, "Poll").next().unwrap().x;
    let sidebar = |p: &Pos2| (x - 40.0..x + 305.0).contains(&p.x);
    assert_eq!(texts(&out, "RPM").filter(sidebar).count(), 2);
    assert!(texts(&out, "IAT").filter(sidebar).next().is_none());
    let out = click(&ctx, &mut app, texts(&out, "100 Hz").next().unwrap());
    let out = click(&ctx, &mut app, texts(&out, "Clear filter").next().unwrap());
    assert!(texts(&out, "IAT").filter(sidebar).next().is_some());
    click(
        &ctx,
        &mut app,
        texts(&out, "Filter parameters…").next().unwrap(),
    );
    frame(&ctx, &mut app, vec![Event::Text("zznotfound".into())]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "No Poll matches").next().is_some());
    assert!(texts(&out, "No Push matches").next().is_some());
    assert!(
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .selected
            .is_empty()
    );
    click(&ctx, &mut app, texts(&out, "Apply Push").next().unwrap());
    until(|| session.worker.status.load().dynamic_push_v2.selected == vec![("RPM".into(), 100)]);
}

#[test]
fn logger_push_row_stages_one_rate_and_receives_samples() {
    let session = Session::start(30, None);
    session.connect("mock").unwrap();
    until(|| session.worker.status.load().dynamic_push_v2.capable);
    let ctx = Context::default();
    let mut app = RtApp::new(session.clone(), "mock".into(), "logger".into(), "");
    frame(&ctx, &mut app, vec![]);
    let out = frame(&ctx, &mut app, vec![]);
    let poll = texts(&out, "Poll").next().expect("Poll list heading");
    let push = texts(&out, "Push").next().expect("Push list heading");
    assert!(poll.y < push.y);
    assert!(texts(&out, "Dynamic push v1 · off").next().is_none());
    assert!(texts(&out, "No push signal").next().is_none());
    let rpm: Vec<_> = texts(&out, "RPM")
        .filter(|p| (push.x - 40.0..push.x + 305.0).contains(&p.x) && p.y > push.y)
        .collect();
    assert_eq!(
        rpm.len(),
        1,
        "one Push row for the exact eligible parameter: {:?}",
        out.shapes
            .iter()
            .filter_map(|s| if let Shape::Text(t) = &s.shape {
                (t.pos.y > push.y && t.pos.x < 500.0).then(|| (t.galley.text(), t.pos, s.clip_rect))
            } else {
                None
            })
            .collect::<Vec<_>>()
    );
    assert!(
        texts(&out, "IAT").all(|p| p.y < push.y || !(push.x - 40.0..push.x + 305.0).contains(&p.x))
    );
    let rate = |label| {
        texts(&out, label)
            .find(|p| (p.y - rpm[0].y).abs() < 4.0)
            .unwrap()
    };
    click(&ctx, &mut app, rate("20 Hz"));
    let ready = click(&ctx, &mut app, rate("100 Hz"));
    assert!(
        session
            .worker
            .status
            .load()
            .dynamic_push_v2
            .selected
            .is_empty(),
        "editing must not apply"
    );
    click(
        &ctx,
        &mut app,
        texts(&ready, "Apply Push")
            .next()
            .expect("Apply Push button"),
    );
    until(|| session.worker.status.load().dynamic_push_v2.selected == [("RPM".into(), 100)]);
    let out = frame(&ctx, &mut app, vec![]);
    assert!(texts(&out, "Staged (press Start)").next().is_some());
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
