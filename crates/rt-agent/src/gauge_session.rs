//! Shared gauge persistence and snapshots for the desktop and registry.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rt_core::gauges::{GaugeConfig, Reading};
use serde::Serialize;

use super::Session;

const FILE: &str = "gauge-dashboard.json";

#[derive(Default)]
pub(super) struct GaugeStore {
    loaded: Option<(PathBuf, Result<(), String>)>,
}

#[derive(Serialize)]
pub struct GaugeDashboardView {
    #[serde(flatten)]
    pub config: GaugeConfig,
    pub readings: Vec<Reading>,
    pub choices: Vec<GaugeChoice>,
}

#[derive(Serialize)]
pub struct GaugeChoice {
    pub channel: String,
    pub unit: String,
}

fn load(root: &Path) -> Result<GaugeConfig, String> {
    let path = root.join(FILE);
    let error = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(GaugeConfig::default()),
        Err(e) => return Err(error(&e)),
    };
    let config: GaugeConfig = serde_json::from_str(&text).map_err(|e| error(&e))?;
    config.validate().map_err(|e| error(&e))?;
    Ok(config)
}

fn save(root: &Path, config: &GaugeConfig) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let path = root.join(FILE);
    let body = serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?;
    let result = (|| -> io::Result<()> {
        fs::create_dir_all(root)?;
        let (stage, mut file) = loop {
            let stage = root.join(format!(
                ".{FILE}.{}.{}.tmp",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new().create_new(true).write(true).open(&stage) {
                Ok(file) => break (stage, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let wrote = file.write_all(&body).and_then(|()| file.sync_all());
        drop(file);
        let result = wrote.and_then(|()| fs::rename(&stage, &path));
        if result.is_err() {
            let _ = fs::remove_file(stage);
        }
        result
    })();
    result.map_err(|e| format!("{}: {e}", path.display()))
}

impl Session {
    fn ensure_gauge_store(&self, store: &mut GaugeStore, root: &Path) -> Result<(), String> {
        if let Some((loaded, result)) = &store.loaded
            && loaded == root
        {
            return result.clone();
        }
        let config = load(root);
        let mut dashboard = self.worker.gauges.lock().unwrap();
        dashboard.clear();
        dashboard.set_config(config.clone().unwrap_or_default());
        let result = config.map(|_| ());
        store.loaded = Some((root.to_path_buf(), result.clone()));
        result
    }

    pub fn gauge_dashboard(&self) -> Result<GaugeDashboardView, String> {
        let mut store = self.gauge_store.lock().unwrap();
        let root = self.store_root.lock().unwrap().clone();
        self.ensure_gauge_store(&mut store, &root)?;
        let dashboard = self.worker.gauges.lock().unwrap();
        let choices = dashboard
            .choices()
            .iter()
            .cloned()
            .map(|(channel, unit)| GaugeChoice { channel, unit })
            .collect();
        Ok(GaugeDashboardView {
            config: dashboard.config().clone(),
            readings: dashboard.readings(Instant::now()),
            choices,
        })
    }

    /// Ordered replacement, optionally requiring the view the caller edited.
    pub fn set_gauge_dashboard(
        &self,
        config: GaugeConfig,
        expected: Option<&GaugeConfig>,
    ) -> Result<(), String> {
        config.validate()?;
        let mut store = self.gauge_store.lock().unwrap();
        let root = self.store_root.lock().unwrap().clone();
        self.ensure_gauge_store(&mut store, &root)?;
        {
            let dashboard = self.worker.gauges.lock().unwrap();
            if expected.is_some_and(|expected| expected != dashboard.config()) {
                return Err(
                    "Dashboard changed since configuration opened; reload before saving".into(),
                );
            }
            for g in &config.gauges {
                let already_saved = dashboard
                    .config()
                    .gauges
                    .iter()
                    .any(|old| old.channel == g.channel && old.unit == g.unit);
                if !already_saved && !dashboard.is_logged(g) {
                    return Err(format!(
                        "{} ({}): choose a currently logged, unambiguous channel",
                        g.channel, g.unit
                    ));
                }
            }
        }
        // Never perform filesystem I/O under the sample worker's lock.
        save(&root, &config)?;
        self.worker.gauges.lock().unwrap().set_config(config);
        Ok(())
    }

    /// Only the desktop drains alerts; reading gauges remotely never plays a sound.
    pub fn take_gauge_alert(&self) -> bool {
        let mut store = self.gauge_store.lock().unwrap();
        let root = self.store_root.lock().unwrap().clone();
        self.ensure_gauge_store(&mut store, &root).is_ok() && self.worker.take_gauge_alert()
    }
}
