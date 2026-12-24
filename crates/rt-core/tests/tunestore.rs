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
fn a_vehicle_that_cannot_be_written_is_an_error() {
    let store = tmp_store("blocked");
    let vehicles = store.root().join("vehicles");
    fs::remove_dir(&vehicles).unwrap();
    fs::write(&vehicles, "").unwrap();
    assert!(store.create_vehicle("Subaru", "Legacy", "2008").is_err());
    fs::remove_dir_all(store.root()).unwrap();
}

#[test]
fn vehicle_and_revision_lifecycle() {
    let store = tmp_store("life");
    let v = store.create_vehicle("Subaru", "Legacy GT", "2008").unwrap();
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
    let twin = store.create_vehicle("Subaru", "Legacy GT", "2008").unwrap();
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
    let tunes = store.list_tunes(&v.id).unwrap();
    assert_eq!(tunes.len(), 2);
    store.delete_tune(&v.id, &rev.id).unwrap();
    let tunes = store.list_tunes(&v.id).unwrap();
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
    assert_eq!(store.list_logs(&v.id).unwrap().len(), 1);
    assert!(store.log_path(&v.id, &log).exists());
    store.delete_log(&v.id, &log.id).unwrap();
    assert!(store.list_logs(&v.id).unwrap().is_empty());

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
    let mut car = store.create_vehicle("Subaru", "Legacy GT", "2008").unwrap();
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
    let mut bench = store.create_vehicle("Bench", "Donor", "").unwrap();
    bench.vin = car.vin.clone();
    store.update_vehicle(bench).unwrap();
    assert_eq!(status.matching_vehicles(&store.list_vehicles()).len(), 2);
    status.vehicle_info.as_mut().unwrap().vin = Err("timeout");
    assert!(status.matching_vehicles(&store.list_vehicles()).is_empty());
    assert!(!status.vin_conflict("different"));
    fs::remove_dir_all(store.root()).unwrap();
}

#[test]
fn a_damaged_list_is_never_replaced() {
    let store = tmp_store("damaged");
    let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    v.rom_id = "A2TB000N".into();
    v.ecu_id = "52125A5007".into();
    let v = store.update_vehicle(v).unwrap();
    let dir = store.root().join("vehicles").join(&v.id);
    let src = store.root().join("src.bin");
    fs::write(&src, b"x").unwrap();
    let tune = store
        .add_tune(&v.id, &src, "one", "", "import", "A2TB000N")
        .unwrap();
    let log = store.add_log(&v.id, &src, "one", "52125A5007").unwrap();
    let files = || {
        let count = |d: &str| fs::read_dir(dir.join(d)).unwrap().count();
        (count("roms"), count("logs"))
    };
    // Both lists remain readable, but atomic replacement is denied.
    for name in ["tunes.json", "logs.json"] {
        let path = dir.join(name);
        let original = fs::metadata(&path).unwrap().permissions();
        let mut protected = original.clone();
        protected.set_readonly(true);
        fs::set_permissions(&path, protected).unwrap();
        if name == "tunes.json" {
            assert!(store.delete_tune(&v.id, &tune.id).is_err());
            assert!(store.tune_path(&v.id, &tune).exists());
        } else {
            assert!(store.delete_log(&v.id, &log.id).is_err());
            assert!(store.log_path(&v.id, &log).exists());
        }
        fs::set_permissions(&path, original).unwrap();
    }
    for name in ["tunes.json", "logs.json"] {
        let path = dir.join(name);
        let half = fs::read(&path).unwrap()[..20].to_vec();
        fs::write(&path, &half).unwrap();
    }
    let kept = files();
    assert_eq!(kept, (1, 1), "nothing is left aside after a refused delete");
    assert!(store.list_tunes(&v.id).is_err() && store.list_logs(&v.id).is_err());
    assert!(
        store
            .add_tune(&v.id, &src, "two", "", "import", "A2TB000N")
            .is_err()
    );
    assert!(store.add_log(&v.id, &src, "two", "52125A5007").is_err());
    assert!(store.delete_tune(&v.id, &tune.id).is_err());
    assert!(store.delete_log(&v.id, &log.id).is_err());
    assert_eq!(files(), kept, "no file added or removed");
    for name in ["tunes.json", "logs.json"] {
        assert_eq!(fs::read(dir.join(name)).unwrap().len(), 20, "{name}");
    }
    let _ = fs::remove_dir_all(store.root());
}

#[test]
fn one_damaged_dtc_report_does_not_hide_the_others() {
    use rt_core::tunestore::{DtcSource, StoredScan};
    let store = tmp_store("dtc-damaged");
    let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    v.ecu_id = "52125A5007".into();
    let v = store.update_vehicle(v).unwrap();
    let good = store
        .file_dtc_report(
            &v.id,
            &v.ecu_id,
            None,
            DtcSource::Mock,
            vec!["P0301".into()],
            StoredScan::NotScanned,
            Default::default(),
        )
        .unwrap();
    let dir = store
        .root()
        .join("vehicles")
        .join(&v.id)
        .join("dtc-reports");
    fs::write(dir.join("bad.json"), b"{").unwrap();
    let (reports, damaged) = store.read_dtc_reports(&v.id).unwrap();
    assert!(reports.len() == 1 && reports[0].id == good.id);
    assert_eq!(damaged, ["bad.json"]);
    store.delete_dtc_report(&v.id, &good.id).unwrap();
    assert!(dir.join("bad.json").exists());
    let _ = fs::remove_dir_all(store.root());
}

#[test]
fn similar_profile_names_cannot_replace_each_other() {
    let store = tmp_store("profiles");
    let save = |name: &str, param: &str| {
        store.save_profile(rt_core::tunestore::LogProfile {
            name: name.into(),
            params: vec![param.into()],
            push: None,
            notes: String::new(),
            created: 0,
        })
    };
    save("Cold/start", "RPM").unwrap();
    assert!(save("Cold start", "MAP").is_err());
    assert!(store.delete_profile("Cold start").is_err());
    assert_eq!(store.get_profile("Cold/start").unwrap().params, ["RPM"]);
    save("Cold/start", "MAP").unwrap();
    assert_eq!(store.get_profile("Cold/start").unwrap().params, ["MAP"]);
    store.delete_profile("Cold/start").unwrap();
    assert!(store.list_profiles().is_empty());
    let _ = fs::remove_dir_all(store.root());
}

#[test]
fn every_rom_in_the_folder_is_listed_and_can_carry_notes() {
    let store = tmp_store("index");
    let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    v.rom_id = "A2TB000N".into();
    let v = store.update_vehicle(v).unwrap();
    let roms = store.root().join("vehicles").join(&v.id).join("roms");
    let backup = roms.join("52125A5007-20261216-222309.ecu-flash.bin");
    let tuned = roms.join("52125A5007-20261216-222309.ecu-flash.tuned-1.bin");
    fs::write(&backup, b"stock").unwrap();
    fs::write(&tuned, b"tuned").unwrap();
    fs::write(roms.join("by-hand-tuned.ecu-flash.bin"), b"tuned").unwrap(); // same bytes, own notes
    fs::write(roms.join(".rlivetuner-flash-1-0.part"), b"half").unwrap();
    fs::write(roms.join("readme.txt"), b"text").unwrap();

    store.index_tunes(&v.id).unwrap();
    let tunes = store.list_tunes(&v.id).unwrap();
    let found: Vec<_> = tunes.iter().map(|t| (&*t.label, &*t.origin)).collect();
    assert_eq!(
        found,
        [
            ("52125A5007-20261216-222309.ecu-flash", "read"),
            ("52125A5007-20261216-222309.ecu-flash.tuned-1", "save"),
            ("by-hand-tuned.ecu-flash", "file"),
        ]
    );

    // Notes survive another scan and the app writing the file again.
    let mut noted = tunes[1].clone();
    noted.notes = "Less timing at 3000 rpm\nTry again when cold".into();
    store.update_tune(&v.id, noted.clone()).unwrap();
    fs::write(&tuned, b"tuned more").unwrap();
    assert!(store.rom_written(&tuned, "save", "A2TB000N").unwrap());
    store.index_tunes(&v.id).unwrap();
    let tunes = store.list_tunes(&v.id).unwrap();
    assert_eq!(tunes.len(), 3);
    assert_eq!((&tunes[1].id, &tunes[1].notes), (&noted.id, &noted.notes));
    assert_eq!(tunes[1].rom_id, "A2TB000N");
    assert_eq!(
        (tunes[1].sha256.clone(), tunes[1].size),
        Store::hash_file(&tuned).unwrap()
    );

    // Filing an image that is already here makes no second copy.
    let filed = store
        .add_tune(&v.id, &backup, "Read from ECU", "", "read", "A2TB000N")
        .unwrap();
    assert_eq!((&filed.id, &*filed.label), (&tunes[0].id, "Read from ECU"));
    assert_eq!(store.list_tunes(&v.id).unwrap().len(), 3);

    // Unless the file was replaced: then the record is about the new one.
    fs::write(&backup, b"another stock").unwrap();
    let filed = store
        .add_tune(&v.id, &backup, "", "", "file", "A2TB000N")
        .unwrap();
    assert_eq!((&filed.id, &*filed.origin), (&tunes[0].id, "file"));
    assert_eq!(
        (filed.sha256, filed.size),
        Store::hash_file(&backup).unwrap()
    );

    // A flashed image is kept once, wherever its file was.
    let outside = store.root().join("friend.bin");
    let kept = store.keep_flashed(&v.id, &outside, b"theirs").unwrap();
    let kept = kept.unwrap();
    assert_eq!((&*kept.label, &*kept.origin), ("friend", "flash"));
    assert_eq!(fs::read(store.tune_path(&v.id, &kept)).unwrap(), b"theirs");
    let again = store.keep_flashed(&v.id, &outside, b"theirs").unwrap();
    assert!(again.is_none());

    // Deleting is final: the next scan finds nothing to bring back.
    store.delete_tune(&v.id, &noted.id).unwrap();
    store.index_tunes(&v.id).unwrap();
    assert!(!tuned.exists());
    assert_eq!(store.list_tunes(&v.id).unwrap().len(), 3);

    // A record whose file was replaced or removed is not a copy of the image.
    let path = store.tune_path(&v.id, &kept);
    fs::write(&path, b"replaced by hand").unwrap();
    assert!(store.find_tune_by_sha(&v.id, &kept.sha256).is_none());
    let again = store.keep_flashed(&v.id, &outside, b"theirs").unwrap();
    let again = again.unwrap();
    assert_eq!(fs::read(store.tune_path(&v.id, &again)).unwrap(), b"theirs");
    fs::remove_file(store.tune_path(&v.id, &again)).unwrap();
    assert!(
        store
            .keep_flashed(&v.id, &outside, b"theirs")
            .unwrap()
            .is_some()
    );

    // The app lists what it wrote there, whatever its type. New bytes lose the
    // id that was proven for the old ones.
    let odd = roms.join("export.rom");
    fs::write(&odd, b"one").unwrap();
    assert!(store.rom_written(&odd, "save", "A2TB000N").unwrap());
    let listed = || {
        let all = store.list_tunes(&v.id).unwrap();
        all.into_iter().find(|t| t.file == "roms/export.rom")
    };
    assert_eq!(listed().unwrap().rom_id, "A2TB000N");
    store.rom_written(&odd, "save", "").unwrap();
    assert_eq!(listed().unwrap().rom_id, "A2TB000N");
    fs::write(&odd, b"two").unwrap();
    store.rom_written(&odd, "save", "").unwrap();
    assert_eq!(listed().unwrap().rom_id, "");

    // A damaged list is reported, not replaced.
    let list = roms.with_file_name("tunes.json");
    fs::write(&list, "[{").unwrap();
    assert!(store.index_tunes(&v.id).is_err());
    assert_eq!(fs::read_to_string(&list).unwrap(), "[{");
    fs::remove_dir_all(store.root()).unwrap();
}

/// A vehicle that accepts ROMs and logs, and its folder.
fn identified(store: &Store) -> (rt_core::tunestore::Vehicle, std::path::PathBuf) {
    let mut v = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
    v.rom_id = "A2TB000N".into();
    v.ecu_id = "52125A5007".into();
    let v = store.update_vehicle(v).unwrap();
    let dir = store.root().join("vehicles").join(&v.id);
    (v, dir)
}

#[test]
fn a_record_cannot_delete_a_file_outside_its_folder() {
    let store = tmp_store("outside");
    let (v, dir) = identified(&store);
    let src = store.root().join("keep.bin");
    fs::write(&src, b"x").unwrap();
    let tune = store
        .add_tune(&v.id, &src, "one", "", "import", "A2TB000N")
        .unwrap();
    let log = store.add_log(&v.id, &src, "one", "52125A5007").unwrap();
    for file in ["../../../keep.bin", "../../keep.bin", "", "vehicle.json"] {
        for (list, folder) in [("tunes.json", "roms/"), ("logs.json", "logs/")] {
            let path = dir.join(list);
            let mut all: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            all[0]["file"] = match file {
                "vehicle.json" => file.into(),
                _ => format!("{folder}{file}").into(),
            };
            fs::write(&path, all.to_string()).unwrap();
        }
        assert!(store.delete_tune(&v.id, &tune.id).is_err(), "{file}");
        assert!(store.delete_log(&v.id, &log.id).is_err(), "{file}");
    }
    assert!(src.exists() && dir.join("vehicle.json").exists());
    for id in ["", ".", "..", "../vehicles"] {
        assert!(store.delete_vehicle(id).is_err(), "{id}");
        assert!(store.get_vehicle(id).is_none(), "{id}");
    }
    assert!(dir.join("roms").exists());
    fs::remove_dir_all(store.root()).unwrap();
}

#[test]
fn a_copied_vehicle_folder_is_its_own_vehicle() {
    let store = tmp_store("copied");
    let (v, dir) = identified(&store);
    let copy = dir.with_file_name("legacy-copy");
    fs::create_dir_all(copy.join("roms")).unwrap();
    fs::copy(dir.join("vehicle.json"), copy.join("vehicle.json")).unwrap();
    let mut ids: Vec<_> = store.list_vehicles().into_iter().map(|v| v.id).collect();
    ids.sort();
    assert_eq!(ids, [v.id.as_str(), "legacy-copy"]);
    let mut second = store.saved_vehicle("legacy-copy").unwrap();
    second.notes = "second car".into();
    store.update_vehicle(second).unwrap();
    assert_eq!(store.get_vehicle(&v.id).unwrap().notes, "");
    store.delete_vehicle("legacy-copy").unwrap();
    assert!(dir.join("vehicle.json").exists() && !copy.exists());
    fs::remove_dir_all(store.root()).unwrap();
}

#[test]
fn logs_filed_at_the_same_time_are_all_listed() {
    let store = tmp_store("log-race");
    let (v, _) = identified(&store);
    let src = store.root().join("log.csv");
    fs::write(&src, b"rpm\n1000\n").unwrap();
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                for _ in 0..8 {
                    store.add_log(&v.id, &src, "", "52125A5007").unwrap();
                }
            });
        }
    });
    assert_eq!(store.list_logs(&v.id).unwrap().len(), 32);
    fs::remove_dir_all(store.root()).unwrap();
}

#[cfg(windows)]
#[test]
fn a_file_in_use_keeps_its_record() {
    use std::os::windows::fs::OpenOptionsExt;
    let store = tmp_store("in-use");
    let (v, _) = identified(&store);
    let src = store.root().join("src.bin");
    fs::write(&src, b"x").unwrap();
    let tune = store
        .add_tune(&v.id, &src, "mine", "my notes", "import", "A2TB000N")
        .unwrap();
    let mut read = fs::OpenOptions::new();
    let held = read
        .read(true)
        .share_mode(1)
        .open(store.tune_path(&v.id, &tune));
    let held = held.unwrap();
    assert!(store.delete_tune(&v.id, &tune.id).is_err());
    store.index_tunes(&v.id).unwrap();
    assert_eq!(
        store.list_tunes(&v.id).unwrap(),
        std::slice::from_ref(&tune)
    );
    drop(held);
    // Windows would rename a read-only file and then not delete it.
    let read_only = |on| {
        let path = store.tune_path(&v.id, &tune);
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(on);
        fs::set_permissions(path, permissions).unwrap();
    };
    read_only(true);
    let error = store.delete_tune(&v.id, &tune.id).unwrap_err().to_string();
    assert!(error.contains("read-only"), "{error}");
    assert_eq!(store.list_tunes(&v.id).unwrap().len(), 1);
    assert!(store.tune_path(&v.id, &tune).exists());
    read_only(false);
    store.delete_tune(&v.id, &tune.id).unwrap();
    assert!(store.list_tunes(&v.id).unwrap().is_empty());
    fs::remove_dir_all(store.root()).unwrap();
}
