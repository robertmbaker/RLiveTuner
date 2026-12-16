use super::Session;
use rt_comms::wideband::Config;
use rt_comms::wideband_analysis::{FIELDS, Input, Primary, Run, Setup};
use rt_core::tunestore::Store;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Instant,
};
fn file(root: &Path, id: &str) -> Result<PathBuf, String> {
    Store::open_existing(root)
        .and_then(|s| s.saved_vehicle(id))
        .map_err(|e| e.to_string())?;
    Ok(root.join("vehicles").join(id).join("wideband.json"))
}
pub(super) fn load(root: &Path, id: &str) -> Result<Option<Config>, String> {
    let path = file(root, id)?;
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let c: Config = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    c.validate()?;
    Ok(Some(c))
}
pub(super) fn load_analysis(root: &Path, id: &str) -> Result<Option<Setup>, String> {
    let path = file(root, id)?.with_file_name("wideband-analysis.json");
    match fs::read(path) {
        Ok(bytes) => {
            let setup: Setup = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            setup.validate()?;
            Ok(Some(setup))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
// This inspects the open document (including unsaved edits), never the live ECU.
fn assignments(get: impl Fn(u32, usize) -> Option<Vec<u8>>) -> Option<Value> {
    let id = b"A2TB000N.A2TBAM16.250724";
    if get(0xe1e30, id.len())? != id
        || get(0xef960, 8)? != [0x2f, 0xe6, 0xff, 0xcb, 0x4f, 0x22, 0x7f, 0xfc]
    {
        return None;
    }
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (addr, label) in [
        (0xe9ebc, "map blending"),
        (0xe9ec0, "map switching"),
        (0xea090, "fuel pressure"),
        (0xea07c, "wideband"),
    ] {
        match get(addr, 1)?.first()? {
            1 => left.push(label),
            2 => right.push(label),
            _ => (),
        }
    }
    let cells = get(0xea0dc, 22)?;
    let flat = cells.chunks_exact(2).all(|cell| cell == &cells[..2]);
    Some(
        json!({"left":left,"right":right,"flat_scaling":flat,"mode":get(0xea07c,1)?[0],"conflict":left.len()>1||right.len()>1}),
    )
}
#[cfg(test)]
#[test]
fn wideband_assignment_conflict_is_layout_specific() {
    assert!(assignments(|_, _| None).is_none());
    let sample = |a, n| {
        Some(match a {
            0xe1e30 => b"A2TB000N.A2TBAM16.250724".to_vec(),
            0xef960 => vec![0x2f, 0xe6, 0xff, 0xcb, 0x4f, 0x22, 0x7f, 0xfc],
            0xea07c | 0xea090 => vec![1; n],
            _ => vec![0; n],
        })
    };
    let info = assignments(sample).unwrap();
    assert_eq!(info["conflict"], true);
    assert_eq!(info["flat_scaling"], true);
    assert_eq!(info["left"], json!(["fuel pressure", "wideband"]));
}

impl Session {
    pub fn wideband_status(&self) -> Value {
        let assignments = self.rom.try_lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|rs| assignments(|a, n| rs.doc.get(a, n).map(|v| v.to_vec())))
        });
        let scope = self.dtc_scope.lock().unwrap();
        let active = self.worker.wideband.current();
        let status = active.as_ref().map(|a| a.status.load_full());
        let now = Instant::now();
        let sample = status.as_ref().and_then(|s| s.sample(now));
        let st = self.worker.status.load();
        let run = self.worker.analysis.active.load_full();
        let mut derived = json!({});
        if st.connected
            && st.running
            && let Some(r) = &run
            && r.epoch == st.connection_epoch
            && let Some(row) = r.latest.load_full()
            && now.saturating_duration_since(row.0).as_millis() <= 500
        {
            for ((name, _), v) in FIELDS.into_iter().zip(row.1) {
                derived[name] = json!(v);
            }
        }
        json!({
            "vehicle_epoch":scope.epoch.load(Ordering::Acquire),"vehicle_selected":scope.selected.is_some(),
            "connection_epoch":st.connection_epoch,"mock":st.connected&&st.mock_flash_backup,"connected":st.connected,
            "saved":scope.wideband,"saved_analysis":scope.analysis,"settings_error":scope.wideband_error,
            "active":active.as_ref().map(|a|&a.config),"analysis":run.as_ref().map(|r|&r.setup),
            "simulated":active.as_ref().is_some_and(|f|f.simulated),"scenario":run.as_ref().and_then(|r|r.scenario.as_ref()),
            "derived":derived,"health":status.as_ref().map(|s|s.health(now)),"open_rom_assignments":assignments,
            "state":status.as_ref().map_or("off",|s|s.state(now)),"error":status.as_ref().and_then(|s|s.error.as_ref()),
            "valid":status.as_ref().map_or(0,|s|s.valid),"rejected":status.as_ref().map_or(0,|s|s.rejected),
            "lambda":sample.map(|v|v[0]),"afr":sample.map(|v|v[1]),"age_ms":sample.map(|v|v[2])
        })
    }
    pub(crate) fn configure_wideband(&self, args: &Value) -> Result<Value, String> {
        let root = self.store_root.lock().unwrap().clone();
        let mut scope = self.dtc_scope.lock().unwrap();
        if args["vehicle_epoch"].as_u64() != Some(scope.epoch.load(Ordering::Acquire))
            || scope.selected.as_ref().is_some_and(|(r, _)| r != &root)
        {
            return Err("Vehicle changed; refresh wideband status".into());
        }
        let op = args["operation"].as_str().ok_or("Missing operation")?;
        if !matches!(op, "save" | "save_analysis") && self.recording() {
            return Err("Stop recording before changing wideband channels".into());
        }
        if op == "stop" {
            self.worker.analysis.active.store(None);
            self.worker.wideband.stop()
        } else if matches!(op, "analyze" | "save_analysis" | "simulate") {
            let setup: Setup =
                serde_json::from_value(args["analysis"].clone()).map_err(|e| e.to_string())?;
            setup.validate()?;
            if op == "save_analysis" {
                let (_, id) = scope
                    .selected
                    .as_ref()
                    .ok_or("Open a saved vehicle first")?;
                let path = file(&root, id)?.with_file_name("wideband-analysis.json");
                let tmp = path.with_extension("json.tmp");
                fs::write(
                    &tmp,
                    serde_json::to_vec_pretty(&setup).map_err(|e| e.to_string())?,
                )
                .and_then(|_| fs::rename(&tmp, &path))
                .map_err(|e| e.to_string())?;
                scope.analysis = load_analysis(&root, id)?;
            } else {
                let st = self.worker.status.load_full();
                if !st.connected || args["connection_epoch"].as_u64() != Some(st.connection_epoch) {
                    return Err("Connect and refresh wideband status first".into());
                }
                if self.worker.analysis.active.load().is_some() {
                    return Err("Stop active analysis first".into());
                }
                if setup.primary == Primary::Ecu && setup.input == Input::Off {
                    return Err("Choose an ECU input".into());
                }
                let scenario = if op == "simulate" {
                    if !st.mock_flash_backup || self.worker.wideband.current().is_some() {
                        return Err(
                            "Simulation requires the in-process mock and no serial device".into(),
                        );
                    }
                    let case = args["scenario"].as_str().ok_or("Select a scenario")?;
                    let mut cfg: Config = serde_json::from_value(args["config"].clone())
                        .map_err(|e| e.to_string())?;
                    cfg.port = "SIM".into();
                    cfg.validate()?;
                    self.worker.wideband.simulate(cfg, case)?;
                    Some(case.to_owned())
                } else {
                    if st.mock_flash_backup {
                        return Err("Use simulation on the mock ECU".into());
                    }
                    if setup.primary == Primary::Serial && self.worker.wideband.current().is_none()
                    {
                        return Err("Connect serial first or select ECU primary".into());
                    }
                    None
                };
                self.worker
                    .analysis
                    .active
                    .store(Some(std::sync::Arc::new(Run {
                        setup,
                        epoch: st.connection_epoch,
                        scenario,
                        since: Instant::now(),
                        latest: Default::default(),
                    })));
            }
        } else {
            let config: Config =
                serde_json::from_value(args["config"].clone()).map_err(|e| e.to_string())?;
            config.validate()?;
            match op {
                "save" => {
                    let (_, id) = scope
                        .selected
                        .as_ref()
                        .ok_or("Open a saved vehicle first")?;
                    let path = file(&root, id)?;
                    let tmp = path.with_extension("json.tmp");
                    fs::write(
                        &tmp,
                        serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?,
                    )
                    .and_then(|_| fs::rename(&tmp, &path))
                    .map_err(|e| e.to_string())?;
                    scope.wideband = load(&root, id)?;
                    scope.wideband_error = None;
                }
                "start" => self.worker.wideband.start(config)?,
                _ => return Err("Expected save, start or stop".into()),
            }
        }
        drop(scope);
        Ok(self.wideband_status())
    }
}
