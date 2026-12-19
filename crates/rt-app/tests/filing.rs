//! A finished REC take files into the OPEN vehicle's logs/ folder,
//! gated by the same connected-ECU == vehicle-ECU policy as manual
//! log imports.

use std::path::PathBuf;

use rt_app::app::file_take;
use rt_core::tunestore::Store;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rt_filing_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    (Store::open(&dir).unwrap(), dir)
}

#[test]
fn filed_take_lands_in_vehicle_logs_and_gates_on_ecu() {
    let (store, dir) = tmp_store("gate");
    let v = store.create_vehicle("Subaru", "Legacy GT", "2008").unwrap();

    let csv = dir.join("take.csv");
    std::fs::write(&csv, "sample,time,RPM\n1,0.000,800\n2,0.100,900\n").unwrap();

    // unidentified vehicle: filing refused, take stays put
    let err = file_take(&store, &v.id, &csv, "pull in 3rd", "52125AS007").unwrap_err();
    assert!(err.contains("ECU ID not identified"), "gate said: {err}");
    assert!(csv.exists(), "rejected take must survive in sessions/");

    // vehicle knows its ECU now; a DIFFERENT ECU on the bus is refused
    let mut v2 = store.get_vehicle(&v.id).unwrap();
    v2.ecu_id = "52125AS007".into();
    store.update_vehicle(v2).unwrap();
    assert!(file_take(&store, &v.id, &csv, "x", "9999999999").is_err());

    // matching ECU: the take lands under vehicles/<vid>/logs/
    let dest = file_take(&store, &v.id, &csv, "pull in 3rd", "52125AS007").unwrap();
    let expect_root = store.root().join("vehicles").join(&v.id).join("logs");
    assert!(
        dest.starts_with(&expect_root),
        "filed at {}",
        dest.display()
    );
    assert_eq!(store.list_logs(&v.id).unwrap().len(), 1);

    // caller removes the temp copy; the filed file is independent
    std::fs::remove_file(&csv).unwrap();
    assert!(dest.exists());
    assert!(dest.display().to_string().ends_with(".csv"));
}
