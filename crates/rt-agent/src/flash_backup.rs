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
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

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
    let expected_ecu_id = args["expected_ecu_id"]
        .as_str()
        .ok_or("expected_ecu_id is required")?;
    let connection_epoch = args["connection_epoch"]
        .as_u64()
        .ok_or("connection_epoch is required")?;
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
    let (size, sha256) = publish(&path, &image)?;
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

/// Physical full-ECU read over the DensoCAN kernel path. Read-only: it
/// never unlocks, writes or reflashes. The worker re-gates target
/// identity, epoch and PHY capability; this layer gates policy,
/// arguments and validated publication.
pub(crate) fn execute_physical(s: &Session, args: &Value) -> Result<Value, String> {
    if args.as_object().is_none_or(|fields| fields.len() != 4) {
        return Err("supply only profile, path, expected_ecu_id and connection_epoch".into());
    }
    let profile = match args["profile"].as_str() {
        Some(BackupProfile::NAME_SH7058) => BackupProfile::Sh7058DensoCan1MiB,
        Some(BackupProfile::BUNDLED_READ) => BackupProfile::BundledSh7058Read,
        _ => {
            return Err(format!(
                "explicitly select the {} profile",
                BackupProfile::NAME_SH7058
            ));
        }
    };
    let expected_ecu_id = args["expected_ecu_id"]
        .as_str()
        .ok_or("expected_ecu_id is required")?;
    let connection_epoch = args["connection_epoch"]
        .as_u64()
        .ok_or("connection_epoch is required")?;
    let status = s.worker.status.load_full();
    if !status.connected || !profile.matches_target(status.denso_backup, &status.ecu_id) {
        return Err(
            "unsupported: physical backup requires the matching physical adapter + identified ECU; no backup traffic sent"
                .into(),
        );
    }
    if expected_ecu_id != status.ecu_id || connection_epoch != status.connection_epoch {
        return Err("backup target changed; refresh worker status and select again".into());
    }
    drop(status);
    let path = destination_with(
        Path::new(args["path"].as_str().ok_or("path is required")?),
        ".ecu-flash.bin",
    )?;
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
    let (size, sha256) = publish_physical(&path, &image, profile.spec().flash_len as usize)?;
    // Experimental reads must never replace a verified recovery image.
    if profile.spec().writable {
        *s.last_flash_backup.lock().unwrap() = Some(crate::hub::PublishedBackup {
            path: path.display().to_string(),
            sha256: sha256.clone(),
            epoch: connection_epoch,
        });
    }
    Ok(json!({
        "source": "denso-can-kernel",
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

fn publish_physical(
    path: &Path,
    image: &[u8],
    expected_size: usize,
) -> Result<(u64, String), String> {
    if image.len() != expected_size {
        return Err(format!(
            "incomplete physical flash image ({} of {expected_size} bytes); nothing saved",
            image.len()
        ));
    }
    let (staging, mut file) = Staging::create(path.parent().ok_or("backup directory required")?)
        .map_err(|e| format!("backup staging: {e}"))?;
    let mut verify = || -> io::Result<(u64, String)> {
        file.write_all(image)?;
        file.sync_all()?;
        file.rewind()?;
        let mut digest = Sha256::new();
        let mut reader = (&mut file).take(expected_size as u64 + 1);
        let mut buffer = [0; 8192];
        let mut size = 0;
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            digest.update(&buffer[..n]);
        }
        Ok((
            size,
            digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ))
    };
    let (size, sha256) = verify().map_err(|e| format!("backup validation: {e}"))?;
    if size != expected_size as u64 {
        return Err("backup size mismatch; nothing saved".into());
    }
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
                ".rlivetuner-mock-flash-{}-{}.part",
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
                "Could not remove mock backup staging file {}: {e}",
                self.0.display()
            );
        }
    }
}

fn publish(path: &Path, image: &[u8]) -> Result<(u64, String), String> {
    if image.len() != FlashProfile::SIZE {
        return Err("incomplete mock flash image; nothing saved".into());
    }
    let (staging, mut file) = Staging::create(path.parent().ok_or("backup directory required")?)
        .map_err(|e| format!("mock backup staging: {e}"))?;
    let mut verify = || -> io::Result<(u64, String)> {
        file.write_all(image)?;
        file.sync_all()?;
        file.rewind()?;
        let mut digest = Sha256::new();
        let mut reader = (&mut file).take(FlashProfile::SIZE as u64 + 1);
        let mut buffer = [0; 8192];
        let mut size = 0;
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            digest.update(&buffer[..n]);
        }
        Ok((
            size,
            digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ))
    };
    let (size, sha256) = verify().map_err(|e| format!("mock backup validation: {e}"))?;
    if size != FlashProfile::SIZE as u64 || sha256 != FlashProfile::SHA256 {
        return Err("mock backup size or SHA-256 mismatch; nothing saved".into());
    }
    // Same-directory hard link is an atomic, no-replace publication. If
    // unsupported by the filesystem, fail rather than weaken the guarantee.
    fs::hard_link(&staging.0, path).map_err(|e| {
        format!("mock backup not published (destination must be new and support hard links): {e}")
    })?;
    Ok((size, sha256))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            publish(&name, &image[..image.len() - 1])
                .unwrap_err()
                .contains("incomplete")
        );
        assert!(
            publish(&name, &image)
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
            publish(&path, &image)
                .unwrap_err()
                .contains("not published")
        );
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
}
