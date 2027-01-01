//! Host-side, validated publication of synthetic ECU backups.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rt_comms::mock_flash::{BACKUP_BUDGET, FlashProfile};
use rt_comms::ssm_can::denso_backup::{BackupProfile, BackupProgress, PHYSICAL_BACKUP_BUDGET};
use rt_comms::worker::WorkerCommand;
use rt_core::tunestore::Store;
use serde_json::{Value, json};

use crate::args::flash_target;
use crate::hub::Session;

pub(crate) const TOOL: &str = "backup_mock_ecu_flash";
pub(crate) const TOOL_PHYSICAL: &str = "backup_ecu_flash";

pub(crate) fn execute(s: &Session, args: &Value) -> Result<Value, String> {
    if args.as_object().is_none_or(|fields| fields.len() != 4) {
        return Err("supply only profile, path, expected_ecu_id and connection_epoch".into());
    }
    let profile = match args["profile"].as_str() {
        Some(FlashProfile::NAME) => FlashProfile::MockDenso1MiB,
        _ => {
            return Err(format!(
                "explicitly select the {} profile",
                FlashProfile::NAME
            ));
        }
    };
    let (expected_ecu_id, connection_epoch) = flash_target(args)?;
    let status = s.worker.status.load_full();
    if !status.connected || !status.mock_flash_backup {
        return Err(
            "unsupported: backup requires the in-process mock CAN ECU; no backup traffic sent"
                .into(),
        );
    }
    if expected_ecu_id != status.ecu_id || connection_epoch != status.connection_epoch {
        return Err("backup target changed; refresh worker status and select again".into());
    }
    let path = destination(Path::new(args["path"].as_str().ok_or("path is required")?))?;
    let (reply, recv) = std::sync::mpsc::channel();
    s.worker
        .send(WorkerCommand::BackupMockFlash {
            profile,
            expected_ecu_id: expected_ecu_id.into(),
            connection_epoch,
            deadline: Instant::now() + BACKUP_BUDGET,
            reply,
        })
        .map_err(|e| e.to_string())?;
    let image = recv
        .recv_timeout(BACKUP_BUDGET)
        .map_err(|e| format!("mock flash read did not complete: {e}"))?
        .map_err(|e| e.to_string())?;
    let (size, sha256) = publish(
        &path,
        &image,
        FlashProfile::SIZE,
        Some(FlashProfile::SHA256),
    )?;
    Ok(
        json!({"source":"mock-can", "profile":FlashProfile::NAME, "path":path,
        "ecu_id":expected_ecu_id, "connection_epoch":connection_epoch, "size":size, "sha256":sha256}),
    )
}

fn destination(path: &Path) -> Result<PathBuf, String> {
    destination_with(path, ".mock-flash.bin")
}

fn destination_with(path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.strip_suffix(suffix).is_some_and(|stem| !stem.is_empty()) && !n.contains(':'))
        .ok_or(format!("backup filename must end in {suffix}"))?;
    if !path.is_absolute() {
        return Err("backup path must be absolute".into());
    }
    let parent = path.parent().ok_or("backup directory required")?;
    let path = fs::canonicalize(parent)
        .map_err(|e| format!("backup directory: {e}"))?
        .join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => Err("backup destination already exists; select a new file".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(e) => Err(format!("backup destination: {e}")),
    }
}

/// Physical full-ECU read with a flash kernel. Read-only: it
/// never unlocks, writes or reflashes. The worker re-gates target
/// identity, epoch and PHY capability; this layer gates policy,
/// arguments and validated publication.
pub(crate) fn execute_physical(s: &Session, args: &Value) -> Result<Value, String> {
    if args.as_object().is_none_or(|fields| fields.len() != 4) {
        return Err("supply only profile, path, expected_ecu_id and connection_epoch".into());
    }
    let profile = args["profile"]
        .as_str()
        .and_then(BackupProfile::from_name)
        .ok_or("pass the flash_kernel profile that worker_status reports")?;
    let (expected_ecu_id, connection_epoch) = flash_target(args)?;
    let status = s.worker.status.load_full();
    if !status.connected || !profile.matches_target(status.denso_backup) {
        return Err(
            "unsupported: physical backup requires the matching physical adapter + identified ECU; no backup traffic sent"
                .into(),
        );
    }
    if expected_ecu_id != status.ecu_id || connection_epoch != status.connection_epoch {
        return Err("backup target changed; refresh worker status and select again".into());
    }
    if status.write_unfinished {
        return Err("A flash write did not finish, so a backup would hold a damaged ROM. Retry the write or restore the last backup first, and do not power-cycle the ECU".into());
    }
    let vehicle_dir = s.vehicle_rom_dir(&status)?;
    // whose backup this is; the kernel suspends the ECU that reported it
    let vin = status.reported_vin().map(str::to_owned);
    let vehicle = s.selected_vehicle();
    drop(status);
    let path = destination_with(
        Path::new(args["path"].as_str().ok_or("path is required")?),
        ".ecu-flash.bin",
    )?;
    let archive = archive_destination(vehicle_dir.as_deref(), &path)?;
    let progress = Arc::new(BackupProgress::default());
    *s.denso_backup_progress.lock().unwrap() = Some(progress.clone());
    let (reply, recv) = std::sync::mpsc::channel();
    s.worker
        .send(WorkerCommand::BackupEcuFlash {
            profile,
            expected_ecu_id: expected_ecu_id.into(),
            connection_epoch,
            progress: progress.clone(),
            deadline: Instant::now() + PHYSICAL_BACKUP_BUDGET,
            reply,
        })
        .map_err(|e| e.to_string())?;
    let image = recv
        .recv_timeout(PHYSICAL_BACKUP_BUDGET + Duration::from_secs(60))
        .map_err(|e| {
            format!(
                "physical flash read did not complete: {e}; if the ECU is stuck in kernel mode, power-cycle it (ignition off, then on)"
            )
        })?
        .map_err(|e| e.to_string())?;
    let (size, sha256) = publish(&path, &image, profile.spec().flash_len as usize, None)?;
    // A custom export still leaves a verified copy with the vehicle.
    // A failed second copy must not invalidate the successful primary read.
    let mut archive_error = None;
    if let Some(dest) = &archive
        && let Err(e) = publish(dest, &image, profile.spec().flash_len as usize, None)
    {
        archive_error = Some(format!(
            "Backup saved, but could not file {}: {e}",
            dest.display()
        ));
    }
    // The file is in place either way; the Vehicles tab lists it if this fails.
    let filed = archive.as_deref().unwrap_or(&path);
    let store = Store::open_existing(s.store_root.lock().unwrap().as_path());
    if let Err(e) = store.and_then(|store| store.rom_written(filed, "read", "")) {
        log::warn!("backup not listed under its vehicle: {e}");
    }
    // Experimental reads must never replace a verified recovery image.
    if profile.spec().writable {
        // Both records change together, and only now that the file is there.
        let record = rt_core::snapshot::BackupRecord {
            connection_epoch,
            sha256: sha256.clone(),
            size,
            unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        };
        let (reply, recv) = std::sync::mpsc::channel();
        let sent = s.worker.send(WorkerCommand::RecordBackup { record, reply });
        if sent.is_err() || recv.recv_timeout(Duration::from_secs(60)).is_err() {
            return Err(format!(
                "The backup is saved at {}, but it is not on record for restoring",
                path.display()
            ));
        }
        *s.last_flash_backup.lock().unwrap() = Some(crate::hub::PublishedBackup {
            path: path.display().to_string(),
            sha256: sha256.clone(),
            epoch: connection_epoch,
            vin,
            vehicle,
        });
    }
    Ok(json!({
        "source": profile_source(profile),
        "archive_path": archive.filter(|_| archive_error.is_none()),
        "archive_error": archive_error,
        "profile": profile.spec().name,
        "path": path,
        "ecu_id": expected_ecu_id,
        "connection_epoch": connection_epoch,
        "size": size,
        "sha256": sha256,
        "kernel_sha256": profile.kernel_sha256(),
        "ecu_power_cycle": "the ECU application resumes only after an ignition power-cycle",
    }))
}

/// The wire and method behind a flash image, for reports.
pub(crate) fn profile_source(profile: BackupProfile) -> &'static str {
    match profile.spec().transport {
        rt_comms::phy::Transport::Can => "denso-can-kernel",
        rt_comms::phy::Transport::KLine => "denso-kline-kernel",
    }
}

fn archive_destination(dir: Option<&Path>, path: &Path) -> Result<Option<PathBuf>, String> {
    let Some(dir) = dir else { return Ok(None) };
    let dir = fs::canonicalize(dir).map_err(|e| e.to_string())?;
    if path.parent() == Some(dir.as_path()) {
        return Ok(None);
    }
    // Reject a stale target from another vehicle, even if a UI selection
    // changed between confirmation and the background worker starting.
    if dir
        .parent()
        .and_then(Path::parent)
        .is_some_and(|vehicles| path.starts_with(vehicles))
    {
        return Err("Choose the open vehicle's ROM folder or an external export path.".into());
    }
    let name = path.file_name().ok_or("backup filename required")?;
    let dest = dir.join(name);
    destination_with(&dest, ".ecu-flash.bin").map(Some)
}

/// Write, sync and re-read a staging file, then publish it under a new name.
/// `pin` is the digest the image must have when its content is known ahead.
fn publish(
    path: &Path,
    image: &[u8],
    expected_size: usize,
    pin: Option<&str>,
) -> Result<(u64, String), String> {
    if image.len() != expected_size {
        return Err(format!(
            "incomplete flash image ({} of {expected_size} bytes); nothing saved",
            image.len()
        ));
    }
    let expected = rt_core::sha256_hex(image);
    if pin.is_some_and(|pin| pin != expected) {
        return Err("backup SHA-256 mismatch; nothing saved".into());
    }
    let (staging, mut file) = Staging::create(path.parent().ok_or("backup directory required")?)
        .map_err(|e| format!("backup staging: {e}"))?;
    let mut write_and_read_back = || -> io::Result<(String, u64)> {
        file.write_all(image)?;
        file.sync_all()?;
        file.rewind()?;
        rt_core::sha256_reader((&mut file).take(expected_size as u64 + 1))
    };
    let (sha256, size) = write_and_read_back().map_err(|e| format!("backup validation: {e}"))?;
    if size != expected_size as u64 || sha256 != expected {
        return Err("saved backup does not match the image read; nothing saved".into());
    }
    // Same-directory hard link is an atomic, no-replace publication. If
    // unsupported by the filesystem, fail rather than weaken the guarantee.
    fs::hard_link(&staging.0, path).map_err(|e| {
        format!("backup not published (destination must be new and support hard links): {e}")
    })?;
    Ok((size, sha256))
}

struct Staging(PathBuf);

impl Staging {
    fn create(parent: &Path) -> io::Result<(Self, File)> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        for _ in 0..32 {
            let path = parent.join(format!(
                ".rlivetuner-flash-{}-{}.part",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok((Self(path), file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot reserve a staging file",
        ))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.0) {
            log::warn!(
                "Could not remove backup staging file {}: {e}",
                self.0.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_read_keeps_a_vehicle_copy_and_never_overwrites() {
        let root = std::env::temp_dir().join(format!("rt-export-{}", std::process::id()));
        let dir = root.join("vehicles/a/roms");
        let other = root.join("vehicles/b/roms");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let name = "read.ecu-flash.bin";
        let dest = |dir: &Path| destination_with(&dir.join(name), ".ecu-flash.bin").unwrap();
        assert!(
            archive_destination(Some(&dir), &dest(&dir))
                .unwrap()
                .is_none()
        );
        assert!(archive_destination(Some(&dir), &dest(&other)).is_err());
        let external = dest(&root);
        let copy = archive_destination(Some(&dir), &external).unwrap().unwrap();
        assert_eq!(copy, dest(&dir));
        publish(&copy, &[7, 1], 2, None).unwrap();
        assert!(archive_destination(Some(&dir), &external).is_err());
        assert_eq!(fs::read(copy).unwrap(), [7, 1]);
        fs::remove_dir_all(root).unwrap();
    }

    fn publish_mock(path: &Path, image: &[u8]) -> Result<(u64, String), String> {
        publish(path, image, FlashProfile::SIZE, Some(FlashProfile::SHA256))
    }

    #[test]
    fn incomplete_corrupt_or_colliding_backup_leaves_no_partial_output() {
        let dir = std::env::temp_dir().join(format!("rt-publish-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let name = dir.join("test.mock-flash.bin");
        let mut image = vec![0; FlashProfile::SIZE];
        assert!(
            publish_mock(&name, &image[..image.len() - 1])
                .unwrap_err()
                .contains("incomplete")
        );
        assert!(
            publish_mock(&name, &image)
                .unwrap_err()
                .contains("SHA-256 mismatch")
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        for (i, b) in image.iter_mut().enumerate() {
            *b = ((i * 73) ^ (i >> 8) ^ (i >> 16) ^ 0xa7) as u8;
        }
        let path = destination(&name).unwrap();
        // Race after preflight: publication must still not clobber it.
        fs::write(&path, b"existing").unwrap();
        assert!(
            publish_mock(&path, &image)
                .unwrap_err()
                .contains("not published")
        );
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
}
