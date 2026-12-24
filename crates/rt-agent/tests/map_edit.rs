//! Batch cell edits against a synthetic ROM and the mock ECU (no private
//! fixtures): ROM and RAM targets must produce the same values.

use rt_agent::{hub::Session, registry};
use rt_comms::ecusim::SIM_ROM_CHECKSUM;
use rt_comms::worker::WorkerCommand;
use rt_core::rom_identity::flashed_checksum;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const CELLS: [u16; 6] = [100, 200, 300, 400, 60000, 1];

struct Fixture {
    dir: PathBuf,
    s: Arc<Session>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    /// 3x2 big-endian uint16 table, engineering = raw / 2
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rt-map-edit-{}-{tag}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (rom, defs) = (dir.join("a.bin"), dir.join("a.xml"));
        let mut image = vec![0u8; 0x10000];
        image[0x2000..0x2008].copy_from_slice(b"A2TBAM16");
        for (i, v) in CELLS.iter().enumerate() {
            image[0x3000 + i * 2..][..2].copy_from_slice(&v.to_be_bytes());
        }
        fs::write(&rom, image).unwrap();
        fs::write(
            &defs,
            r#"<rom><romid><xmlid>A2TBAM16</xmlid><internalidaddress>2000</internalidaddress><internalidstring>A2TBAM16</internalidstring></romid>
<scaling name="half" units="u" toexpr="x*0.5" frexpr="x/0.5" storagetype="uint16" endian="big"/>
<scaling name="u8" units="u" toexpr="x" frexpr="x" storagetype="uint8" endian="big"/>
<table name="T" type="3D" address="3000" scaling="half">
<table name="X" type="X Axis" elements="3" address="2ff0" scaling="u8"/>
<table name="Y" type="Y Axis" elements="2" address="2ff8" scaling="u8"/></table></rom>"#,
        )
        .unwrap();
        let f = Self {
            dir,
            s: Session::start(20, None),
        };
        f.call("open_rom", json!({"rom_path": rom, "defs_path": defs}))
            .unwrap();
        f
    }

    fn call(&self, tool: &str, args: Value) -> Result<Value, String> {
        registry::call(&self.s, tool, &args, "ui")
    }

    fn edit(&self, target: &str, mut args: Value) -> Result<Value, String> {
        args["name"] = json!("T");
        args["target"] = json!(target);
        self.call("edit_map_cells", args)
    }

    fn rom_raw(&self) -> Vec<u16> {
        let g = self.s.rom.lock().unwrap();
        raw(g.as_ref().unwrap().doc.get(0x3000, 12).unwrap())
    }

    fn ram_raw(&self) -> Vec<u16> {
        let (reply, recv) = std::sync::mpsc::channel();
        self.s.command(WorkerCommand::RamTuneBarrier { reply });
        let rt = recv.recv_timeout(Duration::from_secs(5)).unwrap();
        let t = rt.tables.iter().find(|t| t.rom_addr == 0x3000).unwrap();
        raw(t.staged.as_ref().unwrap())
    }

    fn load_ram(&self) {
        self.s.connect("mock").unwrap();
        let t0 = Instant::now();
        while !self.s.worker.status.load().connected {
            assert!(t0.elapsed() < Duration::from_secs(5), "mock connect");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.call("ramtune_load_table", json!({"name": "T"}))
            .unwrap();
        assert_eq!(self.ram_raw(), CELLS);
    }
}

fn raw(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .collect()
}

fn changed(want: [u16; 6]) -> usize {
    want.iter().zip(CELLS).filter(|(a, b)| **a != *b).count()
}

fn cases() -> Vec<(Value, [u16; 6])> {
    let row0 = json!({"x0":0,"y0":0,"x1":2,"y1":0});
    let low = json!({"x0":2,"y0":1,"x1":2,"y1":1});
    vec![
        // raw steps move the stored value by one, whatever the scaling
        (
            json!({"op":"increment_raw","rect":row0}),
            [101, 201, 301, 400, 60000, 1],
        ),
        (
            json!({"op":"decrement_raw","rect":row0}),
            [99, 199, 299, 400, 60000, 1],
        ),
        (
            json!({"op":"increment_finest","rect":row0}),
            [101, 201, 301, 400, 60000, 1],
        ),
        (
            json!({"op":"decrement_finest","rect":row0}),
            [99, 199, 299, 400, 60000, 1],
        ),
        // engineering steps go through the conversion
        (
            json!({"op":"increment","rect":row0}),
            [102, 202, 302, 400, 60000, 1],
        ),
        (
            json!({"op":"decrement","rect":row0}),
            [98, 198, 298, 400, 60000, 1],
        ),
        // a step below the storage resolution rounds back to the same value
        (
            json!({"op":"add","value":0.1,"rect":row0}),
            [100, 200, 300, 400, 60000, 1],
        ),
        // out-of-range results stop at the storage limit
        (
            json!({"op":"multiply","value":1.2,"cells":[[1,1]]}),
            [100, 200, 300, 400, 65535, 1],
        ),
        (
            json!({"op":"add","value":-5,"rect":low}),
            [100, 200, 300, 400, 60000, 0],
        ),
        (
            json!({"op":"set","value":7,"cells":[[0,0],[2,0],[0,0]]}),
            [14, 200, 14, 400, 60000, 1],
        ),
        // x past the last column must not spill into the next row
        (
            json!({"op":"set","value":7,"cells":[[0,0],[3,0]]}),
            [14, 200, 300, 400, 60000, 1],
        ),
        // an inverted rect selects the same area
        (
            json!({"op":"set","value":7,"rect":{"x0":1,"y0":0,"x1":0,"y1":0}}),
            [14, 14, 300, 400, 60000, 1],
        ),
        (
            json!({"op":"interp_horizontal","cells":[[1,1]]}),
            [100, 200, 300, 400, 201, 1],
        ),
    ]
}

#[test]
fn rom_edits_store_expected_values_and_revert() {
    let f = Fixture::new("rom");
    for (args, want) in cases() {
        let out = f.edit("rom", args.clone()).unwrap();
        assert_eq!(f.rom_raw(), want, "{args}");
        assert_eq!(out["changed"], changed(want), "{args}");
        let first = &out["sample"][0];
        let i = (first["y"].as_u64().unwrap() * 3 + first["x"].as_u64().unwrap()) as usize;
        assert_eq!(first["new"], want[i] as f64 / 2.0, "{args}");
        f.edit(
            "rom",
            json!({"op":"revert","rect":{"x0":0,"y0":0,"x1":2,"y1":1}}),
        )
        .unwrap();
        assert_eq!(f.rom_raw(), CELLS);
    }
    assert!(
        f.s.rom
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .doc
            .edited
            .is_empty()
    );
}

#[test]
fn ram_edits_match_rom_edits_and_leave_the_rom_alone() {
    let f = Fixture::new("ram");
    f.load_ram();
    for (args, want) in cases() {
        let out = f.edit("ram", args.clone()).unwrap();
        assert_eq!(f.ram_raw(), want, "{args}");
        assert_eq!(out["changed"], changed(want), "{args}");
        f.edit(
            "ram",
            json!({"op":"revert","rect":{"x0":0,"y0":0,"x1":2,"y1":1}}),
        )
        .unwrap();
        assert_eq!(f.ram_raw(), CELLS);
    }
    assert_eq!(f.rom_raw(), CELLS);
}

#[test]
fn finest_follows_the_displayed_value_not_the_stored_one() {
    let f = Fixture::new("finest");
    let scale = |expr: &str, to_byte: &str| {
        let mut g = f.s.rom.lock().unwrap();
        let rs = g.as_mut().unwrap();
        let sc = &mut rs.store.roms[rs.rom_def_idx].tables[0].scalings[0];
        (sc.expr, sc.to_byte) = (expr.into(), to_byte.into());
    };
    let all = json!({"x0":0,"y0":0,"x1":2,"y1":1});
    // displayed values fall as stored values rise: "up" must store less, and
    // the last cell cannot go up because 1/0 has no value
    scale("10000/x", "10000/x");
    f.edit("rom", json!({"op":"increment_finest","rect":all}))
        .unwrap();
    assert_eq!(f.rom_raw(), [99, 199, 299, 399, 59999, 1]);
    f.edit("rom", json!({"op":"revert","rect":all})).unwrap();
    f.edit("rom", json!({"op":"decrement_finest","rect":all}))
        .unwrap();
    assert_eq!(f.rom_raw(), [101, 201, 301, 401, 60001, 2]);
    // at the storage limit nothing wraps around
    scale("x", "x");
    f.edit("rom", json!({"op":"set","value":0,"rect":all}))
        .unwrap();
    let out = f
        .edit("rom", json!({"op":"decrement_finest","rect":all}))
        .unwrap();
    assert_eq!((f.rom_raw(), &out["changed"]), (vec![0; 6], &json!(0)));
}

#[test]
fn quick_ram_edits_build_on_each_other() {
    let f = Fixture::new("quick");
    f.load_ram();
    // queued without waiting for the worker to publish the previous result
    for _ in 0..20 {
        f.edit("ram", json!({"op":"increment_raw","cells":[[0,0]]}))
            .unwrap();
        f.edit("ram", json!({"op":"add","value":-1,"cells":[[1,0]]}))
            .unwrap();
    }
    assert_eq!(f.ram_raw(), [120, 160, 300, 400, 60000, 1]);
    assert_eq!(f.rom_raw(), CELLS);
}

#[test]
fn rom_edits_leave_a_loaded_ram_copy_alone() {
    let f = Fixture::new("separate");
    f.load_ram();
    f.edit("ram", json!({"op":"set","value":7,"cells":[[2,1]]}))
        .unwrap();
    let ram = [100, 200, 300, 400, 60000, 14];
    f.edit("rom", json!({"op":"increment_raw","cells":[[0,0]]}))
        .unwrap();
    assert_eq!(f.rom_raw(), [101, 200, 300, 400, 60000, 1]);
    assert_eq!(f.ram_raw(), ram);
    f.call("edit_map_cell", json!({"name":"T","x":1,"y":0,"value":50}))
        .unwrap();
    assert_eq!(f.rom_raw(), [101, 100, 300, 400, 60000, 1]);
    assert_eq!(f.ram_raw(), ram);
    f.call("revert_map_table", json!({"name":"T"})).unwrap();
    assert_eq!(f.rom_raw(), CELLS);
    assert_eq!(f.ram_raw(), ram);
}

#[test]
fn copying_ram_refuses_to_lose_rom_only_edits() {
    let f = Fixture::new("lost");
    let set = |target: &str, x: u8, value: u32| {
        f.edit(target, json!({"op":"set","value":value,"cells":[[x,0]]}))
            .unwrap();
        if target == "ram" {
            f.ram_raw(); // wait for the worker to publish the edit
        }
    };
    let copy = |tool: &str| f.call(tool, json!({"name":"T"}));
    set("rom", 0, 60); // before loading: the RAM copy starts with it
    f.s.connect("mock").unwrap();
    let t0 = Instant::now();
    while !f.s.worker.status.load().connected {
        assert!(t0.elapsed() < Duration::from_secs(5), "mock connect");
        std::thread::sleep(Duration::from_millis(5));
    }
    f.call("ramtune_load_table", json!({"name":"T"})).unwrap();
    assert_eq!(f.ram_raw()[0], 120);
    // repeated tune-and-copy rounds never ask
    for value in [61, 62] {
        set("ram", 0, value);
        copy("copy_ram_table_to_rom").unwrap();
        assert_eq!(f.rom_raw()[0], value as u16 * 2);
    }
    // edits made only in the ROM stop both tools before anything is copied
    set("ram", 0, 70);
    set("rom", 1, 80);
    set("rom", 2, 90);
    let before = f.rom_raw();
    for tool in ["copy_ram_table_to_rom", "commit_live_tune_to_rom"] {
        let error = copy(tool).unwrap_err();
        assert_eq!(registry::rom_edits_at_risk(&error), Some("T (2 cells)"));
        assert_eq!(f.rom_raw(), before, "{tool}");
    }
    // an undone edit and one RAM also holds are not at risk
    f.edit("rom", json!({"op":"revert","cells":[[2,0]]}))
        .unwrap();
    set("ram", 1, 80);
    copy("copy_ram_table_to_rom").unwrap();
    // neither is one sent to RAM with a whole-table revert, then tuned
    set("rom", 1, 85);
    f.edit(
        "ram",
        json!({"op":"revert","rect":{"x0":0,"y0":0,"x1":2,"y1":1}}),
    )
    .unwrap();
    f.ram_raw();
    set("ram", 1, 86);
    copy("commit_live_tune_to_rom").unwrap();
    assert_eq!(f.rom_raw()[1], 172);
    // accepting the loss copies the RAM values
    for tool in ["copy_ram_table_to_rom", "commit_live_tune_to_rom"] {
        set("rom", 1, 99);
        copy(tool).unwrap_err();
        f.call(tool, json!({"name":"T","replace_rom_edits":true}))
            .unwrap();
        assert_eq!(f.rom_raw(), f.ram_raw());
    }
    assert_eq!(registry::rom_edits_at_risk("no ROM open"), None);
}

#[test]
fn bad_requests_change_nothing() {
    let f = Fixture::new("bad");
    for args in [
        json!({"op":"set","cells":[[0,0]]}),
        json!({"op":"nope","cells":[[0,0]]}),
        json!({"op":"increment"}),
        json!({"op":"increment","cells":[]}),
        json!({"op":"increment","rect":{"x0":0}}),
    ] {
        assert!(f.edit("rom", args.clone()).is_err(), "{args}");
    }
    assert_eq!(f.rom_raw(), CELLS);
}

#[test]
fn unsaved_edits_are_tracked_and_never_dropped_silently() {
    let f = Fixture::new("unsaved");
    let unsaved = || f.s.rom.lock().unwrap().as_ref().unwrap().doc.unsaved();
    let cell = json!({"x0":0,"y0":0,"x1":0,"y1":0});
    let set = json!({"op":"set","value":70.0,"rect":cell});
    let (rom, defs) = (f.dir.join("a.bin"), f.dir.join("a.xml"));
    let open = json!({"rom_path": rom, "defs_path": defs});

    assert!(!unsaved());
    assert!(f.call("save_rom", json!({})).is_err(), "nothing to save");
    f.edit("rom", set.clone()).unwrap();
    assert!(unsaved());
    assert!(
        f.call("open_rom", open.clone())
            .unwrap_err()
            .contains("unsaved")
    );
    assert!(
        f.call("close_rom", json!({}))
            .unwrap_err()
            .contains("unsaved")
    );
    assert_eq!(f.rom_raw()[0], 140, "edits kept");

    f.call("save_rom", json!({})).unwrap();
    assert!(!unsaved());
    // The file has the edit now, so reverting is a change to save.
    f.edit("rom", json!({"op":"revert","rect":cell})).unwrap();
    assert!(unsaved());
    f.call("save_rom", json!({})).unwrap();
    assert!(!unsaved());
    let file = fs::read(&rom).unwrap();
    assert_eq!(file[0x3000..0x3002], CELLS[0].to_be_bytes());

    f.edit("rom", set).unwrap();
    let mut discard = open;
    discard["discard_unsaved"] = json!(true);
    f.call("open_rom", discard).unwrap();
    assert!(!unsaved() && f.rom_raw() == CELLS);
    f.call("close_rom", json!({})).unwrap();
}

#[test]
fn live_tune_commands_ask_for_a_state_instead_of_flipping_it() {
    let f = Fixture::new("states");
    f.load_ram();
    let name = || json!({"name":"T"});
    let state = || {
        let (reply, recv) = std::sync::mpsc::channel();
        f.s.command(WorkerCommand::RamTuneBarrier { reply });
        let rt = recv.recv_timeout(Duration::from_secs(5)).unwrap();
        let t = rt.tables.iter().find(|t| t.rom_addr == 0x3000).unwrap();
        (t.allocated, t.active, rt.last_error.clone())
    };
    f.edit("ram", json!({"op":"set","cells":[[0,0]],"value":70}))
        .unwrap();

    // loading twice keeps the slot and the edit made in it
    f.call("ramtune_load_table", name()).unwrap();
    assert_eq!(state(), (true, false, None));
    assert_eq!(f.ram_raw()[0], 140, "RAM edit kept");
    f.call("ramtune_disable", name()).unwrap();
    assert_eq!(state(), (true, false, None));
    for _ in 0..2 {
        f.call("ramtune_enable", name()).unwrap();
        assert_eq!(state(), (true, true, None));
    }
    // loading a table the ECU is using leaves it running
    f.call("ramtune_load_table", name()).unwrap();
    assert_eq!(state(), (true, true, None));
    assert_eq!(f.ram_raw()[0], 140);

    f.call("ramtune_release", name()).unwrap();
    let (allocated, active, error) = state();
    assert!(allocated && active && error.unwrap().contains("stop it before"));
    for _ in 0..2 {
        f.call("ramtune_disable", name()).unwrap();
        assert_eq!(state(), (true, false, None), "an old error must not stay");
    }
    for _ in 0..2 {
        f.call("ramtune_release", name()).unwrap();
        assert_eq!(state(), (false, false, None));
    }
    f.call("ramtune_enable", name()).unwrap();
    assert!(state().2.unwrap().contains("no RAM slot"));
}

/// Make the fixture's ROM a full image that an ECU holds with `checksum`.
fn full_image(f: &Fixture, checksum: u32) -> Vec<u8> {
    let mut image = fs::read(f.dir.join("a.bin")).unwrap();
    image.resize(0x10_0000, 0);
    let mut put = |at: usize, v: u32| image[at..at + 4].copy_from_slice(&v.to_be_bytes());
    put(0xFFB80, 0x2000);
    put(0xFFB84, 0xF_FAF7);
    put(0x8000, 0);
    let without = flashed_checksum(&image).unwrap();
    image[0x8000..0x8004].copy_from_slice(&without.wrapping_sub(checksum).to_be_bytes());
    assert_eq!(flashed_checksum(&image), Some(checksum));
    image
}

#[test]
fn ram_tuning_needs_the_revision_that_is_in_the_ecu() {
    let f = Fixture::new("revision");
    let open = |name: &str, checksum: u32| {
        let rom = f.dir.join(name);
        fs::write(&rom, full_image(&f, checksum)).unwrap();
        let args =
            json!({"rom_path": rom, "defs_path": f.dir.join("a.xml"), "discard_unsaved": true});
        f.call("open_rom", args).unwrap();
    };
    let last_error = || {
        let (reply, recv) = std::sync::mpsc::channel();
        f.s.command(WorkerCommand::RamTuneBarrier { reply });
        let rt = recv.recv_timeout(Duration::from_secs(5)).unwrap();
        rt.last_error.clone().unwrap_or_default()
    };
    let set = || json!({"op":"set","cells":[[0,0]],"value":70});
    let sync = || f.call("ramtune_sync", json!({})).unwrap();

    open("ecu.bin", SIM_ROM_CHECKSUM);
    f.load_ram();
    let found = sync();
    assert_eq!(
        (&found["status"], &found["rom_check"]),
        (&json!("ready"), &json!("checksum"))
    );
    f.edit("ram", set()).unwrap();

    // The same calibration ID with other values.
    open("other.bin", 0x1234);
    let found = sync();
    assert_eq!(found["status"], "revision_mismatch");
    assert_eq!(found["ecu_checksum"], format!("{SIM_ROM_CHECKSUM:08X}"));
    assert_eq!(found["rom_checksum"], "00001234");
    assert!(f.edit("ram", set()).unwrap_err().contains("no RAM copies"));
    for tool in ["ramtune_load_table", "ramtune_enable", "ramtune_release"] {
        f.call(tool, json!({"name":"T"})).unwrap();
        assert!(last_error().contains("another revision"), "{tool}");
    }
    for tool in ["commit_live_tune_to_rom", "copy_ram_table_to_rom"] {
        for pull in [true, false] {
            assert!(f.call(tool, json!({"name":"T","pull":pull})).is_err());
        }
    }
    assert_eq!(f.rom_raw(), CELLS);

    // Only the user can say that the difference does not matter.
    let accept = |checksum| {
        let mut rom = f.s.rom.lock().unwrap();
        rom.as_mut().unwrap().doc.accept_checksum(checksum);
    };
    accept(1);
    assert_eq!(sync()["status"], "revision_mismatch");
    accept(SIM_ROM_CHECKSUM);
    assert_eq!(sync()["rom_check"], "accepted_by_user");
    f.call("copy_ram_table_to_rom", json!({"name":"T"}))
        .unwrap();
    assert_eq!(f.rom_raw()[0], 140);

    // It lasts until the ROM is opened again.
    open("other.bin", 0x1234);
    assert_eq!(sync()["status"], "revision_mismatch");
}

#[test]
fn editing_and_saving_the_ecus_rom_keeps_it_usable_for_ram_tuning() {
    let f = Fixture::new("saved-revision");
    let rom = f.dir.join("ecu.bin");
    fs::write(&rom, full_image(&f, SIM_ROM_CHECKSUM)).unwrap();
    let args = json!({"rom_path": rom, "defs_path": f.dir.join("a.xml")});
    f.call("open_rom", args).unwrap();
    f.load_ram();
    let check = || f.call("ramtune_sync", json!({})).unwrap()["rom_check"].clone();
    f.edit("rom", json!({"op":"set","cells":[[0,0]],"value":70}))
        .unwrap();
    assert_eq!(check(), "checksum");
    let saved = f.dir.join("tuned.bin");
    f.call("save_rom", json!({"path": saved})).unwrap();
    assert_eq!(check(), "checksum");
    // Opened later, the saved tune is not what the ECU holds.
    let args = json!({"rom_path": saved, "defs_path": f.dir.join("a.xml")});
    f.call("open_rom", args).unwrap();
    let found = f.call("ramtune_sync", json!({})).unwrap();
    assert_eq!(found["status"], "revision_mismatch");
}

#[test]
fn another_roms_ram_tables_are_not_taken_for_those_of_the_open_rom() {
    let f = Fixture::new("other-ram");
    f.load_ram();
    let set = || json!({"op":"set","cells":[[0,0]],"value":70});
    let known = || {
        let rom = f.s.rom.lock().unwrap();
        registry::ram_of_open_rom(&f.s, rom.as_ref().unwrap()).is_some()
    };
    assert!(known());
    // The same table at the same address of a ROM the ECU does not run.
    let (rom, defs) = (f.dir.join("b.bin"), f.dir.join("b.xml"));
    let mut image = fs::read(f.dir.join("a.bin")).unwrap();
    image[0x2000..0x2008].copy_from_slice(b"A2UIAM16");
    fs::write(&rom, image).unwrap();
    let xml = fs::read_to_string(f.dir.join("a.xml")).unwrap();
    fs::write(&defs, xml.replace("A2TBAM16", "A2UIAM16")).unwrap();
    f.call("open_rom", json!({"rom_path": rom, "defs_path": defs}))
        .unwrap();
    assert!(!known());
    assert!(f.edit("ram", set()).unwrap_err().contains("no RAM copies"));
    f.call("ramtune_release", json!({"name":"T"})).unwrap();
    assert_eq!(f.ram_raw(), CELLS, "the ECU keeps its table");
    assert!(!known());
    // Back on its own ROM the table is there again.
    let (rom, defs) = (f.dir.join("a.bin"), f.dir.join("a.xml"));
    f.call("open_rom", json!({"rom_path": rom, "defs_path": defs}))
        .unwrap();
    assert!(known());
    f.edit("ram", set()).unwrap();
    assert_eq!(f.ram_raw()[0], 140);
}

#[test]
fn a_partial_table_name_is_refused_with_suggestions() {
    let f = Fixture::new("names");
    {
        let mut g = f.s.rom.lock().unwrap();
        let rs = g.as_mut().unwrap();
        rs.store.roms[rs.rom_def_idx].tables[0].name = " Boost Target A ".into();
    }
    let edit = |name: &str| {
        let args = json!({"name":name,"op":"set","target":"rom","cells":[[0,0]],"value":70});
        f.call("edit_map_cells", args)
    };
    for name in ["boost", "Target A", "", "Fuel"] {
        let error = edit(name).unwrap_err();
        assert!(error.contains("no such table"), "{error}");
        let offered = error.contains("Boost Target A");
        assert_eq!(offered, name == "boost" || name == "Target A", "{error}");
    }
    assert_eq!(f.rom_raw(), CELLS);
    edit("boost target a").unwrap();
    assert_eq!(f.rom_raw()[0], 140);
}

#[test]
fn invalid_conversions_leave_the_entire_selection_unchanged() {
    let f = Fixture::new("invalid");
    {
        let mut g = f.s.rom.lock().unwrap();
        let rs = g.as_mut().unwrap();
        let t = &mut rs.store.roms[rs.rom_def_idx].tables[0];
        t.scalings[0].to_byte = "100/x".into();
        assert!(rs.doc.edit_cell(t, 0, 0, 0., 0).is_err());
        assert!(rs.doc.edit_cell(t, 0, 0, f64::NAN, 0).is_err());
        assert!(rs.doc.edit_axis(t, true, 0, f64::INFINITY).is_err());
        let mut float = t.clone();
        float.st = rt_core::maps::ST::F32;
        assert!(rs.doc.edit_cell_raw(&float, 0, 0, 1e100).is_err());
        assert!(rs.doc.edit_cell(&float, 0, 0, 0., 0).is_err());
        assert!(rs.doc.edited.is_empty());
    }
    // Only the second selected value hits the singularity.
    assert!(
        f.edit(
            "rom",
            json!({"op":"add","value":-100,"cells":[[0,0],[1,0]]})
        )
        .is_err()
    );
    assert_eq!(f.rom_raw(), CELLS);
}

/// The table address comes from the open ROM. On an ECU that runs another ROM
/// it points at something else.
#[test]
fn ram_tools_refuse_an_ecu_that_runs_another_rom() {
    let f = Fixture::new("other-rom");
    f.load_ram();
    f.call("ramtune_enable", json!({"name":"T"})).unwrap();
    assert_eq!(f.ram_raw(), CELLS);
    let state = |f: &Fixture| {
        let (reply, recv) = std::sync::mpsc::channel();
        f.s.command(WorkerCommand::RamTuneBarrier { reply });
        recv.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    let before = state(&f);
    assert_eq!(before.last_error, None);

    let (rom, defs) = (f.dir.join("b.bin"), f.dir.join("b.xml"));
    let mut image = fs::read(f.dir.join("a.bin")).unwrap();
    image[0x2000..0x2008].copy_from_slice(b"OTHERROM");
    fs::write(&rom, image).unwrap();
    let text = fs::read_to_string(f.dir.join("a.xml")).unwrap();
    fs::write(&defs, text.replace("A2TBAM16", "OTHERROM")).unwrap();
    f.call("open_rom", json!({"rom_path": rom, "defs_path": defs}))
        .unwrap();
    for tool in ["ramtune_load_table", "ramtune_enable"] {
        f.call(tool, json!({"name":"T"})).unwrap();
        let now = state(&f);
        assert!(
            now.last_error
                .unwrap()
                .contains("does not run the open ROM")
        );
        assert_eq!(now.tables, before.tables, "{tool}");
    }
    let step = json!({"op":"increment_raw","cells":[[0,0]]});
    assert!(f.edit("ram", step).is_err());
    assert_eq!(f.ram_raw(), CELLS);
    // Nor do the RAM values belong in this ROM, freshly read or not.
    for tool in ["copy_ram_table_to_rom", "commit_live_tune_to_rom"] {
        for pull in [true, false] {
            let args = json!({"name":"T","pull":pull,"replace_rom_edits":true});
            assert!(f.call(tool, args).is_err(), "{tool} {pull}");
        }
    }
    assert!(
        f.call("save_rom", json!({})).is_err(),
        "the ROM is unchanged"
    );
    // The label of the definition is not enough: the image itself must be
    // the ROM the ECU runs.
    f.call(
        "open_rom",
        json!({"rom_path": rom, "defs_path": f.dir.join("a.xml")}),
    )
    .unwrap();
    for tool in ["ramtune_load_table", "ramtune_enable"] {
        let error = f.call(tool, json!({"name":"T"})).unwrap_err();
        assert!(error.contains("does not hold the internal ID"), "{error}");
    }
    let step = json!({"op":"increment_raw","cells":[[0,0]]});
    assert!(f.edit("ram", step).is_err());
    assert_eq!(f.ram_raw(), CELLS);
    // Going back to ROM is always possible.
    f.call("ramtune_disable", json!({"name":"T"})).unwrap();
    let now = state(&f);
    assert!(now.last_error.is_none() && !now.tables[0].active);
}
