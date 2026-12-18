//! ROM/tune manager store round-trips: vehicles, identity gates,
//! revision copies with sha256, logs, deletes (SPEC.md §8.1).

use std::fs;

use rt_core::tunestore::Store;

fn tmp_store(tag: &str) -> Store {
    let root = std::env::temp_dir().join(format!(
        "rt-tunestore-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    Store::open(&root).expect("open store")
}

#[test]
fn vehicle_and_revision_lifecycle() {
    let store = tmp_store("life");
    let v = store.create_vehicle("Subaru", "Legacy GT", "2008");
    assert!(v.id.starts_with("2008-subaru-legacy-gt-"));
    assert_eq!(store.list_vehicles().len(), 1);

    // owner/ROM ID/ECU ID/VIN/mileage/mods round-trip through update
    let mut v2 = v.clone();
    v2.owner = "R. Baker".into();
    v2.rom_id = "A2TB000N".into();
    v2.ecu_id = "52125A5007".into();
    v2.vin = "4S3BL60658G".into();
    v2.mileage = "98,400 mi".into();
    v2.mods = vec!["FMIC".into(), "downpipe".into()];
    v2.updated = 0;
    let v3 = store.update_vehicle(v2).unwrap();
    assert!(v3.updated > 0); // update() bumps the stamp
    let back = store.get_vehicle(&v.id).unwrap();
    assert_eq!(back.owner, "R. Baker");
    assert_eq!(back.rom_id, "A2TB000N");
    assert_eq!(back.ecu_id, "52125A5007");
    assert_eq!(back.vin, "4S3BL60658G");
    assert_eq!(back.mods.len(), 2);

    // ids are collision-proof for identical make/model/year, and the
    // id doubles as the dir name (never shown in the list view)
    let twin = store.create_vehicle("Subaru", "Legacy GT", "2008");
    assert_ne!(twin.id, v.id);
    assert_eq!(store.list_vehicles().len(), 2);

    // legacy vehicle.json without the newer keys still loads (defaults)
    let vj = store
        .root()
        .join("vehicles")
        .join(&twin.id)
        .join("vehicle.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&vj).unwrap()).unwrap();
    for k in ["owner", "rom_id", "ecu_id"] {
        raw.as_object_mut().unwrap().remove(k);
    }
    fs::write(&vj, serde_json::to_string(&raw).unwrap()).unwrap();
    let legacy = store.get_vehicle(&twin.id).unwrap();
    assert_eq!(
        (
            legacy.owner.as_str(),
            legacy.rom_id.as_str(),
            legacy.ecu_id.as_str()
        ),
        ("", "", "")
    );

    // ROM gate: a vehicle with no ROM ID identified files nothing
    let src = store.root().join("outside.hex");
    fs::write(&src, b"stock rom bytes").unwrap();
    assert!(
        store
            .add_tune(&twin.id, &src, "x", "", "import", "A2TB000N")
            .is_err()
    );
    store.delete_vehicle(&twin.id).unwrap();

    // identified vehicle (ids set above): wrong file id refused,
    // unidentified file refused, matching id filed and recorded
    assert!(
        store
            .add_tune(&v.id, &src, "wrong cal", "", "import", "A2TBAM16")
            .is_err()
    );
    assert!(
        store
            .add_tune(&v.id, &src, "blind", "", "import", "")
            .is_err()
    );
    let rev = store
        .add_tune(
            &v.id,
            &src,
            "stock",
            "as-read from ECU",
            "import",
            "A2TB000N",
        )
        .unwrap();
    assert_eq!(rev.rom_id, "A2TB000N");
    assert_eq!(
        rev.sha256,
        "455121022f31770a17f9431a0884763cd939198b76404f3c82bee633fe33635c"
    );
    assert_eq!(rev.size, 15);
    assert!(store.tune_path(&v.id, &rev).exists());
    assert_eq!(
        store.find_tune_by_sha(&v.id, &rev.sha256).unwrap().label,
        "stock"
    );

    // second revision, then label edit, then delete keeps the other file
    fs::write(&src, b"patched rom bytes").unwrap();
    let rev2 = store
        .add_tune(&v.id, &src, "stage1", "", "save", "A2TB000N")
        .unwrap();
    let mut renamed = rev2.clone();
    renamed.label = "stage1-patched".into();
    store.update_tune(&v.id, renamed).unwrap();
    let tunes = store.list_tunes(&v.id);
    assert_eq!(tunes.len(), 2);
    store.delete_tune(&v.id, &rev.id).unwrap();
    let tunes = store.list_tunes(&v.id);
    assert_eq!(tunes.len(), 1);
    assert_eq!(tunes[0].label, "stage1-patched");
    assert!(!store.tune_path(&v.id, &rev).exists());
    assert!(store.tune_path(&v.id, &rev2).exists());

    // log gate: only a connected ECU matching the vehicle may file
    fs::write(&src, b"rpm,map\n1000,15.2\n").unwrap();
    assert!(
        store
            .add_log(&v.id, &src, "wrong ecu", "52125A5099")
            .is_err()
    );
    assert!(store.add_log(&v.id, &src, "not connected", "").is_err());
    let log = store
        .add_log(&v.id, &src, "pull 3rd gear", "52125A5007")
        .unwrap();
    assert_eq!(log.ecu_id, "52125A5007");
    assert_eq!(store.list_logs(&v.id).len(), 1);
    assert!(store.log_path(&v.id, &log).exists());
    store.delete_log(&v.id, &log.id).unwrap();
    assert!(store.list_logs(&v.id).is_empty());

    // vehicle delete takes the whole tree with it
    store.delete_vehicle(&v.id).unwrap();
    assert!(store.list_vehicles().is_empty());
    assert!(!store.root().join("vehicles").join(&v.id).exists());
}

#[test]
fn default_root_is_under_documents() {
    // if an override is set in this environment there is nothing to
    // assert here (edition-2024 forbids mutating env in parallel tests)
    if std::env::var_os("RLIVETUNER_MANAGER_ROOT").is_some() {
        return;
    }
    let r = Store::default_root();
    let s = r.display().to_string();
    assert!(s.contains("Documents"), "default root: {s}");
    assert!(
        s.ends_with(r"RLiveTuner\Manager") || s.ends_with("RLiveTuner/Manager"),
        "default root: {s}"
    );
}

#[test]
fn reported_vin_matches_profiles_without_guessing_from_firmware() {
    use rt_core::snapshot::{VehicleInfo, WorkerStatus};
    let store = tmp_store("vin");
    let mut status = WorkerStatus {
        connected: true,
        vehicle_info: Some(VehicleInfo {
            vin: Ok("4S3BL676586000001".into()),
            calibration_ids: vec!["A2TB000N".into()],
            cvns: vec![],
        }),
        ..Default::default()
    };
    let mut car = store.create_vehicle("Subaru", "Legacy GT", "2008");
    car.rom_id = "A2TB000N".into();
    car.vin = "4S3BL676586".into();
    store.update_vehicle(car.clone()).unwrap();
    assert!(status.matching_vehicles(&store.list_vehicles()).is_empty());
    assert!(status.vin_conflict(&car.vin));
    assert!(!status.vin_conflict(" "));
    car.vin = " 4s3bl676586000001 ".into();
    store.update_vehicle(car.clone()).unwrap();
    assert!(!status.vin_conflict(&car.vin));
    assert_eq!(
        status.matching_vehicles(&store.list_vehicles())[0].id,
        car.id
    );
    let mut bench = store.create_vehicle("Bench", "Donor", "");
    bench.vin = car.vin.clone();
    store.update_vehicle(bench).unwrap();
    assert_eq!(status.matching_vehicles(&store.list_vehicles()).len(), 2);
    status.vehicle_info.as_mut().unwrap().vin = Err("timeout");
    assert!(status.matching_vehicles(&store.list_vehicles()).is_empty());
    assert!(!status.vin_conflict("different"));
    fs::remove_dir_all(store.root()).unwrap();
}
