//! End-to-end registry tool loop against the real A2TB000N ROM + MeRp defs.
//! Mirrors exactly what the AI provider sees: open_rom -> list_rom_tables ->
//! get_rom_table -> edit_map_cell -> get_rom_table -> save_rom -> revert -> close.

use rt_agent::registry;
use serde_json::json;

const ROM: &str =
    r"fixtures/08-USDM-LGT-LTD-5MT.hex";
const DEFS: &str =
    r"fixtures/SubaruDefs/ECUFlash/subaru standard";

fn have_files() -> bool {
    std::path::Path::new(ROM).exists() && std::path::Path::new(DEFS).exists()
}

#[test]
#[ignore = "needs the private fixtures/ folder"]
fn rom_tool_loop_private_files() {
    if !have_files() {
        panic!("needs the private fixtures/ folder");
    }
    let s = rt_agent::hub::Session::start(10, None); // default policy: Confirm

    let v = registry::call(
        &s,
        "open_rom",
        &json!({"rom_path": ROM, "defs_path": DEFS}),
        "agent",
    )
    .expect("open_rom");
    assert_eq!(v["xmlid"], "A2TB000N");
    eprintln!("open_rom -> {v}");
    assert!(v["editable"].as_u64().unwrap() > 100);

    let maps = registry::call(&s, "list_rom_tables", &json!({}), "agent").expect("list_rom_tables");
    let name = maps["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["editable"].as_bool() == Some(true) && t["addr"].is_string())
        .and_then(|t| t["name"].as_str())
        .expect("at least one editable addressed table")
        .to_string();

    let r = registry::call(&s, "get_rom_table", &json!({"name": &name}), "agent").expect("get 1");
    let orig = r["cells"][0][0].as_f64().unwrap();

    // agent caller under Confirm policy: edit is QUEUED, not executed
    let gate = registry::call(
        &s,
        "edit_map_cell",
        &json!({"name": &name, "x": 0, "y": 0, "value": orig + 1.0}),
        "agent",
    )
    .expect("agent edit should queue");
    assert_eq!(gate["queued"], true);
    assert!(gate["confirmation_id"].is_number());
    let r_check = registry::call(&s, "get_rom_table", &json!({"name": &name}), "agent").unwrap();
    assert!(
        (r_check["cells"][0][0].as_f64().unwrap() - orig).abs() < 1e-3,
        "queued edit must not have applied yet"
    );

    // UI caller bypasses the gate (user is present)
    let edited = registry::call(
        &s,
        "edit_map_cell",
        &json!({"name": &name, "x": 0, "y": 0, "value": orig + 1.0}),
        "ui",
    )
    .expect("edit_map_cell(ui)");
    assert!((edited["written_back_as"].as_f64().unwrap() - (orig + 1.0)).abs() < 0.02);

    let r2 = registry::call(&s, "get_rom_table", &json!({"name": &name}), "agent").expect("get 2");
    assert!(
        (r2["cells"][0][0].as_f64().unwrap() - (orig + 1.0)).abs() < 0.02,
        "read-back must show the edit"
    );

    // save to scratch copy, verify bytes actually changed on disk
    let tmp = std::env::temp_dir().join("rt_rom_tool_save_test.hex");
    let _ = std::fs::remove_file(&tmp);
    let sv = registry::call(
        &s,
        "save_rom",
        &json!({"path": tmp.display().to_string()}),
        "ui",
    )
    .expect("save_rom");
    assert_eq!(sv["edited_cells"].as_u64().unwrap(), 1);
    let saved = std::fs::read(&tmp).unwrap();
    let src = std::fs::read(ROM).unwrap();
    assert_eq!(saved.len(), src.len(), "saved image size must match");
    let diffs = saved.iter().zip(src.iter()).filter(|(a, b)| a != b).count();
    assert!(
        diffs > 0 && diffs <= 2,
        "expected 1-2 changed bytes, got {diffs}"
    );

    // revert and confirm the in-memory edit is gone
    registry::call(&s, "revert_map_table", &json!({"name": &name}), "ui").expect("revert");
    let r3 = registry::call(&s, "get_rom_table", &json!({"name": &name}), "agent").expect("get 3");
    eprintln!(
        "table={name} orig={orig} after_edit={} after_revert={}",
        r2["cells"][0][0].as_f64().unwrap(),
        r3["cells"][0][0].as_f64().unwrap()
    );
    assert!((r3["cells"][0][0].as_f64().unwrap() - orig).abs() < 1e-3);

    let _ = std::fs::remove_file(&tmp);
    registry::call(&s, "close_rom", &json!({}), "ui").expect("close_rom");
    assert!(s.rom.lock().unwrap().is_none());
}

/// The live-tune end step: tune a table in ECU RAM, "reconnect" (fresh
/// ROM model from the untouched file), then commit_live_tune_to_rom must
/// bake the ECU's RAM bytes back into the ROM image so save_rom writes a
/// flashable file that carries the tune.
#[test]
#[ignore = "needs the private fixtures/ folder"]
fn commit_live_tune_bakes_ecu_ram_into_rom_private_files() {
    if !have_files() {
        panic!("needs the private fixtures/ folder");
    }
    let s = rt_agent::hub::Session::start(10, None);
    // the live-tune path needs an ECU link: nothing auto-connects
    // anymore, so attach the mock first (that IS what this test drives)
    s.connect("mock").expect("connect mock");
    for _ in 0..200 {
        let v = registry::call(&s, "worker_status", &json!({}), "ui").unwrap();
        if v["connected"] == json!(true) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path": ROM, "defs_path": DEFS}),
        "ui",
    )
    .expect("open_rom");
    let maps = registry::call(&s, "list_rom_tables", &json!({}), "ui").expect("list");
    let name = maps["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["editable"].as_bool() == Some(true) && t["addr"].is_string())
        .and_then(|t| t["name"].as_str())
        .expect("editable table")
        .to_string();

    let wait = |pred: &dyn Fn(&serde_json::Value) -> bool| -> serde_json::Value {
        let t0 = std::time::Instant::now();
        loop {
            let v = registry::call(&s, "tune_state", &json!({}), "ui").unwrap();
            if pred(&v) {
                return v;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(10),
                "tune_state timeout: {v}"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };
    // the window is probed on the first RAM-tune command, not on connect
    registry::call(&s, "ramtune_load_table", &json!({"name": &name}), "ui").expect("load");
    wait(&|v| {
        v["ram_tune"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == name.as_str() && t["allocated"] == true)
    });
    registry::call(&s, "ramtune_enable", &json!({"name": &name}), "ui").expect("enable");
    wait(&|v| {
        v["ram_tune"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == name.as_str() && t["active"] == true)
    });

    // live tune the RAM copy; the ROM model stays as it is
    let r1 = registry::call(&s, "get_rom_table", &json!({"name": &name}), "ui").expect("get");
    let orig = r1["cells"][0][0].as_f64().unwrap();
    registry::call(
        &s,
        "edit_map_cells",
        &json!({"name": &name, "op": "set", "target": "ram", "cells": [[0, 0]], "value": orig + 1.0}),
        "ui",
    )
    .expect("edit_map_cells");
    let (reply, recv) = std::sync::mpsc::channel();
    s.command(rt_comms::worker::WorkerCommand::RamTuneBarrier { reply });
    recv.recv_timeout(std::time::Duration::from_secs(5))
        .expect("edit applied");
    wait(&|v| {
        v["ram_tune"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == name.as_str() && t["active"] == true && t["modified"] == false)
    });

    // simulate reconnect: ROM model goes back to the untouched file
    // (edits were never saved), the ECU keeps running the tuned table
    registry::call(&s, "close_rom", &json!({}), "ui").expect("close");
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path": ROM, "defs_path": DEFS}),
        "ui",
    )
    .expect("reopen original");

    let v = registry::call(&s, "commit_live_tune_to_rom", &json!({}), "ui")
        .expect("commit_live_tune_to_rom");
    eprintln!("commit -> {v}");
    assert_eq!(
        v["pull"], "fresh",
        "commit must start from a fresh ECU pull"
    );
    assert!(
        v["committed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == name.as_str() && t["changed"].as_u64().unwrap() > 0),
        "the tuned table must be committed from ECU RAM into the ROM model"
    );

    // save to a NEW file (source untouched) and prove it carries the tune
    let tmp = std::env::temp_dir().join("rt_commit_live_tune_test.hex");
    let _ = std::fs::remove_file(&tmp);
    registry::call(
        &s,
        "save_rom",
        &json!({"path": tmp.display().to_string()}),
        "ui",
    )
    .expect("save_rom");
    let src = std::fs::read(ROM).unwrap();
    let saved = std::fs::read(&tmp).unwrap();
    assert!(
        saved.iter().zip(src.iter()).any(|(a, b)| a != b),
        "saved file must differ from source"
    );

    registry::call(&s, "close_rom", &json!({}), "ui").expect("close2");
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path": tmp.to_str().unwrap(), "defs_path": DEFS}),
        "ui",
    )
    .expect("reopen saved");
    let r2 = registry::call(&s, "get_rom_table", &json!({"name": &name}), "ui").expect("get2");
    assert!(
        (r2["cells"][0][0].as_f64().unwrap() - (orig + 1.0)).abs() < 0.02,
        "the saved flashable ROM must carry the live tune"
    );
    eprintln!(
        "table={name} orig={orig} committed={}",
        r2["cells"][0][0].as_f64().unwrap()
    );

    let _ = std::fs::remove_file(&tmp);
    registry::call(&s, "close_rom", &json!({}), "ui").expect("close3");
}

/// Batch cell operations over a selection (the editor toolbar backend):
/// add -> multiply -> horizontal interpolate -> revert, verified through
/// get_rom_table read-back after each step.
#[test]
#[ignore = "needs the private fixtures/ folder"]
fn edit_map_cells_batch_ops_private_files() {
    if !have_files() {
        panic!("needs the private fixtures/ folder");
    }
    let s = rt_agent::hub::Session::start(10, None);
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path": ROM, "defs_path": DEFS}),
        "ui",
    )
    .expect("open_rom");
    let maps = registry::call(&s, "list_rom_tables", &json!({}), "ui").unwrap();
    // first editable addressed table with room for a 2x2 rect + a
    // horizontal interpolation boundary (>=3 cols, >=2 rows)
    let mut picked: Option<String> = None;
    for t in maps["tables"].as_array().unwrap() {
        if t["editable"] != true || !t["addr"].is_string() {
            continue;
        }
        let n = t["name"].as_str().unwrap();
        let g = registry::call(&s, "get_rom_table", &json!({"name": n}), "ui").unwrap();
        let cells = g["cells"].as_array().unwrap();
        if cells.len() >= 2 && cells[0].as_array().unwrap().len() >= 3 {
            picked = Some(n.to_string());
            break;
        }
    }
    let name = picked.expect("an editable table >= 3x2");
    let get = || registry::call(&s, "get_rom_table", &json!({"name": &name}), "ui").unwrap();
    let g0 = get();
    let (o00, o01) = (
        g0["cells"][0][0].as_f64().unwrap(),
        g0["cells"][0][1].as_f64().unwrap(),
    );

    // add 1.0 over a 2x2 rect
    let v = registry::call(
        &s,
        "edit_map_cells",
        &json!({"name": &name, "op": "add", "value": 1.0, "target": "rom",
                "rect": {"x0": 0, "y0": 0, "x1": 1, "y1": 1}}),
        "ui",
    )
    .expect("add");
    assert_eq!(v["applied"].as_u64().unwrap(), 4, "2x2 rect -> 4 cells");
    let g1 = get();
    assert!(
        (g1["cells"][0][0].as_f64().unwrap() - (o00 + 1.0)).abs() <= 1.01,
        "add +1 read-back"
    );
    assert!(
        (g1["cells"][1][1].as_f64().unwrap() - (g0["cells"][1][1].as_f64().unwrap() + 1.0)).abs()
            <= 1.01
    );

    // multiply the single cell (0,0) by 0.5 (halving stays in range)
    let v = registry::call(
        &s,
        "edit_map_cells",
        &json!({"name": &name, "op": "multiply", "value": 0.5, "target": "rom",
                "rect": {"x0": 0, "y0": 0, "x1": 0, "y1": 0}}),
        "ui",
    )
    .expect("multiply");
    assert_eq!(v["applied"].as_u64().unwrap(), 1);
    let cur = g1["cells"][0][0].as_f64().unwrap();
    let g2 = get();
    assert!(
        (g2["cells"][0][0].as_f64().unwrap() - cur * 0.5).abs() <= 1.01,
        "multiply 0.5 read-back"
    );

    // horizontal-interpolate cell (1,0): result must lie between its
    // outside horizontal neighbours (byte rounding aside)
    let v = registry::call(
        &s,
        "edit_map_cells",
        &json!({"name": &name, "op": "interp_horizontal", "target": "rom",
                "rect": {"x0": 1, "y0": 0, "x1": 1, "y1": 0}}),
        "ui",
    )
    .expect("interp_horizontal");
    assert_eq!(v["applied"].as_u64().unwrap(), 1);
    let g3 = get();
    let (l, r, m) = (
        g3["cells"][0][0].as_f64().unwrap(),
        g3["cells"][0][2].as_f64().unwrap(),
        g3["cells"][0][1].as_f64().unwrap(),
    );
    let (lo, hi) = (l.min(r), l.max(r));
    assert!(
        m >= lo - 1.01 && m <= hi + 1.01,
        "interp between {l} and {r}, got {m}"
    );

    // revert the 2x2 rect: original values come back EXACTLY (raw bytes)
    let v = registry::call(
        &s,
        "edit_map_cells",
        &json!({"name": &name, "op": "revert", "target": "rom",
                "rect": {"x0": 0, "y0": 0, "x1": 1, "y1": 1}}),
        "ui",
    )
    .expect("revert");
    assert_eq!(v["applied"].as_u64().unwrap(), 4);
    let g4 = get();
    assert!((g4["cells"][0][0].as_f64().unwrap() - o00).abs() < 1e-3);
    assert!((g4["cells"][0][1].as_f64().unwrap() - o01).abs() < 1e-3);

    registry::call(&s, "close_rom", &json!({}), "ui").expect("close_rom");
}
