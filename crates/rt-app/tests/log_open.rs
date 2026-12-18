//! regression: "Open log..." hangs on 'parsing...' with a spinner.
//! The parse ran fine but RtApp::new built log_tx and log_rx from TWO
//! separate unbounded() calls (orphaned halves), so the result never
//! reached the UI. 329 KB parsed in microseconds; the spinner spun
//! forever. This test drives the real seam and requires the parse
//! result to arrive on the app's channel.

use rt_app::app::RtApp;
use rt_app::session::Session;

/// every text shape drawn this frame, as (text, rect) pairs (screen coords)
fn find_text(out: &egui::FullOutput, needle: &str) -> Option<egui::Rect> {
    for cs in &out.shapes {
        if let egui::Shape::Text(ts) = &cs.shape {
            let r = egui::Rect::from_min_size(ts.pos, ts.galley.rect.size());
            let txt = ts.galley.text();
            if txt == needle || txt.contains(needle) {
                return Some(r);
            }
        }
    }
    None
}

#[test]
fn log_open_result_arrives_on_the_app_channel() {
    let session = Session::start(30, None);
    let mut app = RtApp::new(session, "mock".into(), "telemetry".into(), "");

    let path = std::env::temp_dir().join(format!(
        "rt_log_open_test_{}_{}/take.csv",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "sample,time,RPM,CLT\n1,0.000,1000.0,179.6\n2,0.033,1010.0,179.7\n3,0.067,1020.0,179.8\n",
    )
    .unwrap();

    app.start_log_load(path.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let got = loop {
        if let Some(r) = app.poll_log_load() {
            break Some(r);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let _ = std::fs::remove_dir_all(path.parent().unwrap());

    let got = got.expect("parse result must reach the UI channel (orphaned-channel bug)");
    let ld = got.expect("log should parse cleanly");
    assert_eq!(ld.names, vec!["RPM", "CLT"]);
    assert_eq!(ld.times_ms.len(), 3);
    assert_eq!(ld.columns.len(), 2);
    assert!(ld.columns[0][2] > 1000.0);
}

// ---- activity overview algorithm ----

use rt_app::app::log_activity_overview;
use rt_comms::worker::LogData;

#[test]
fn overview_pins_knock_events_red_but_never_correction() {
    let n = 300usize;
    let times_ms: Vec<f64> = (0..n).map(|i| (i as f64) * 100.0).collect();
    let rpm: Vec<f64> = (0..n).map(|i| 1000.0 + i as f64).collect(); // active everywhere
    let knock1: Vec<f64> = (0..n)
        .map(|i| if (150..160).contains(&i) { -8.0 } else { -1.0 }) // real hits vs -1 no-event sentinel
        .collect();
    let kca: Vec<f64> = (0..n)
        .map(|i| -32.0 - 32.0 * ((i / 7) % 2) as f64) // always nonzero
        .collect();
    let ld = LogData {
        markers: Vec::new(),
        path: std::path::PathBuf::from("x.csv"),
        names: vec![
            "RPM".into(),
            "Knock Sensor 1".into(),
            "Knock Correction Advance".into(),
            "Knock Sensor 2".into(),
        ],
        times_ms,
        columns: vec![rpm, knock1, kca, vec![-1.0; n]],
    };
    let cells = log_activity_overview(&ld, 30, None);
    assert_eq!(cells.len(), 30);
    // t=15000..15900 of 0..29900 => bucket 15 pinned red
    assert!(
        cells[15].knock && cells[15].score == 1.0,
        "knock bucket must be full red"
    );
    // KCA is nonzero in EVERY bucket but must never flag knock
    assert!(
        cells.iter().enumerate().all(|(b, c)| c.knock == (b == 15)),
        "only the real-hit bucket is red: {:?}",
        cells.iter().map(|c| c.knock).collect::<Vec<_>>()
    );
    // uniform wiggle everywhere (RPM ramp + KCA alternation) normalizes
    // to a quiet neutral band -- no wall of hot bars
    assert!(
        cells[0].score < 0.6 && cells[3].score < 0.6,
        "uniform activity stays cool: {:?}",
        cells.iter().map(|c| c.score).collect::<Vec<_>>()
    );
    assert!(!cells[14].knock && !cells[16].knock);
}

#[test]
fn knock_sensor_sentinel_never_paints_the_strip_red() {
    // the "whole thing shows red" regression: knock columns parked at
    // the -1 no-event sentinel (or 0) for the entire log
    let n = 300usize;
    let times_ms: Vec<f64> = (0..n).map(|i| (i as f64) * 100.0).collect();
    let ld = LogData {
        markers: Vec::new(),
        path: std::path::PathBuf::from("s.csv"),
        names: vec![
            "Knock Sensor 1".into(),
            "Knock Sensor 2".into(),
            "RPM".into(),
        ],
        times_ms,
        columns: vec![
            vec![-1.0; n],
            vec![0.0; n],
            (0..n)
                .map(|i| 2000.0 + (i as f64 * 0.3).sin() * 50.0)
                .collect(),
        ],
    };
    let cells = log_activity_overview(&ld, 30, None);
    assert!(
        cells.iter().all(|c| !c.knock),
        "sentinel/zero knock values must not flag knock"
    );
}

#[test]
fn overview_tracks_the_graph_selection() {
    let n = 300usize;
    let times_ms: Vec<f64> = (0..n).map(|i| (i as f64) * 100.0).collect();
    let tps: Vec<f64> = (0..n)
        .map(|i| if (148..158).contains(&i) { 100.0 } else { 0.0 })
        .collect();
    let idle: Vec<f64> = (0..n).map(|i| i as f64 * 0.5).collect(); // uniform motion: flat by contrast
    let ld = LogData {
        markers: Vec::new(),
        path: std::path::PathBuf::from("sel.csv"),
        names: vec!["TPS".into(), "MAP".into()],
        times_ms,
        columns: vec![tps, idle],
    };
    // only MAP graphed: the TPS pull must not show up
    let sel_map: std::collections::HashSet<String> = ["MAP".to_string()].into_iter().collect();
    let cells = log_activity_overview(&ld, 30, Some(&sel_map));
    assert!(
        cells.iter().all(|c| c.score <= 0.45),
        "unselected columns must not heat the strip"
    );
    // only TPS graphed: the pull still stands out
    let sel_tps: std::collections::HashSet<String> = ["TPS".to_string()].into_iter().collect();
    let cells = log_activity_overview(&ld, 30, Some(&sel_tps));
    let hot = cells[14].score.max(cells[15].score);
    assert!(
        hot >= 0.9,
        "selected pull must stand out even alone (hot={hot})"
    );
    // nothing selected: flat quiet strip
    let none: std::collections::HashSet<String> = std::collections::HashSet::new();
    let cells = log_activity_overview(&ld, 30, Some(&none));
    assert!(cells.iter().all(|c| c.score == 0.0 && !c.knock));
}

#[test]
fn overview_highlights_transients_against_the_logs_own_baseline() {
    let n = 300usize;
    let times_ms: Vec<f64> = (0..n).map(|i| (i as f64) * 100.0).collect();
    // a hard pull: throttle pinned 0% then full-baseline swing around i=150
    let tps: Vec<f64> = (0..n)
        .map(|i| if (148..158).contains(&i) { 100.0 } else { 0.0 })
        .collect();
    // background parameters wiggle a little in every bucket
    let idle1: Vec<f64> = (0..n).map(|i| (i as f64 * 0.7).sin()).collect();
    let idle2: Vec<f64> = (0..n).map(|i| 1000.0 + (i as f64 * 0.9).sin()).collect();
    let ld = LogData {
        markers: Vec::new(),
        path: std::path::PathBuf::from("y.csv"),
        names: vec!["TPS".into(), "MAP".into(), "RPM".into()],
        times_ms,
        columns: vec![tps, idle1, idle2],
    };
    let cells = log_activity_overview(&ld, 30, None);
    // bucket 15 = t 15000..15966 contains the step edges
    let hot = cells[14].score.max(cells[15].score);
    let typical = {
        let mut s: Vec<f32> = cells.iter().map(|c| c.score).collect();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        s[s.len() / 2]
    };
    assert!(hot >= 0.9, "the pull must stand out (hot={hot})");
    assert!(
        typical < 0.5,
        "steady cruise stays dark (typical={typical})"
    );
}

// ---- file-mode graphs + strip seeking through the real UI ----

/// exact-string text finder (contains-matching would let "30.0s"
/// satisfy a "0.0s" probe)
fn find_exact(out: &egui::FullOutput, text: &str) -> Option<egui::Rect> {
    for cs in &out.shapes {
        if let egui::Shape::Text(ts) = &cs.shape {
            if ts.galley.text() == text {
                return Some(egui::Rect::from_min_size(ts.pos, ts.galley.rect.size()));
            }
        }
    }
    None
}

#[test]
fn loaded_log_graphs_and_strip_click_moves_window() {
    use egui::{Context, PointerButton, RawInput, Rect, Shape};
    use rt_app::app::RtApp;
    use rt_app::session::Session;

    // the user's exact scenario: NOTHING is connected or logging --
    // a saved file must still list its columns and graph them
    let session = Session::start(30, None);
    let cols = session.column_list();
    let names: Vec<String> = cols.iter().map(|(n, _)| n.clone()).collect();

    // 90 s of samples across EVERY session column (window cap is 30 s
    // so there is timeline left to scrub)
    let dir = std::env::temp_dir().join(format!("rt_strip_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("take.csv");
    let mut csv = String::from("sample,time");
    for n in &names {
        csv.push_str(&format!(",{n}"));
    }
    csv.push('\n');
    for r in 0..900usize {
        csv.push_str(&format!("{},{:.3}", r + 1, r as f64 * 0.1));
        for (c, _) in names.iter().enumerate() {
            let v = (c as f64 + (r as f64) / 10.0).sin() * 10.0 + c as f64 * 100.0;
            csv.push_str(&format!(",{v}"));
        }
        csv.push('\n');
    }
    std::fs::write(&path, &csv).unwrap();

    let mut app = RtApp::new(session, "mock".into(), "telemetry".into(), "");
    let ctx = Context::default();
    let mut input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    app.start_log_load(path.clone());
    let mut out = egui::FullOutput::default();
    for _ in 0..6 {
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    assert!(
        find_text(&out, "900 samples").is_some(),
        "load note must report the row count"
    );
    // file-mode sidebar lists the CSV's OWN columns, no worker needed
    assert!(
        find_text(&out, &format!("Not graphed \u{b7} {}", names.len())).is_some(),
        "sidebar must list the file's columns"
    );

    // tick RPM in the sidebar -> file data graphs it
    let rpm = find_text(&out, "RPM").expect("RPM row in telemetry sidebar");
    for ev in [
        vec![egui::Event::PointerMoved(rpm.center())],
        vec![
            egui::Event::PointerMoved(rpm.center()),
            egui::Event::PointerButton {
                pos: rpm.center(),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(rpm.center()),
            egui::Event::PointerButton {
                pos: rpm.center(),
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
    ] {
        input.events = ev;
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    input.events.clear();
    let graphs: Vec<&Shape> = out
        .shapes
        .iter()
        .map(|cs| &cs.shape)
        .filter(|s| match s {
            Shape::Path(p) if p.points.len() >= 10 => {
                let x_min = p.points.iter().map(|q| q.x).fold(f32::MAX, f32::min);
                let x_max = p.points.iter().map(|q| q.x).fold(f32::MIN, f32::max);
                x_min > 600.0 && x_max - x_min > 100.0
            }
            _ => false,
        })
        .collect();
    assert!(!graphs.is_empty(), "file data must draw a graph series");
    // the scrub timeline sits ABOVE the graphs (user-mandated layout:
    // never scroll past graphs to reach the timeline)
    let timeline = out
        .shapes
        .iter()
        .find_map(|cs| match &cs.shape {
            Shape::Rect(r) if r.rect.height() == 34.0 && r.rect.width() > 400.0 => Some(r.rect),
            _ => None,
        })
        .expect("timeline");
    let topmost_graph_y = graphs
        .iter()
        .map(|s| match s {
            Shape::Path(p) => p.points.iter().map(|q| q.y).fold(f32::MAX, f32::min),
            _ => f32::MAX,
        })
        .fold(f32::MAX, f32::min);
    assert!(
        timeline.bottom() < topmost_graph_y,
        "timeline (y={:.0}) must sit above the graphs (y={:.0})",
        timeline.bottom(),
        topmost_graph_y
    );

    // the window covers 0 to 30 s; a click in the middle centers it on 45 s
    assert!(find_text(&out, "Knock").is_some(), "timeline legend");
    assert!(find_exact(&out, "Values at 30.00 s").is_some());
    let pt = timeline.center();
    for ev in [
        vec![egui::Event::PointerMoved(pt)],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
        vec![egui::Event::PointerMoved(pt)],
    ] {
        input.events = ev;
        out = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    input.events.clear();
    let end: f64 = out
        .shapes
        .iter()
        .find_map(|cs| match &cs.shape {
            Shape::Text(t) => t
                .galley
                .text()
                .strip_prefix("Values at ")?
                .strip_suffix(" s")?
                .parse()
                .ok(),
            _ => None,
        })
        .expect("footer time");
    assert!(
        (end - 59.95).abs() < 0.5,
        "timeline click must move the window, got {end}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
