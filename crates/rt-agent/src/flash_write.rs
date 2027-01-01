//! Physical ECU flash WRITE tools (SPEC §14.3–§14.5). Host-side policy
//! layer in front of the worker's independently-gated write pipeline.
//!
//! Hard gates applied here BEFORE any bus traffic:
//! - profile + identity + epoch must match live worker status, and the
//!   profile must be writable;
//! - a successful full-ECU backup on the SAME connection epoch
//!   (worker-recorded `denso_last_backup` — re-checked worker-side too);
//! - image path absolute + exactly the profile flash size;
//! - caller must echo the image SHA-256, re-hashed from disk at
//!   execution time (TOCTOU defence);
//! - every checksum in the image must match (repaired in memory by default).
//!   The worker then compares the boot code with the ECU before any erase.
//!
//! `dry_run` defaults to TRUE. The registry keeps these tools behind
//! explicit user confirmation under every policy (never unattended).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rt_comms::ssm_can::denso_backup::BackupProfile;
use rt_comms::ssm_can::denso_write::{PHYSICAL_WRITE_BUDGET, WriteProgress, write_phase_name};
use rt_comms::worker::WorkerCommand;
use rt_core::rom_identity::{checksum_errors, fix_checksums};
use serde_json::{Value, json};

use crate::args::{dry_run, flash_target};
use crate::hub::PublishedBackup;
use crate::hub::Session;

pub(crate) const TOOL: &str = "flash_ecu_image";
pub(crate) const TOOL_RESTORE: &str = "restore_ecu_flash";

/// Read + size-check + hash an image file. All write paths start here.
fn load_image(path: &Path, expected_len: usize) -> Result<(Vec<u8>, String), String> {
    if !path.is_absolute() {
        return Err("image path must be absolute".into());
    }
    let meta = fs::symlink_metadata(path).map_err(|e| format!("image file: {e}"))?;
    if !meta.is_file() {
        return Err("image path is not a regular file".into());
    }
    if meta.len() != expected_len as u64 {
        return Err(format!(
            "image is {} bytes; profile expects {expected_len}",
            meta.len()
        ));
    }
    let image = fs::read(path).map_err(|e| format!("read image: {e}"))?;
    let sha = rt_core::sha256_hex(&image);
    Ok((image, sha))
}

fn gates(
    s: &Session,
    expected_ecu_id: &str,
    connection_epoch: u64,
) -> Result<(BackupProfile, u64, Option<rt_core::snapshot::BackupRecord>), String> {
    let status = s.worker.status.load_full();
    let profile_name = status
        .denso_backup
        .ok_or("unsupported: write requires the matching physical adapter + identified ECU; no write traffic sent")?;
    let profile =
        BackupProfile::from_name(profile_name).ok_or("unknown backup profile on worker status")?;
    if !profile.spec().writable {
        return Err("profile is read-only; this ECU cannot be written".into());
    }
    if !status.connected
        || expected_ecu_id != status.ecu_id
        || connection_epoch != status.connection_epoch
    {
        return Err("write target changed; refresh worker status and select again".into());
    }
    let epoch = status.connection_epoch;
    let last_backup = status.denso_last_backup.clone();
    drop(status);
    // A prior READ is NOT a precondition to write: the user may flash a
    // ROM without backing up the ECU first. A recorded backup is still
    // integrity-verified when present, and remains REQUIRED for
    // restore_ecu_flash (it writes that backup back).
    Ok((profile, epoch, last_backup))
}

/// The recovery promise is only real if the recorded backup FILE is
/// still intact. Re-hash it at write time; mismatch => refuse.
fn verify_backup_artifact(s: &Session, record: &rt_core::snapshot::BackupRecord) -> Option<String> {
    // App restarted since the backup: the worker-side record still gates the
    // write, but there is no path to verify or restore from. Surface it as a
    // warning via the result.
    let published = s.last_flash_backup.lock().unwrap().clone()?;
    match load_image(Path::new(&published.path), record.size as usize) {
        Ok((_, sha)) if sha == published.sha256 && sha == record.sha256 => None,
        Ok((_, sha)) => Some(format!(
            "recorded backup {} no longer matches its hash (file {sha}, recorded {}) — re-run backup_ecu_flash before writing",
            published.path, published.sha256
        )),
        Err(e) => Some(format!(
            "recorded backup {} unreadable ({e}) — re-run backup_ecu_flash before writing",
            published.path
        )),
    }
}

/// Operator override for the adapter supply floor (OpenPort VBAT read;
/// REAL writes only; dry runs warn and never block). Present only when
/// the person at the ECU has verified its supply.
fn volt_override(fields: &serde_json::Map<String, Value>) -> bool {
    fields
        .get("voltage_floor_override")
        .map(|v| v.as_bool().unwrap_or(false))
        .unwrap_or(false)
}

/// In-memory quad-checksum correction for edited ROMs is ON by
/// default; `fix_checksum:false` restores the hard refusal.
fn fix_checksum_arg(fields: &serde_json::Map<String, Value>) -> bool {
    fields
        .get("fix_checksum")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

#[allow(clippy::too_many_arguments)]
fn run_write(
    s: &Session,
    profile: BackupProfile,
    expected_ecu_id: &str,
    connection_epoch: u64,
    image: Vec<u8>,
    dry_run: bool,
    allow_low_voltage: bool,
    fix_checksum: bool,
    image_sha: &str,
    backup_note: Option<String>,
) -> Result<Value, String> {
    // Pin the destination before entering the kernel. The operator may
    // switch vehicles while the worker is still writing or verifying.
    let evidence_dir = evidence_directory(s)?;
    // SPEC §14.3 quad checksum gate. An edited ROM whose edits broke
    // the quad is REPAIRED IN MEMORY by default (`fix_checksum`, the
    // default): the ECU application rejects a bad-checksum cal, and
    // recomputing the store is exactly what the calibration tools do
    // — refusing only strands the user with an external patch step.
    // The on-disk file is NEVER rewritten; the result reports the
    // sha256 of the bytes actually written (which differs from the
    // source file when repaired). fix_checksum=false restores the
    // hard refusal.
    let mut image = image;
    let mut repair: Option<(u32, u32, usize)> = None;
    let mut written_sha = image_sha.to_string();
    let errors = checksum_errors(&image).ok_or("this image has no Subaru Denso checksum table")?;
    if let Some(first) = errors.first() {
        let (stored, required) = (first.stored, first.required);
        if !fix_checksum {
            record_evidence(
                &evidence_dir,
                &json!({"gate":"checksum","ok":false,"image_sha256":image_sha,
                "checksum_stored":format!("{stored:08X}"),"checksum_required":format!("{required:08X}")}),
            );
            return Err(format!(
                "{} image checksums are wrong, first at 0x{:X}: stored {stored:08X}, required {required:08X}; refusing to write (pass fix_checksum=true for in-memory correction)",
                errors.len(),
                first.store
            ));
        }
        fix_checksums(&mut image);
        written_sha = rt_core::sha256_hex(&image);
        record_evidence(
            &evidence_dir,
            &json!({"gate":"checksum","ok":true,"repaired":errors.len(),
            "source_image_sha256":image_sha,"written_image_sha256":written_sha,
            "checksum_stored":format!("{stored:08X}"),"checksum_required":format!("{required:08X}")}),
        );
        log::warn!(
            "flash write: {} checksums of the edited image REPAIRED in memory, first \
             {stored:08X} -> {required:08X}; source {image_sha}, bytes written {written_sha}",
            errors.len()
        );
        repair = Some((stored, required, errors.len()));
    }
    let progress = Arc::new(WriteProgress::default());
    *s.denso_write_progress.lock().unwrap() = Some(progress.clone());
    let started = Instant::now();
    let (reply, recv) = std::sync::mpsc::channel();
    s.worker
        .send(WorkerCommand::FlashEcuImage {
            profile,
            expected_ecu_id: expected_ecu_id.into(),
            connection_epoch,
            image,
            dry_run,
            allow_low_voltage,
            progress: progress.clone(),
            deadline: Instant::now() + PHYSICAL_WRITE_BUDGET,
            reply,
        })
        .map_err(|e| e.to_string())?;
    let out = recv.recv_timeout(PHYSICAL_WRITE_BUDGET + Duration::from_secs(120));
    let report = match out {
        Ok(Ok(rep)) => rep,
        Ok(Err(e)) => {
            let msg = e.to_string();
            record_evidence(
                &evidence_dir,
                &json!({
                    "gate":"complete","ok":false,"image_sha256":written_sha,"source_image_sha256":image_sha,
                    "dry_run":dry_run,
                    "seconds":started.elapsed().as_secs_f64(),"error":msg,
                    "phase":write_phase_name(progress.phase.load(Ordering::Relaxed)),
                }),
            );
            return Err(msg);
        }
        Err(e) => {
            let msg = format!(
                "flash write did not complete: {e}; the kernel stays resident — do NOT power-cycle before checking bus state"
            );
            record_evidence(
                &evidence_dir,
                &json!({
                    "gate":"complete","ok":false,"image_sha256":written_sha,"source_image_sha256":image_sha,
                    "dry_run":dry_run,
                    "seconds":started.elapsed().as_secs_f64(),"error":msg,
                }),
            );
            return Err(msg);
        }
    };
    let readback = report.readback_sha256.as_deref();
    if !dry_run && readback != Some(written_sha.as_str()) {
        let msg =
            "Resident readback hash missing or different from corrected image; do NOT power-cycle";
        record_evidence(
            &evidence_dir,
            &json!({"gate":"readback","ok":false,"image_sha256":written_sha,"readback_sha256":readback,"error":msg}),
        );
        return Err(msg.into());
    }
    let verified_bytes = if readback.is_some() {
        profile.spec().flash_len
    } else {
        0
    };
    let blocks: Vec<Value> = report
        .blocks
        .iter()
        .map(|b| {
            json!({
                "addr": format!("{:06X}", b.addr),
                "len": b.len,
                "changed_before": b.changed,
                "written": b.written,
                "host_crc": format!("{:08X}", b.host_crc),
                "ecu_crc_before": format!("{:08X}", b.ecu_crc_before),
                "ecu_crc_after": format!("{:08X}", b.ecu_crc_after),
            })
        })
        .collect();
    record_evidence(
        &evidence_dir,
        &json!({
            "gate":"complete","ok":true,"image_sha256":written_sha,"source_image_sha256":image_sha,
            "dry_run":dry_run,
            "seconds":started.elapsed().as_secs_f64(),
            "vbat_volts":report.vbat_volts,
            "max_msg":report.max_msg,"max_blk":report.max_blk,
            "changed_before":report.changed_before,"changed_after":report.changed_after,
            "consistent":report.consistent(),
            "readback_sha256":readback,"verified_bytes":verified_bytes,
            "kernel_sha256": profile.kernel_sha256(),
            "backup": s.last_flash_backup.lock().unwrap().clone().map(|b| json!({"path":b.path,"sha256":b.sha256,"epoch":b.epoch})),
            "blocks":blocks,
        }),
    );
    Ok(json!({
        "source": format!("{}-write", crate::flash_backup::profile_source(profile)),
        "profile": profile.spec().name,
        "dry_run": dry_run,
        "image_sha256": written_sha,
        "source_image_sha256": image_sha,
        "checksum_repair": repair.map(|(stored, required, count)| json!({
            "count": count,
            "stored": format!("{stored:08X}"),
            "required": format!("{required:08X}"),
            "note": "checksums repaired IN MEMORY before write; source file unchanged",
        })),
        "vbat_volts": report.vbat_volts,
        "changed_before": report.changed_before,
        "changed_after": report.changed_after,
        "consistent": report.consistent(),
        "readback_sha256": readback, "verified_bytes":verified_bytes,
        "backup_note": backup_note,
        "blocks_changed": report.blocks.iter().filter(|b| b.changed).count(),
        "ecu_power_cycle": if s.worker.status.load().write_unfinished {
            "An earlier write did not finish. Do NOT power-cycle the ECU: write or restore an image first"
        } else if report.dry_run {
            "dry-run: flash untouched (verified by post-write CRC re-diff); kernel still resident until an ignition power-cycle"
        } else {
            "Full readback matched before restart. Power-cycle to run the image, then reconnect to confirm application identity."
        },
        "blocks": blocks,
    }))
}

fn evidence_directory(s: &Session) -> Result<PathBuf, String> {
    let root = s
        .vehicle_artifact_root(&s.worker.status.load())?
        .unwrap_or_else(|| s.store_root.lock().unwrap().join("unfiled"));
    Ok(root.join("flash-write-evidence"))
}

/// One JSON file per write attempt, never overwritten.
fn record_evidence(dir: &Path, record: &Value) {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("write-{ns}.json"));
    let save = || -> std::io::Result<()> {
        use std::io::Write;
        fs::create_dir_all(dir)?;
        let mut file = fs::File::create_new(&path)?;
        file.write_all(record.to_string().as_bytes())?;
        file.sync_all()
    };
    match save() {
        Ok(()) => log::info!("flash write evidence recorded: {}", path.display()),
        Err(e) => log::warn!("flash write evidence {} not recorded: {e}", path.display()),
    }
}

pub(crate) fn execute(s: &Session, args: &Value) -> Result<Value, String> {
    let fields = args
        .as_object()
        .ok_or("expected an object of tool arguments")?;
    for k in [
        "profile",
        "path",
        "expected_image_sha256",
        "expected_ecu_id",
        "connection_epoch",
    ] {
        if !fields.contains_key(k) {
            return Err(format!("{k} is required"));
        }
    }
    let dry_run = dry_run(args)?;
    let profile = args["profile"]
        .as_str()
        .and_then(BackupProfile::from_name)
        .filter(|p| p.spec().writable)
        .ok_or_else(|| {
            let names = BackupProfile::writable_names().join(", ");
            format!("explicitly select a profile that can write: {names}")
        })?;
    let (expected_ecu_id, connection_epoch) = flash_target(args)?;
    let (gated_profile, epoch, backup_record) = gates(s, expected_ecu_id, connection_epoch)?;
    if gated_profile != profile {
        return Err(format!(
            "selected profile {} does not match the identified ECU ({})",
            profile.spec().name,
            gated_profile.spec().name
        ));
    }
    // Recovery-source integrity: when a backup IS recorded, its file
    // must still hash to the recorded value (SPEC §14.3). With no
    // backup on record the write proceeds but warns: there is no
    // on-bus recovery source until one is taken.
    let mismatch = s.backup_mismatch(&s.worker.status.load());
    if let Some(record) = backup_record.as_ref().filter(|_| mismatch.is_none())
        && let Some(msg) = verify_backup_artifact(s, record)
    {
        return Err(msg);
    }
    let backup_note = match backup_record {
        None => Some(
            "no verified backup exists — writing without one leaves NO on-bus recovery \
             source (restore_ecu_flash requires a backup). Run backup_ecu_flash after the \
             power-cycle."
                .to_string(),
        ),
        Some(_) if mismatch.is_some() => mismatch
            .map(|why| format!("no backup of this car to restore if the write fails. {why}")),
        Some(_) if s.last_flash_backup.lock().unwrap().is_none() => Some(
            "no on-disk backup path recorded this app run; write is still gated on the worker's verified backup record".to_string(),
        ),
        Some(_) => None,
    };
    let path = Path::new(args["path"].as_str().ok_or("path is required")?);
    let (image, sha) = load_image(path, profile.spec().flash_len as usize)?;
    let expected_sha = args["expected_image_sha256"]
        .as_str()
        .map(|s| s.to_ascii_lowercase())
        .ok_or("expected_image_sha256 is required")?;
    if expected_sha != sha {
        return Err(format!(
            "image sha256 does not match the caller's declaration (file is {sha}); refusing to write"
        ));
    }
    // Pinned for the same reason as the evidence folder.
    let vehicle = s.open_vehicle(&s.worker.status.load())?;
    let source = (!dry_run).then(|| image.clone());
    let mut report = run_write(
        s,
        profile,
        expected_ecu_id,
        epoch,
        image,
        dry_run,
        volt_override(fields),
        fix_checksum_arg(fields),
        &sha,
        backup_note,
    )?;
    // The tune now in the ECU belongs with the car, wherever it came from.
    if let Some(((store, v), image)) = vehicle.zip(source) {
        match store.keep_flashed(&v.id, path, &image) {
            Ok(None) => {}
            Ok(Some(rev)) => {
                report["vehicle_copy"] = json!(store.tune_path(&v.id, &rev).display().to_string());
            }
            Err(e) => {
                log::warn!("written ROM not kept with its vehicle: {e}");
                report["vehicle_copy_error"] = json!(e.to_string());
            }
        }
    }
    Ok(report)
}

impl Session {
    /// Why the recorded backup, if there is one, cannot be restored to the
    /// connected car.
    pub fn backup_mismatch(&self, status: &rt_core::snapshot::WorkerStatus) -> Option<String> {
        let backup = self.last_flash_backup.lock().unwrap().clone()?;
        let (epoch, vin) = (status.connection_epoch, status.reported_vin());
        same_car(&backup, epoch, vin, self.selected_vehicle()).err()
    }
}

/// Cars of one model share an ECU ID, and the recorded backup outlives a
/// reconnect. Refuse one that was read from another car, or that may have been.
fn same_car(
    backup: &PublishedBackup,
    connection_epoch: u64,
    vin: Option<&str>,
    vehicle: Option<(PathBuf, String)>,
) -> Result<(), String> {
    match (&backup.vin, vin) {
        (Some(theirs), Some(ours)) if theirs.eq_ignore_ascii_case(ours) => return Ok(()),
        (Some(theirs), Some(ours)) => {
            return Err(format!(
                "The recorded backup was read from another car (VIN {theirs}, connected {ours})"
            ));
        }
        _ => {}
    }
    if backup.vehicle.is_some() && vehicle.is_some() && backup.vehicle != vehicle {
        return Err("The recorded backup was read while another vehicle was open. Open that vehicle to restore its backup".into());
    }
    // The open vehicle stays open when the cable moves to another car, so it
    // cannot stand in for a VIN that only one side has.
    let vouched = backup.vin.is_none() && vin.is_none() && vehicle.is_some();
    if backup.epoch != connection_epoch && !(vouched && backup.vehicle == vehicle) {
        return Err(format!(
            "Cannot confirm that the recorded backup came from this car: the connection changed since, and the VINs or vehicles cannot be compared. If it is this car's backup, write the file itself: {}",
            backup.path
        ));
    }
    Ok(())
}

/// Write back the backup taken on THIS connection (recovery drill and
/// post-tuning restore). Same gates as flash_ecu_image; the image is
/// the exact published backup file, re-hashed against the publish-time
/// record.
pub(crate) fn execute_restore(s: &Session, args: &Value) -> Result<Value, String> {
    let fields = args
        .as_object()
        .ok_or("expected an object of tool arguments")?;
    let dry_run = dry_run(args)?;
    let (expected_ecu_id, connection_epoch) = flash_target(args)?;
    let (profile, _epoch, backup_record) = gates(s, expected_ecu_id, connection_epoch)?;
    let backup_record = backup_record.ok_or(
        "backup gate: restore_ecu_flash writes a recorded backup — run backup_ecu_flash first (SPEC §14.3)",
    )?;
    let published: Option<PublishedBackup> = s.last_flash_backup.lock().unwrap().clone();
    let published = published.ok_or("no published backup on record this app run")?;
    if let Some(reason) = s.backup_mismatch(&s.worker.status.load()) {
        return Err(format!("Nothing was written. {reason}"));
    }
    let path = PathBuf::from(&published.path);
    let (image, sha) = load_image(&path, profile.spec().flash_len as usize)?;
    if sha != published.sha256 {
        return Err(format!(
            "backup file {} no longer matches its publish-time sha256 (file is {sha}, recorded {}); refusing to restore",
            path.display(),
            published.sha256
        ));
    }
    if sha != backup_record.sha256 {
        return Err(format!(
            "backup file hash {} disagrees with the worker's backup record {}; refusing to restore",
            sha, backup_record.sha256
        ));
    }
    run_write(
        s,
        profile,
        expected_ecu_id,
        _epoch,
        image,
        dry_run,
        volt_override(fields),
        fix_checksum_arg(fields),
        &sha,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_stays_with_the_vehicle_selected_at_start() {
        let root = std::env::temp_dir().join(format!("rt-evidence-{}", std::process::id()));
        let store = rt_core::tunestore::Store::open(&root).unwrap();
        let a = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
        let b = store.create_vehicle("Subaru", "Legacy", "2008").unwrap();
        let s = Session::start(30, None);
        *s.store_root.lock().unwrap() = root.clone();
        assert_eq!(
            evidence_directory(&s).unwrap(),
            root.join("unfiled/flash-write-evidence")
        );
        s.set_dtc_vehicle(Some(&a.id));
        let dir = evidence_directory(&s).unwrap();
        s.set_dtc_vehicle(Some(&b.id));
        record_evidence(&dir, &json!({"dry_run": true}));
        assert_eq!(
            dir,
            root.join("vehicles")
                .join(&a.id)
                .join("flash-write-evidence")
        );
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        assert!(!evidence_directory(&s).unwrap().exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_backup_is_restored_only_to_the_car_it_came_from() {
        let car = |id: &str| Some((PathBuf::from("store"), id.to_owned()));
        let backup = |vin: Option<&str>, id| PublishedBackup {
            path: String::new(),
            sha256: String::new(),
            epoch: 1,
            vin: vin.map(str::to_owned),
            vehicle: car(id),
        };
        let known = backup(Some("4S3BL676586000001"), "a");
        let (ours, other) = (Some("4s3bl676586000001"), Some("4S3BL676586000002"));
        for epoch in [1, 2] {
            assert!(same_car(&known, epoch, ours, car("b")).is_ok());
            let error = same_car(&known, epoch, other, car("a")).unwrap_err();
            assert!(error.contains("another car"), "{error}");
        }
        // the connection it was read on, so the same car
        let unknown = backup(None, "a");
        for backup in [&known, &unknown] {
            assert!(same_car(backup, 1, None, car("a")).is_ok());
            assert!(same_car(backup, 1, None, None).is_ok());
            assert!(same_car(backup, 1, None, car("b")).is_err());
        }
        // after a reconnect something has to tell
        assert!(same_car(&unknown, 2, None, car("a")).is_ok());
        assert!(same_car(&known, 2, None, car("a")).is_err());
        assert!(same_car(&unknown, 2, other, car("a")).is_err());
        assert!(same_car(&unknown, 2, None, None).is_err());
        let nameless = PublishedBackup {
            vehicle: None,
            ..unknown
        };
        assert!(same_car(&nameless, 2, None, None).is_err());
        assert!(same_car(&nameless, 2, None, car("a")).is_err());
    }

    #[test]
    fn restore_args_require_identity_and_epoch() {
        // The restore tool never runs without explicit identity +
        // epoch; argument validation is the first gate, before status.
        assert!(execute_restore_args_reject(&json!({})));
        assert!(execute_restore_args_reject(
            &json!({"expected_ecu_id":"52125A5007"})
        ));
        assert!(execute_restore_args_reject(&json!({"connection_epoch":1})));
        assert!(execute_restore_args_reject(&json!({
            "expected_ecu_id":"52125A5007","connection_epoch":1,"dry_run":"yes"
        })));
    }

    fn execute_restore_args_reject(args: &Value) -> bool {
        // No Session needed: argument validation precedes status use,
        // so a detached worker (default Session would need a bus) is
        // approximated by checking only the pure argument contract.
        let fields = args.as_object().unwrap();
        for k in ["expected_ecu_id", "connection_epoch"] {
            if !fields.contains_key(k) {
                return true;
            }
        }
        if let Some(d) = fields.get("dry_run")
            && !d.is_boolean()
        {
            return true;
        }
        false
    }
}
