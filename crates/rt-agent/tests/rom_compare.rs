use rt_agent::{hub::Session, mcp, policy::Policy, registry};
use rt_core::tunestore::Store;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "rt-rom-compare-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
    fn image(&self, name: &str, id: &[u8; 8], cell: u8, scale: u8) -> (PathBuf, PathBuf) {
        let rom = self.0.join(format!("{name}.bin"));
        let defs = self.0.join(format!("{name}.xml"));
        let mut bytes = vec![0; 0x2200];
        bytes[0x2000..0x2008].copy_from_slice(id);
        bytes[0x2100] = cell;
        fs::write(&rom, bytes).unwrap();
        fs::write(&defs, format!(r#"<rom><romid><xmlid>{name}</xmlid><internalidaddress>2000</internalidaddress><internalidstring>{}</internalidstring></romid><scaling name="scaled" units="psi" toexpr="x*{scale}" frexpr="x/{scale}" storagetype="uint8" endian="big"/><table name="Test Boost" type="1D" address="2100" scaling="scaled"/></rom>"#, std::str::from_utf8(id).unwrap())).unwrap();
        (rom, defs)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn revision_delta_uses_each_definition_and_does_not_open_files_in_session() {
    let f = Fixture::new();
    let (a, ad) = f.image("A", b"CALID001", 10, 2);
    let (b, bd) = f.image("B", b"CALID002", 12, 3);
    let s = Session::start(20, None);
    s.set_policy(Policy::ReadOnly);
    let out = registry::call(
        &s,
        "compare_rom_revisions",
        &json!({
            "before":{"rom_path":a,"defs_path":ad}, "after":{"rom_path":b,"defs_path":bd},
            "table":"Test Boost"
        }),
        "agent",
    )
    .unwrap();
    assert_eq!(out["detail"]["cells"][0]["delta"], 16.0);
    assert_eq!(out["tables"][0]["definition_changed"], true);
    assert!(s.rom.lock().unwrap().is_none());
}

#[test]
fn comparison_resolves_the_archived_revision_and_rejects_mixed_units() {
    let f = Fixture::new();
    let (a, ad) = f.image("A", b"CALID001", 10, 2);
    let (b, bd) = f.image("B", b"CALID001", 12, 2);
    let xml = fs::read_to_string(&bd).unwrap().replace("psi", "kPa");
    fs::write(&bd, xml).unwrap();
    let store = Store::open(f.0.join("archive")).unwrap();
    let mut vehicle = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    vehicle.rom_id = "CALID001".into();
    let vehicle = store.update_vehicle(vehicle).unwrap();
    let rev = store
        .add_tune(&vehicle.id, &a, "baseline", "", "import", "CALID001")
        .unwrap();
    let s = Session::start(20, None);
    *s.store_root.lock().unwrap() = store.root().into();
    s.set_policy(Policy::ReadOnly);
    let args = json!({
        "before":{"vehicle_id":vehicle.id,"revision_id":rev.id,"defs_path":ad},
        "after":{"rom_path":b,"defs_path":bd}, "table":"Test Boost"
    });
    let out = registry::call(&s, "compare_rom_revisions", &args, "agent").unwrap();
    assert!(
        out["before"]["label"]
            .as_str()
            .unwrap()
            .starts_with("baseline (archived revision ")
    );
    assert_eq!(out["detail"]["status"], "unit_mismatch");
    assert!(out["detail"]["cells"].is_null());
    fs::write(store.tune_path(&vehicle.id, &rev), b"tampered archive").unwrap();
    assert!(
        registry::call(&s, "compare_rom_revisions", &args, "agent")
            .unwrap_err()
            .contains("stored hash/size")
    );
}

#[test]
fn ecu_flash_compare_is_policy_gated_and_reads_only_a_bounded_matched_rom_span() {
    let f = Fixture::new();
    let (rom, defs) = f.image("mock", b"A2TBAM16", 10, 2);
    let s = Session::start(20, None);
    let listed = mcp::dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}), &s).unwrap();
    for name in ["compare_rom_revisions", "compare_rom_to_ecu_flash"] {
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    s.set_policy(Policy::ReadOnly);
    let args = json!({"offset":0x2000,"length":8});
    assert!(
        registry::call(&s, "compare_rom_to_ecu_flash", &args, "agent")
            .unwrap_err()
            .contains("read-only")
    );
    s.set_policy(Policy::Unattended);
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":rom,"defs_path":defs}),
        "ui",
    )
    .unwrap();
    assert!(
        registry::call(&s, "compare_rom_to_ecu_flash", &args, "agent")
            .unwrap_err()
            .contains("connected")
    );
    s.connect("mock").unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !s.worker.status.load().connected {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = registry::call(&s, "compare_rom_to_ecu_flash", &args, "agent").unwrap();
    assert_eq!(out["status"], "match");
    assert_eq!(out["bytes_compared"], 8);
    let out = registry::call(
        &s,
        "compare_rom_to_ecu_flash",
        &json!({"offset":0x2000,"length":127}),
        "agent",
    )
    .unwrap();
    assert_eq!(out["bytes_compared"], 127);
    assert_eq!(out["spans"][0]["address"], 0x2000);
    assert!(!s.worker.status.load().security_unlocked);
    assert!(!s.worker.ramtune.load().probed);
    assert!(
        registry::call(
            &s,
            "compare_rom_to_ecu_flash",
            &json!({"offset":0xffff00,"length":8}),
            "agent"
        )
        .is_err()
    );
    let out = registry::call(
        &s,
        "compare_rom_to_ecu_flash",
        &json!({"table":"Test Boost"}),
        "agent",
    )
    .unwrap();
    assert_eq!(out["status"], "different");
    assert_eq!(out["detail"]["cells"][0]["before"], 20.0);
    assert!(out["detail"]["cells"][0]["delta"].is_number());

    assert!(
        s.rom
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .doc
            .edited
            .is_empty()
    );

    // Each separately addressed axis is read, without reading the gaps.
    let (grid_rom, grid_defs) = f.image("grid", b"A2TBAM16", 10, 2);
    let xml = r#"<rom>
        <romid><xmlid>grid</xmlid><internalidaddress>2000</internalidaddress><internalidstring>A2TBAM16</internalidstring></romid>
        <table type="3D" name="Grid" storageaddress="0x2100" sizex="2" sizey="2" storagetype="uint8" endian="big">
            <scaling units="psi" expression="x" to_byte="x" />
            <table type="X Axis" storagetype="uint8" storageaddress="0x2000"><scaling units="%" expression="x" /></table>
            <table type="Y Axis" storagetype="uint8" storageaddress="0x2004"><scaling units="rpm" expression="x" /></table>
        </table>
    </rom>"#;
    fs::write(&grid_defs, xml).unwrap();
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":grid_rom,"defs_path":grid_defs}),
        "ui",
    )
    .unwrap();
    let out = registry::call(
        &s,
        "compare_rom_to_ecu_flash",
        &json!({"table":"Grid"}),
        "agent",
    )
    .unwrap();
    assert_eq!(out["bytes_compared"], 8);
    assert_eq!(out["spans"].as_array().unwrap().len(), 3);
    assert_eq!(out["detail"]["axes"]["after"]["x"], json!([65.0, 50.0])); // A2
    assert_eq!(out["detail"]["axes"]["after"]["y"], json!([65.0, 77.0])); // AM

    let (rom, defs) = f.image("wrong", b"WRONG001", 10, 2);
    let invalid = f.image("wrong-file", b"WRONG002", 10, 2).0;
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":invalid,"defs_path":defs}),
        "ui",
    )
    .unwrap();
    assert!(
        registry::call(&s, "compare_rom_to_ecu_flash", &args, "agent")
            .unwrap_err()
            .contains("does not contain")
    );
    registry::call(
        &s,
        "open_rom",
        &json!({"rom_path":rom,"defs_path":defs}),
        "ui",
    )
    .unwrap();
    assert!(
        registry::call(&s, "compare_rom_to_ecu_flash", &args, "agent")
            .unwrap_err()
            .contains("does not match")
    );
}
