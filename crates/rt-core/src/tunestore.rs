//! ROM/tune manager store: per-vehicle metadata plus the ROM revisions
//! and log files produced for each vehicle (SPEC.md §8.1). The store is
//! a plain directory tree under a configurable root (default
//! %USERPROFILE%\Documents\RLiveTuner\Manager):
//!
//! ```text
//! <root>/vehicles/<vehicle-id>/
//!     vehicle.json      metadata (make/model/year/VIN/mileage/mods/notes)
//!     tunes.json        ROM revision records
//!     logs.json         log records
//!     dtc-reports/     completed active-code scans (one JSON per scan)
//!     roms/             revisions (<rev-id><ext>), ECU backups, tuned images
//!     logs/             one copy per log file
//! ```
//!
//! Everything about a car stays under its directory, so copying that one
//! directory exports it. `index_tunes` gives every image in `roms/` a
//! record, so each one can carry a name and notes.
//!
//! Metadata stays human-editable JSON; ROM/log bytes are content-hashed
//! (sha256) so a revision can always be proven identical to what was
//! flashed. No database, no locks: one process owns the store at a time.
//!
//! Identity gates (SPEC.md §8.1): a vehicle gains `ecu_id` when an ECU
//! is identified on the bus and `rom_id` from the calibration token a
//! ROM image declares (defs `id_string`). ROM revisions are filed only
//! when the file's id matches the vehicle's `rom_id`; log files only
//! when the connected ECU's id matches the vehicle's `ecu_id`. Images read
//! from or written to that ECU are kept on the strength of the ECU match;
//! their record has no `rom_id` until definitions identify them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Everything we track about one car.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Vehicle {
    /// store-wide unique id: <slug(year-make-model)>-<8 hex>; doubles as
    /// the vehicle dir name (uniqueness re-rolled in create_vehicle on
    /// dir collision). Never shown in the manager list view.
    pub id: String,
    pub make: String,
    pub model: String,
    pub year: String,
    #[serde(default)]
    pub owner: String,
    /// calibration id the vehicle's ROM declares (e.g. A2TB000N);
    /// gate for filing ROM revisions under this vehicle
    #[serde(default)]
    pub rom_id: String,
    /// ECU hardware id identified on the bus ($AA identify, e.g.
    /// 52125A5007); gate for filing logs under this vehicle
    #[serde(default)]
    pub ecu_id: String,
    pub vin: String,
    pub mileage: String,
    pub mods: Vec<String>,
    pub notes: String,
    pub created: i64,
    pub updated: i64,
}

/// One ROM revision kept for a vehicle. `file` is relative to the
/// vehicle dir (roms/<rev-id><ext>).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuneRev {
    pub id: String,
    pub label: String,
    pub notes: String,
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub created: i64,
    /// where it came from: "import", "save" (edited in-app), "read" (from
    /// the ECU), "flash" (written to the ECU) or "file" (found in roms/)
    pub origin: String,
    /// calibration id the file declared when it was filed (gate proof)
    #[serde(default)]
    pub rom_id: String,
    /// original path the copy was taken from (provenance only)
    pub source_path: String,
}

/// A named logging-parameter selection for repeatable sessions
/// (Logger tab profiles; the AI copilot authors these too). Global
/// to the manager store — a profile names params, not a vehicle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogProfile {
    pub name: String,
    /// exact set of param names to enable (everything else off)
    pub params: Vec<String>,
    /// Push v2 rate (20 or 100 Hz) by param name. `None` in profiles that
    /// never chose rates: loading one leaves the applied Push set alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<std::collections::BTreeMap<String, u8>>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub created: i64,
}

/// One log file kept for a vehicle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: String,
    pub note: String,
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub created: i64,
    pub source_path: String,
    /// ECU id identified on the bus when this log was filed (gate proof)
    #[serde(default)]
    pub ecu_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DtcFrame {
    pub code: String,
    pub rpm: f32,
    pub coolant_c: i16,
    pub vehicle_speed_kph: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StoredScan {
    #[default]
    NotScanned,
    Unavailable {
        reason: String,
    },
    Read {
        codes: Vec<String>,
        frames: Vec<DtcFrame>,
        frame_error: Option<String>,
    },
}

impl StoredScan {
    pub fn codes(&self) -> &[String] {
        match self {
            Self::Read { codes, .. } => codes,
            _ => &[],
        }
    }
}

/// `codes` remains the active set for legacy readers; `captured_at` is UTC Unix seconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DtcReport {
    #[serde(default)]
    pub stored: StoredScan,
    pub id: String,
    pub captured_at: i64,
    pub ecu_id: String,
    pub mileage_mi: Option<u64>,
    pub source: DtcSource,
    pub codes: Vec<String>,
    #[serde(default)]
    pub descriptions: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DtcSource {
    SsmActive,
    Mock,
}

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Held while a tune or log list is read, changed and written back: the
/// window and the tool threads both do that.
static LISTS: Mutex<()> = Mutex::new(());

/// File types that count as a ROM image in `roms/`.
const ROM_TYPES: [&str; 4] = ["bin", "hex", "smw", "sgen"];

fn is_rom_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| ROM_TYPES.iter().any(|t| e.eq_ignore_ascii_case(t)))
}

/// The name a ROM file has in the list until the user gives it another.
fn file_label(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or(path.as_os_str());
    stem.to_string_lossy().into_owned()
}

/// Where a file came from, if it has exactly a name that the app gives:
/// `<ecu id>-<date>-<time>.ecu-flash.bin` for a read, `….tuned-<n>.bin` for a
/// tuning revision. Any other name proves nothing.
fn origin_of(name: &str) -> &'static str {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(stem) = name.strip_suffix(".ecu-flash.bin") {
        let parts: Vec<_> = stem.split('-').collect();
        if let [ecu, date, time] = parts[..]
            && ecu.bytes().all(|b| b.is_ascii_hexdigit())
            && (date.len(), time.len()) == (8, 6)
            && digits(date)
            && digits(time)
        {
            return "read";
        }
    } else if let Some((_, n)) = name
        .strip_suffix(".bin")
        .and_then(|stem| stem.rsplit_once(".tuned-"))
        && digits(n)
    {
        return "save";
    }
    "file"
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// short unique-ish id: time-seeded counter (no external rand dep).
fn new_id() -> String {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0x5d3b);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:08x}{:03x}",
        (seed ^ (seq.wrapping_mul(0x9e37_79b9))) & 0xffff_ffff,
        seq & 0xfff
    )
}

/// filesystem-safe slug from make/model (max 24 chars).
fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut dash = true;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let s = out.trim_matches('-').to_string();
    if s.len() > 24 {
        s[..24].trim_end_matches('-').to_string()
    } else {
        s
    }
}

/// Whether `name` is one plain file or folder name, with no path around it.
fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(only)) if only == name)
        && parts.next().is_none()
}

fn entry_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

fn sha256_of(path: &Path) -> Result<(String, u64)> {
    Ok(crate::sha256_reader(fs::File::open(path)?)?)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(|e| Error::Parse(format!("{}: {e}", path.display())))
}

/// A vehicle's tune or log list. Missing means empty, but a damaged list is
/// an error: saving over it would lose every name and note in it.
fn read_list<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    if path.try_exists()? {
        read_json(path)
    } else {
        Ok(Vec::new())
    }
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    Ok(crate::fsutil::write_json_atomic(path, v)?)
}

/// Read a list, change it and write it back.
fn edit_list<R, T>(path: &Path, change: impl FnOnce(&mut Vec<R>) -> Result<T>) -> Result<T>
where
    R: Clone + PartialEq + Serialize + serde::de::DeserializeOwned,
{
    let _guard = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut all = read_list(path)?;
    let before = all.clone();
    let out = change(&mut all)?;
    if all != before {
        write_json(path, &all)?;
    }
    Ok(out)
}

/// Delete a record and its file, or neither. `take` removes the record from
/// the list and names its file. The file is set aside first: one that another
/// program holds open keeps its record, and a list that cannot be written
/// gets the file back.
fn delete_listed<R>(
    list: &Path,
    take: impl FnOnce(&mut Vec<R>) -> Result<Option<PathBuf>>,
) -> Result<()>
where
    R: Clone + PartialEq + Serialize + serde::de::DeserializeOwned,
{
    let mut moved = None;
    let listed = edit_list(list, |all| {
        if let Some(file) = take(all)? {
            // Windows renames such a file but does not delete it.
            if fs::metadata(&file).is_ok_and(|m| m.permissions().readonly()) {
                let file = file.display();
                return Err(Error::Config(format!("{file} is read-only")));
            }
            let aside = file.with_file_name(format!(".{}.deleted", new_id()));
            match fs::rename(&file, &aside) {
                Ok(()) => moved = Some((file, aside)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    });
    if let Some((file, aside)) = moved {
        match &listed {
            Ok(()) => fs::remove_file(aside)?,
            Err(_) => fs::rename(aside, file)?,
        }
    }
    listed
}

/// Remove the copy made for a record that could not be listed.
fn discard_unlisted<T>(listed: Result<T>, copy: Option<PathBuf>) -> Result<T> {
    if listed.is_err()
        && let Some(copy) = copy
    {
        let _ = fs::remove_file(copy);
    }
    listed
}

/// copy src into the store and hash it; returns (stored name relative to
/// `dir`, sha256, size). The stored name is `<id><ext-of-src>`.
fn stage_copy(dir: &Path, id: &str, src: &Path) -> Result<(String, String, u64)> {
    fs::create_dir_all(dir)?;
    let ext = src
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let name = format!("{id}{ext}");
    let dst = dir.join(&name);
    let copied = fs::copy(src, &dst).map_err(Error::from);
    match copied.and_then(|_| sha256_of(&dst)) {
        Ok((sha, size)) => Ok((name, sha, size)),
        Err(e) => {
            let _ = fs::remove_file(&dst);
            Err(e)
        }
    }
}

/// A record for the file `name` in `dir`, which is a vehicle's `roms/`.
fn record_of(dir: &Path, name: &str) -> Result<TuneRev> {
    let path = dir.join(name);
    let (sha256, size) = sha256_of(&path)?;
    let written = fs::metadata(&path).and_then(|m| m.modified()).ok();
    let written = written.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    Ok(TuneRev {
        id: new_id(),
        label: file_label(&path),
        notes: String::new(),
        file: format!("roms/{name}"),
        sha256,
        size,
        created: written.map_or_else(now_epoch, |d| d.as_secs() as i64),
        origin: origin_of(name).into(),
        rom_id: String::new(),
        source_path: path.display().to_string(),
    })
}

/// Whether `rev` is the file `name` in `roms/`. File names ignore case on
/// Windows.
fn is_file(rev: &TuneRev, name: &str) -> bool {
    rev.file
        .strip_prefix("roms/")
        .is_some_and(|f| f.eq_ignore_ascii_case(name))
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    /// RLIVETUNER_MANAGER_ROOT override, else the configured root, else
    /// %USERPROFILE%\Documents\RLiveTuner\Manager (HOME on posix). Tests
    /// have their own.
    pub fn default_root() -> PathBuf {
        if let Ok(r) = std::env::var("RLIVETUNER_MANAGER_ROOT")
            && !r.is_empty()
        {
            return PathBuf::from(r);
        }
        let home = crate::fsutil::test_data_dir()
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Documents").join("RLiveTuner").join("Manager")
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("vehicles"))?;
        Ok(Self { root })
    }

    /// Open an existing archive without creating a store on disk.
    pub fn open_existing(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if !root.join("vehicles").is_dir() {
            return Err(Error::Config("no vehicle archive at the store path".into()));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// sha256 + size of any file (used to spot revisions already filed)
    pub fn hash_file(path: &Path) -> Result<(String, u64)> {
        sha256_of(path)
    }

    fn vdir(&self, vid: &str) -> PathBuf {
        self.root.join("vehicles").join(vid)
    }

    // ---------------- vehicles ----------------

    pub fn list_vehicles(&self) -> Vec<Vehicle> {
        let dir = self.vdir("");
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                out.extend(self.get_vehicle(&e.file_name().to_string_lossy()));
            }
        }
        out.sort_by(|a, b| {
            (a.year.as_str(), a.make.as_str(), a.model.as_str()).cmp(&(
                b.year.as_str(),
                b.make.as_str(),
                b.model.as_str(),
            ))
        });
        out
    }

    pub fn get_vehicle(&self, vid: &str) -> Option<Vehicle> {
        if !is_plain_name(vid) {
            return None;
        }
        let mut v = read_json::<Vehicle>(&self.vdir(vid).join("vehicle.json")).ok()?;
        // A copied folder still holds the id of the vehicle it was copied
        // from. The folder says which one this is.
        if !v.id.eq_ignore_ascii_case(vid) {
            v.id = vid.into();
        }
        Some(v)
    }

    pub fn saved_vehicle(&self, vid: &str) -> Result<Vehicle> {
        self.get_vehicle(vid)
            .filter(|v| v.id == vid)
            .ok_or_else(|| Error::Config("unknown vehicle".into()))
    }

    fn marker_trigger_file(&self, vid: &str) -> Result<PathBuf> {
        self.saved_vehicle(vid)?;
        Ok(self.vdir(vid).join("marker-trigger.json"))
    }

    pub fn dtc_reports(&self, vid: &str) -> Result<Vec<DtcReport>> {
        Ok(self.read_dtc_reports(vid)?.0)
    }

    /// Reports, newest first, and the names of report files that are damaged.
    pub fn read_dtc_reports(&self, vid: &str) -> Result<(Vec<DtcReport>, Vec<String>)> {
        self.saved_vehicle(vid)?;
        let dir = self.vdir(vid).join("dtc-reports");
        let mut reports: Vec<DtcReport> = Vec::new();
        let mut damaged = Vec::new();
        if dir.try_exists()? {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    match read_json(&path) {
                        Ok(report) => reports.push(report),
                        Err(_) => damaged.push(entry_name(&path)),
                    }
                }
            }
        }
        reports.sort_by(|a, b| (b.captured_at, &b.id).cmp(&(a.captured_at, &a.id)));
        damaged.sort();
        Ok((reports, damaged))
    }

    pub fn delete_dtc_report(&self, vid: &str, id: &str) -> Result<()> {
        // Only an id that the history lists can name a file.
        if !self.dtc_reports(vid)?.iter().any(|r| r.id == id) {
            return Err(Error::Config("report not found".into()));
        }
        let name = format!("{id}.json");
        if !is_plain_name(&name) {
            return Err(Error::Config("invalid report id".into()));
        }
        Ok(fs::remove_file(
            self.vdir(vid).join("dtc-reports").join(name),
        )?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn file_dtc_report(
        &self,
        vid: &str,
        ecu_id: &str,
        mileage_mi: Option<u64>,
        source: DtcSource,
        codes: Vec<String>,
        stored: StoredScan,
        descriptions: BTreeMap<String, String>,
    ) -> Result<DtcReport> {
        let vehicle = self.saved_vehicle(vid)?;
        if ecu_id.is_empty() || !vehicle.ecu_id.eq_ignore_ascii_case(ecu_id) {
            return Err(Error::Config(
                "identified ECU does not match the saved vehicle".into(),
            ));
        }
        let dir = self.vdir(vid).join("dtc-reports");
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let report = loop {
            let id = new_id();
            if !dir.join(format!("{id}.json")).try_exists()? {
                break DtcReport {
                    id,
                    captured_at: now_epoch(),
                    ecu_id: ecu_id.into(),
                    mileage_mi,
                    source,
                    codes,
                    stored,
                    descriptions,
                };
            }
        };
        write_json(&dir.join(format!("{}.json", report.id)), &report)?;
        Ok(report)
    }

    pub fn marker_trigger(&self, vid: &str) -> Result<crate::marker::MarkerTrigger> {
        let path = self.marker_trigger_file(vid)?;
        if path.try_exists()? {
            read_json(&path)
        } else {
            Ok(Default::default())
        }
    }

    pub fn save_marker_trigger(
        &self,
        vid: &str,
        trigger: &crate::marker::MarkerTrigger,
    ) -> Result<()> {
        write_json(&self.marker_trigger_file(vid)?, trigger)
    }

    pub fn create_vehicle(&self, make: &str, model: &str, year: &str) -> Result<Vehicle> {
        let mut base = slug(&format!("{year}-{make}-{model}"));
        if base.is_empty() {
            base = "vehicle".into();
        }
        // id collision (same slug + same nanosecond seed) gets a fresh
        // roll rather than merging into an existing vehicle's dir
        let id = loop {
            let cand = format!("{base}-{}", &new_id()[..8]);
            if !self.vdir(&cand).exists() {
                break cand;
            }
        };
        let v = Vehicle {
            id,
            make: make.trim().to_string(),
            model: model.trim().to_string(),
            year: year.trim().to_string(),
            owner: String::new(),
            rom_id: String::new(),
            ecu_id: String::new(),
            vin: String::new(),
            mileage: String::new(),
            mods: Vec::new(),
            notes: String::new(),
            created: now_epoch(),
            updated: now_epoch(),
        };
        let dir = self.vdir(&v.id);
        fs::create_dir_all(dir.join("roms"))?;
        fs::create_dir_all(dir.join("logs"))?;
        write_json(&dir.join("vehicle.json"), &v)?;
        Ok(v)
    }

    /// persists caller's edits (bumps `updated`)
    pub fn update_vehicle(&self, mut v: Vehicle) -> Result<Vehicle> {
        v.updated = now_epoch();
        write_json(&self.vdir(&v.id).join("vehicle.json"), &v)?;
        Ok(v)
    }

    pub fn delete_vehicle(&self, vid: &str) -> Result<()> {
        if !is_plain_name(vid) {
            return Err(Error::Config("unknown vehicle".into()));
        }
        let dir = self.vdir(vid);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }

    // ---------------- tunes (ROM revisions) ----------------

    fn tune_file(&self, vid: &str) -> PathBuf {
        self.vdir(vid).join("tunes.json")
    }

    pub fn list_tunes(&self, vid: &str) -> Result<Vec<TuneRev>> {
        read_list(&self.tune_file(vid))
    }

    /// `add_tune`, but the first identified ROM of a vehicle without a ROM ID
    /// gives it its own. Also returns whether it did.
    pub fn add_first_tune(
        &self,
        vid: &str,
        src: &Path,
        label: &str,
        origin: &str,
        rom_id: &str,
    ) -> Result<(TuneRev, bool)> {
        let adopted = self.adopt_rom_id(vid, rom_id)?;
        let filed = self.add_tune(vid, src, label, "", origin, rom_id);
        if filed.is_err() && adopted {
            // no ROM, no ID
            let mut vehicle = self.saved_vehicle(vid)?;
            vehicle.rom_id.clear();
            self.update_vehicle(vehicle)?;
        }
        filed.map(|rev| (rev, adopted))
    }

    /// Give a vehicle that has no ROM ID this one. True if it was taken.
    fn adopt_rom_id(&self, vid: &str, rom_id: &str) -> Result<bool> {
        let rom_id = rom_id.trim();
        let mut vehicle = self.saved_vehicle(vid)?;
        if rom_id.is_empty() || !vehicle.rom_id.trim().is_empty() {
            return Ok(false);
        }
        vehicle.rom_id = rom_id.to_ascii_uppercase();
        self.update_vehicle(vehicle)?;
        Ok(true)
    }

    /// copies src under <vehicle>/roms/ and records it. `rom_id` is the
    /// calibration id the file identifies as (caller resolves it via
    /// defs); filing is refused unless it matches the vehicle's known
    /// ROM ID — an unvalidated ROM never enters the vehicle dir.
    pub fn add_tune(
        &self,
        vid: &str,
        src: &Path,
        label: &str,
        notes: &str,
        origin: &str,
        rom_id: &str,
    ) -> Result<TuneRev> {
        let v = self
            .get_vehicle(vid)
            .ok_or_else(|| Error::Config(format!("unknown vehicle {vid}")))?;
        let rom_id = rom_id.trim();
        if v.rom_id.trim().is_empty() {
            return Err(Error::Config(
                "vehicle ROM ID not identified yet — connect to the vehicle or set the ROM ID on the vehicle page before filing ROMs".into(),
            ));
        }
        if rom_id.is_empty() {
            return Err(Error::Config(
                "ROM image identifies as no known calibration (no defs block matches its internal id)".into(),
            ));
        }
        if !rom_id.eq_ignore_ascii_case(v.rom_id.trim()) {
            return Err(Error::Config(format!(
                "ROM ID mismatch: file identifies as {rom_id}, this vehicle is {}",
                v.rom_id
            )));
        }
        if let Some(name) = self.rom_name(vid, src) {
            return self.identify_listed(vid, &name, label, notes, origin, rom_id);
        }
        let mut copy = None;
        let filed = self.edit_tunes(vid, |all| {
            let id = new_id();
            let dir = self.vdir(vid).join("roms");
            let (name, sha, size) = stage_copy(&dir, &id, src)?;
            copy = Some(dir.join(&name));
            let rev = TuneRev {
                id,
                label: label.trim().to_string(),
                notes: notes.trim().to_string(),
                file: format!("roms/{name}"),
                sha256: sha,
                size,
                created: now_epoch(),
                origin: origin.to_string(),
                rom_id: rom_id.to_string(),
                source_path: src.display().to_string(),
            };
            all.push(rev.clone());
            Ok(rev)
        });
        discard_unlisted(filed, copy)
    }

    /// Read, change and write back a vehicle's tune list.
    fn edit_tunes<T>(
        &self,
        vid: &str,
        change: impl FnOnce(&mut Vec<TuneRev>) -> Result<T>,
    ) -> Result<T> {
        edit_list(&self.tune_file(vid), change)
    }

    /// The file a record names, which must lie directly in the vehicle's
    /// `folder`. The lists can be edited by hand, so a delete checks.
    fn listed_file(&self, vid: &str, folder: &str, file: &str) -> Result<PathBuf> {
        file.strip_prefix(folder)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|name| is_plain_name(name))
            .map(|name| self.vdir(vid).join(folder).join(name))
            .ok_or_else(|| {
                Error::Config(format!(
                    "the list names a file outside the vehicle's {folder} folder: {file}"
                ))
            })
    }

    /// Whether the record's file is still there with the bytes it records.
    fn is_current(&self, vid: &str, rev: &TuneRev) -> bool {
        sha256_of(&self.tune_path(vid, rev)).is_ok_and(|(sha, _)| sha == rev.sha256)
    }

    /// The name of `path` if it lies in the vehicle's `roms/`.
    pub fn rom_name(&self, vid: &str, path: &Path) -> Option<String> {
        let (owner, name) = self.stored_rom(path)?;
        (owner == vid).then_some(name)
    }

    /// The vehicle and name of a file that lies in some vehicle's `roms/`.
    fn stored_rom(&self, path: &Path) -> Option<(String, String)> {
        let path = std::path::absolute(path).ok()?;
        let dir = fs::canonicalize(path.parent()?).ok()?;
        let vehicles = fs::canonicalize(self.vdir("")).ok()?;
        let inside = dir.strip_prefix(vehicles).ok()?;
        let vid = inside.parent()?.to_str()?;
        let own = inside.ends_with("roms") && Path::new(vid).components().count() == 1;
        own.then(|| (vid.to_owned(), entry_name(&path)))
    }

    /// True for any file inside a vehicle's folder.
    pub fn holds(&self, path: &Path) -> bool {
        let dir = std::path::absolute(path)
            .ok()
            .and_then(|p| fs::canonicalize(p.parent()?).ok());
        dir.zip(fs::canonicalize(self.vdir("")).ok())
            .is_some_and(|(dir, vehicles)| dir.starts_with(vehicles))
    }

    /// Give every ROM image in `roms/` that has no record one, so it is
    /// listed and can carry notes. Existing records and the files themselves
    /// are never changed.
    pub fn index_tunes(&self, vid: &str) -> Result<()> {
        let dir = self.vdir(vid).join("roms");
        if !dir.try_exists()? {
            return Ok(());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_rom_name(&name) && entry.file_type()?.is_file() {
                names.push(name);
            }
        }
        let unlisted = |all: &[TuneRev], name: &str| !all.iter().any(|t| is_file(t, name));
        let listed = self.list_tunes(vid)?;
        names.retain(|name| unlisted(&listed, name));
        if names.is_empty() {
            return Ok(());
        }
        names.sort();
        self.edit_tunes(vid, |all| {
            for name in names {
                // A file that cannot be read now gets its record next time.
                if unlisted(all, &name) {
                    all.extend(record_of(&dir, &name));
                }
            }
            Ok(())
        })
    }

    /// Record what the definitions say about an image that already lies in
    /// `roms/`. A name or note the user gave it is kept. If the file was
    /// replaced since, the record describes the new one.
    fn identify_listed(
        &self,
        vid: &str,
        name: &str,
        label: &str,
        notes: &str,
        origin: &str,
        rom_id: &str,
    ) -> Result<TuneRev> {
        self.index_tunes(vid)?;
        self.edit_tunes(vid, |all| {
            let path = self.vdir(vid).join("roms").join(name);
            let (sha256, size) = sha256_of(&path)?;
            let rev = all
                .iter_mut()
                .find(|t| is_file(t, name))
                .ok_or_else(|| Error::Config(format!("cannot read {name}")))?;
            if rev.label == file_label(Path::new(name)) && !label.trim().is_empty() {
                rev.label = label.trim().into();
            }
            if rev.notes.is_empty() {
                rev.notes = notes.trim().into();
            }
            if rev.sha256 != sha256 {
                (rev.sha256, rev.size, rev.origin) = (sha256, size, origin.into());
                rev.source_path = path.display().to_string();
            }
            rev.rom_id = rom_id.into();
            Ok(rev.clone())
        })
    }

    /// The app wrote `path`. If it lies in a vehicle's `roms/`, list it there,
    /// whatever its file type, or bring its record up to date. False for any
    /// other file.
    pub fn rom_written(&self, path: &Path, origin: &str, rom_id: &str) -> Result<bool> {
        let Some((vid, name)) = self.stored_rom(path) else {
            return Ok(false);
        };
        self.index_tunes(&vid)?;
        self.edit_tunes(&vid, |all| {
            let mut now = record_of(&self.vdir(&vid).join("roms"), &name)?;
            now.origin = origin.into();
            now.rom_id = rom_id.into();
            match all.iter_mut().find(|t| is_file(t, &name)) {
                Some(rev) => {
                    // An id proven for the same bytes still holds.
                    if !rom_id.is_empty() || rev.sha256 != now.sha256 {
                        rev.rom_id = now.rom_id;
                    }
                    (rev.sha256, rev.size, rev.origin) = (now.sha256, now.size, now.origin);
                }
                None => all.push(now),
            }
            Ok(true)
        })
    }

    /// Keep the image written to this vehicle's ECU, unless the same bytes
    /// are here already. Returns the new record.
    pub fn keep_flashed(&self, vid: &str, src: &Path, image: &[u8]) -> Result<Option<TuneRev>> {
        self.saved_vehicle(vid)?;
        self.index_tunes(vid)?;
        let sha256 = crate::sha256_hex(image);
        let mut copy = None;
        let kept = self.edit_tunes(vid, |all| {
            if all
                .iter()
                .any(|t| t.sha256 == sha256 && self.is_current(vid, t))
            {
                return Ok(None);
            }
            let id = new_id();
            let file = format!("roms/{id}.bin");
            fs::create_dir_all(self.vdir(vid).join("roms"))?;
            let path = copy.insert(self.vdir(vid).join(&file));
            fs::write(path, image)?;
            let rev = TuneRev {
                id,
                label: file_label(src),
                notes: String::new(),
                file,
                sha256,
                size: image.len() as u64,
                created: now_epoch(),
                origin: "flash".into(),
                rom_id: String::new(),
                source_path: src.display().to_string(),
            };
            all.push(rev.clone());
            Ok(Some(rev))
        });
        discard_unlisted(kept, copy)
    }

    /// persists caller's label/notes edits
    pub fn update_tune(&self, vid: &str, rev: TuneRev) -> Result<()> {
        self.edit_tunes(vid, |all| {
            let slot = all
                .iter_mut()
                .find(|t| t.id == rev.id)
                .ok_or_else(|| Error::Config(format!("unknown tune rev in {vid}")))?;
            slot.label = rev.label;
            slot.notes = rev.notes;
            Ok(())
        })
    }

    pub fn delete_tune(&self, vid: &str, rev_id: &str) -> Result<()> {
        delete_listed(&self.tune_file(vid), |all: &mut Vec<TuneRev>| {
            let Some(index) = all.iter().position(|item| item.id == rev_id) else {
                return Ok(None);
            };
            let file = self.listed_file(vid, "roms", &all[index].file)?;
            all.remove(index);
            Ok(Some(file))
        })
    }

    pub fn tune_path(&self, vid: &str, rev: &TuneRev) -> PathBuf {
        self.vdir(vid).join(&rev.file)
    }

    /// rev whose stored copy has the hash `sha` now, if any
    pub fn find_tune_by_sha(&self, vid: &str, sha: &str) -> Option<TuneRev> {
        let tunes = self.list_tunes(vid).ok()?;
        tunes
            .into_iter()
            .find(|t| t.sha256 == sha && self.is_current(vid, t))
    }

    // ---------------- logs ----------------

    fn log_file(&self, vid: &str) -> PathBuf {
        self.vdir(vid).join("logs.json")
    }

    pub fn list_logs(&self, vid: &str) -> Result<Vec<LogEntry>> {
        read_list(&self.log_file(vid))
    }

    /// files a log under the vehicle. `ecu_id` is the ECU identified on
    /// the bus at filing time; logs enter the vehicle dir only when it
    /// matches the vehicle's identified ECU (SPEC.md §8.1).
    pub fn add_log(&self, vid: &str, src: &Path, note: &str, ecu_id: &str) -> Result<LogEntry> {
        let v = self
            .get_vehicle(vid)
            .ok_or_else(|| Error::Config(format!("unknown vehicle {vid}")))?;
        let ecu_id = ecu_id.trim();
        if v.ecu_id.trim().is_empty() {
            return Err(Error::Config(
                "vehicle ECU ID not identified yet — connect to the vehicle before filing logs"
                    .into(),
            ));
        }
        if ecu_id.is_empty() {
            return Err(Error::Config(
                "no ECU identified on the bus — connect before filing logs".into(),
            ));
        }
        if ecu_id != v.ecu_id {
            return Err(Error::Config(format!(
                "connected ECU {ecu_id} does not match this vehicle ({})",
                v.ecu_id
            )));
        }
        let id = new_id();
        let dir = self.vdir(vid).join("logs");
        let (name, sha, size) = stage_copy(&dir, &id, src)?;
        let copy = Some(dir.join(&name));
        let e = LogEntry {
            id,
            note: note.trim().to_string(),
            file: format!("logs/{name}"),
            sha256: sha,
            size,
            created: now_epoch(),
            source_path: src.display().to_string(),
            ecu_id: ecu_id.to_string(),
        };
        let filed = edit_list(&self.log_file(vid), |all| {
            all.push(e.clone());
            Ok(e)
        });
        discard_unlisted(filed, copy)
    }

    /// persists caller's note edit
    pub fn update_log(&self, vid: &str, entry: LogEntry) -> Result<()> {
        edit_list(&self.log_file(vid), |all: &mut Vec<LogEntry>| {
            let slot = all
                .iter_mut()
                .find(|l| l.id == entry.id)
                .ok_or_else(|| Error::Config(format!("unknown log in {vid}")))?;
            slot.note = entry.note;
            Ok(())
        })
    }

    pub fn delete_log(&self, vid: &str, log_id: &str) -> Result<()> {
        delete_listed(&self.log_file(vid), |all: &mut Vec<LogEntry>| {
            let Some(index) = all.iter().position(|item| item.id == log_id) else {
                return Ok(None);
            };
            let file = self.listed_file(vid, "logs", &all[index].file)?;
            all.remove(index);
            Ok(Some(file))
        })
    }

    pub fn log_path(&self, vid: &str, entry: &LogEntry) -> PathBuf {
        self.vdir(vid).join(&entry.file)
    }

    // ---- logging profiles: named param selections (Logger tab / AI) ----

    fn profile_path(&self, name: &str) -> PathBuf {
        let slug: String = name
            .trim()
            .chars()
            .map(|c| {
                if c.is_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let slug = slug.trim_matches('_').to_string();
        self.root.join("profiles").join(format!(
            "{}.json",
            if slug.is_empty() { "profile" } else { &slug }
        ))
    }

    pub fn list_profiles(&self) -> Vec<LogProfile> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.root.join("profiles")) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) == Some("json")
                    && let Ok(txt) = fs::read_to_string(e.path())
                    && let Ok(pr) = serde_json::from_str::<LogProfile>(&txt)
                {
                    out.push(pr);
                }
            }
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    pub fn get_profile(&self, name: &str) -> Option<LogProfile> {
        fs::read_to_string(self.profile_path(name))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
    }

    /// Refuse a name whose file belongs to a differently named profile:
    /// names that differ only in punctuation share one.
    fn own_profile(&self, name: &str) -> Result<()> {
        match self.get_profile(name) {
            Some(old) if !old.name.eq_ignore_ascii_case(name.trim()) => {
                Err(Error::Config(format!(
                    "the name is too similar to the saved profile '{}'",
                    old.name
                )))
            }
            _ => Ok(()),
        }
    }

    /// create or overwrite — the name is the profile's identity
    pub fn save_profile(&self, mut pr: LogProfile) -> Result<LogProfile> {
        pr.name = pr.name.trim().to_string();
        if pr.name.is_empty() {
            return Err(Error::Config("profile name is empty".into()));
        }
        self.own_profile(&pr.name)?;
        pr.params.retain(|n| !n.trim().is_empty());
        pr.params.sort();
        pr.params.dedup();
        if pr.created == 0 {
            pr.created = now_epoch();
        }
        let path = self.profile_path(&pr.name);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        write_json(&path, &pr)?;
        Ok(pr)
    }

    pub fn delete_profile(&self, name: &str) -> Result<()> {
        self.own_profile(name)?;
        fs::remove_file(self.profile_path(name))
            .map_err(|_| Error::Config(format!("no profile named {name}")))
    }
}
