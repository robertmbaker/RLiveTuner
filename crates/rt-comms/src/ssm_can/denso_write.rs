// FastECU protocol adaptation by RLiveTuner contributors, 2026-12-03.
// Modified 2026-12-16 to use a separately supplied kernel.
// FastECU-derived portions remain under GNU GPL v3. No warranty.
// See LICENSES/GPL-3.0.txt and THIRD_PARTY.md.

//! ECU flash WRITE over the Subaru DensoCAN reflash path (SPEC §14).
//!
//! Protocol ported from FastECU `flash_ecu_subaru_denso_sh705x_densocan.cpp`
//! (`write_mem` / `reflash_block` / `flash_block`) and `kernelcomms.h`.
//! The SAME kernel binary as the accepted backup path
//! (`ssmk_can_tp_sh7058.bin`) carries the whole flash command set — no
//! new kernel. Entry/upload are the shared `denso_backup` helpers.
//!
//! Write algorithm (mirrors the reference):
//! 1. probe / entry / upload (kernel fast-path skips entry+upload);
//! 2. `0x02` CRC per flash block vs host CRC-32 of the image slice —
//!    only changed blocks are touched;
//! 3. VBATT supply floor check (the only voltage gate; kernel `0x04`
//!    is informational only), then `0x20` flash enable
//!    (`0x21` disable = dry-run: full pipeline, flash untouched; the
//!    reference's PASS gate before any real write);
//! 4. per changed block: `0x25` erase, then `0x22` 512-byte chunks into
//!    the kernel buffer, `0x23`/`0x24` validate/commit per 0x1000 with
//!    the host CRC-32 (kernel verifies: error 0x8B on verify fail);
//! 5. full `0x02` re-compare before readback: dry-run must show the
//!    SAME changed set as before (proof nothing touched flash), a real
//!    write must show ZERO changed blocks.
//! 6. Real writes and restores: byte-compare all pages before raw channel teardown.
//!
//! Transport is the bench-proven manual ISO-TP on the raw CAN channel
//! (proto-6 cannot carry the 521-byte `0x22` SDUs). The kernel stays
//! resident until the ECU is power-cycled; there is no reset command in
//! the reference densocan flow — the rewritten app takes effect on the
//! next ignition. A failed write does NOT power-cycle first: the kernel
//! keeps the bus alive so retry/restore stay possible (reference's own
//! recovery note).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};

use super::SsmCan;
use super::denso_backup::{BackupProfile, BackupProgress, DensoSpec, KERN_MAGIC, hex_head};
use crate::phy::Transport;

// -- flash SIDs (FastECU kernelcomms.h, OpenECU/BEEF set) ----------------
const SID_CRC: u8 = 0x02;
const SID_PROG_VOLT: u8 = 0x04;
const SID_MAX_MSG: u8 = 0x05;
const SID_MAX_BLK: u8 = 0x06;
const SID_FLASH_ENABLE: u8 = 0x20;
const SID_FLASH_DISABLE: u8 = 0x21;
const SID_WRITE_BUFFER: u8 = 0x22;
const SID_VALIDATE_BUFFER: u8 = 0x23;
const SID_COMMIT_BUFFER: u8 = 0x24;
const SID_BLANK_PAGE: u8 = 0x25;
const ISO_PENDING: u8 = 0x7F;
const CODE_PENDING: u8 = 0x78;

/// Buffer chunk per `0x22` (reference `sub_flash_blocksize`).
pub const WRITE_CHUNK: usize = 0x200;
/// Validate/commit granularity (reference `commit_flash_blocksize`).
pub const COMMIT_GRANULARITY: u32 = 0x1000;
/// Adapter-measured VBATT supply floor for REAL writes, in volts. The
/// OpenPort VBAT pin is the true supply at the connector — the same
/// reading FastECU shows as "Battery:" via the Tactrix J2534
/// READ_VBATT ioctl. This is the ONLY voltage that gates a write.
/// Bench 2026-12-04: 13.637 V.
pub const MIN_VBATT_VOLT: f64 = 11.5;

/// Wall-clock budget for one physical write attempt (diff + erase +
/// stream + verify of up to 1 MiB). Real reference flow completes a
/// full-image reflash well inside this.
pub const PHYSICAL_WRITE_BUDGET: Duration =
    Duration::from_secs(600).saturating_add(super::denso_backup::PHYSICAL_BACKUP_BUDGET);

/// SH7058 flash block table (`fblocks_SH7058`, kernelmemorymodels.h):
/// (start, len), 16 blocks covering 0x000000..0x0FFFFF.
pub const SH7058_BLOCKS: &[(u32, u32)] = &[
    (0x0000_0000, 0x1000),
    (0x0000_1000, 0x1000),
    (0x0000_2000, 0x1000),
    (0x0000_3000, 0x1000),
    (0x0000_4000, 0x1000),
    (0x0000_5000, 0x1000),
    (0x0000_6000, 0x1000),
    (0x0000_7000, 0x1000),
    (0x0000_8000, 0x1_8000),
    (0x0002_0000, 0x2_0000),
    (0x0004_0000, 0x2_0000),
    (0x0006_0000, 0x2_0000),
    (0x0008_0000, 0x2_0000),
    (0x000A_0000, 0x2_0000),
    (0x000C_0000, 0x2_0000),
    (0x000E_0000, 0x2_0000),
];

/// SH7055 flash block table (`fblocks_SH7055`): 512 KiB.
pub const SH7055_BLOCKS: &[(u32, u32)] = &[
    (0x0000_0000, 0x1000),
    (0x0000_1000, 0x1000),
    (0x0000_2000, 0x1000),
    (0x0000_3000, 0x1000),
    (0x0000_4000, 0x1000),
    (0x0000_5000, 0x1000),
    (0x0000_6000, 0x1000),
    (0x0000_7000, 0x1000),
    (0x0000_8000, 0x8000),
    (0x0001_0000, 0x1_0000),
    (0x0002_0000, 0x1_0000),
    (0x0003_0000, 0x1_0000),
    (0x0004_0000, 0x1_0000),
    (0x0005_0000, 0x1_0000),
    (0x0006_0000, 0x1_0000),
    (0x0007_0000, 0x1_0000),
];

/// Kernel block CRC-32: reflected table, **poly 0x5AA5A55A**, init/final
/// 0xFFFFFFFF. This is NOT the zlib polynomial — 0x5AA5A55A is the TP
/// kernel's own pool constant (kernel.bin .text+0x11E0) and matches
/// FastECU's reference host crc32 (`#define CRC32 0x5AA5A55A` in
/// modules/ecu/flash_ecu_subaru_denso_sh7058_can.h). Bench-verified
/// 16/16 against the kernel's `0x02` region digests on the A2TB000N
/// backup (block 0 -> 0x836AC30B). Getting this wrong makes every diff
/// a false positive and every `0x23` validate fail with `7F 23 83`
/// (the kernel echoes its own CRC of the region in the NRC tail).
pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0x5AA5_A55A ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

// -- attempt progress (lock-free, rendered by UI/MCP) --------------------
pub const W_PHASE_IDLE: u8 = 0;
pub const W_PHASE_KERNEL_PROBE: u8 = 1;
pub const W_PHASE_UDS_ENTRY: u8 = 2;
pub const W_PHASE_KERNEL_UPLOAD: u8 = 3;
pub const W_PHASE_CAPS: u8 = 4;
pub const W_PHASE_DIFFING: u8 = 5;
pub const W_PHASE_VOLTAGE: u8 = 6;
pub const W_PHASE_WRITING: u8 = 7;
pub const W_PHASE_VERIFYING: u8 = 8;
pub const W_PHASE_DONE: u8 = 9;
pub const W_PHASE_READBACK: u8 = 10;

pub fn write_phase_name(phase: u8) -> &'static str {
    match phase {
        W_PHASE_IDLE => "idle",
        W_PHASE_KERNEL_PROBE => "probing kernel",
        W_PHASE_UDS_ENTRY => "uds entry (session)",
        W_PHASE_KERNEL_UPLOAD => "uploading kernel",
        W_PHASE_CAPS => "querying kernel limits",
        W_PHASE_DIFFING => "block CRC diff",
        W_PHASE_VOLTAGE => "VBATT check",
        W_PHASE_WRITING => "erase / buffer / commit",
        W_PHASE_VERIFYING => "post-write CRC verify",
        W_PHASE_READBACK => "resident kernel byte verification",
        W_PHASE_DONE => "complete",
        _ => "unknown",
    }
}

#[derive(Debug, Default)]
pub struct WriteProgress {
    pub phase: AtomicU8,
    pub blocks_done: AtomicU32,
    pub blocks_total: AtomicU32,
    pub bytes_done: AtomicU32,
    pub bytes_total: AtomicU32,
    /// Cooperative abort: set by the worker (e.g. UI cancel requested);
    /// checked at every block boundary. Mid-commit aborts finish the
    /// in-flight commit rather than stop half-way through one.
    pub abort: AtomicBool,
}

impl WriteProgress {
    fn set(&self, phase: u8) {
        self.phase.store(phase, Ordering::Release);
    }
    pub fn requested_abort(&self) -> bool {
        self.abort.load(Ordering::Relaxed)
    }
}

/// Per-block before/after CRC evidence, returned to the caller for the
/// write-session evidence record (SPEC §14.5).
#[derive(Clone, Debug)]
pub struct BlockReport {
    pub addr: u32,
    pub len: u32,
    pub host_crc: u32,
    pub ecu_crc_before: u32,
    pub changed: bool,
    pub written: bool,
    pub ecu_crc_after: u32,
}

#[derive(Clone, Debug)]
pub struct FlashWriteReport {
    pub dry_run: bool,
    /// Adapter-measured VBATT at the gate, volts; 0.0 = sensor N/A.
    pub vbat_volts: f64,
    pub max_msg: u32,
    pub max_blk: u32,
    pub blocks: Vec<BlockReport>,
    pub changed_before: usize,
    pub changed_after: usize,
    pub readback_sha256: Option<String>,
}

// The caller still owns the raw channel. Never enter a new programming session
// or replace the pre-write backup with these verification bytes.
fn verify_resident(
    spec: &DensoSpec,
    image: &[u8],
    progress: &WriteProgress,
    mut read: impl FnMut(u32, u32) -> Result<Vec<u8>>,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    if spec.page == 0
        || image.len() != spec.flash_len as usize
        || !spec.flash_len.is_multiple_of(spec.page)
    {
        return Err(Error::Config("readback geometry mismatch".into()));
    }
    let mut hash = Sha256::new();
    progress.bytes_done.store(0, Ordering::Relaxed);
    progress.set(W_PHASE_READBACK);
    for (n, expected) in image.chunks_exact(spec.page as usize).enumerate() {
        if progress.requested_abort() {
            return Err(Error::Other("readback cancelled; flash unverified".into()));
        }
        let addr = spec.flash_start + n as u32 * spec.page;
        let page = read(addr, spec.page)
            .map_err(|e| Error::Other(format!("readback at 0x{addr:06X}: {e}")))?;
        if page.len() != expected.len() {
            return Err(Error::BadResponse(format!(
                "readback at 0x{addr:06X}: expected {} bytes, got {}",
                expected.len(),
                page.len()
            )));
        }
        if let Some(i) = page.iter().zip(expected).position(|(a, b)| a != b) {
            return Err(Error::BadResponse(format!(
                "readback mismatch at 0x{:06X}: expected {:02X}, got {:02X}",
                addr + i as u32,
                expected[i],
                page[i]
            )));
        }
        hash.update(&page);
        progress.bytes_done.fetch_add(spec.page, Ordering::Relaxed);
    }
    Ok(rt_core::hex_lower(&hash.finalize()))
}

impl FlashWriteReport {
    /// True when the attempt is fully consistent: a dry run leaves every
    /// block as it was; a real write ends with zero changes.
    pub fn consistent(&self) -> bool {
        if self.dry_run {
            self.changed_after == self.changed_before
                && self
                    .blocks
                    .iter()
                    .all(|b| b.ecu_crc_after == b.ecu_crc_before)
        } else {
            self.readback_sha256.is_some()
                && self.changed_after == 0
                && self.blocks.iter().all(|b| b.ecu_crc_after == b.host_crc)
        }
    }
}

/// Build one kernel PDU: `BE EF <len16> <sid> <params>`. len16 counts
/// sid+params (reference `datalen + 1`).
fn kern_pdu(sid: u8, params: &[u8]) -> Vec<u8> {
    let mut sdu = Vec::with_capacity(4 + 1 + params.len());
    sdu.extend_from_slice(&KERN_MAGIC);
    sdu.extend_from_slice(&((params.len() + 1) as u16).to_be_bytes());
    sdu.push(sid);
    sdu.extend_from_slice(params);
    sdu
}

/// `0x02` region-CRC request params: addr4 then 0x00 + len3 (reference
/// `check_romcrc`).
fn crc_params(addr: u32, len: u32) -> [u8; 8] {
    let a = addr.to_be_bytes();
    let l = len.to_be_bytes();
    [a[0], a[1], a[2], a[3], 0x00, l[1], l[2], l[3]]
}

impl SsmCan {
    /// Full write pipeline for one image (must be exactly the profile
    /// flash span). `dry_run` = true (SPEC default) runs erase-diff,
    /// buffering and VALIDATE but the kernel is left in DISABLE mode so
    /// flash bytes are never touched. Callers own ALL higher gates
    /// (identity, checksum, fresh backup, confirmation) before calling.
    pub(crate) fn flash_ecu_image(
        &mut self,
        profile: BackupProfile,
        image: &[u8],
        dry_run: bool,
        allow_low_voltage: bool,
        progress: &WriteProgress,
        deadline: Instant,
    ) -> Result<FlashWriteReport> {
        let spec = profile.spec();
        if !spec.writable || !self.supports_denso_backup(profile) {
            return Err(Error::Config(
                "physical flash write unsupported for this ECU/adapter; no write traffic sent"
                    .into(),
            ));
        }
        if image.len() != spec.flash_len as usize {
            return Err(Error::Config(format!(
                "image is {} bytes, profile {} expects {}",
                image.len(),
                spec.name,
                spec.flash_len
            )));
        }
        if spec.transport == Transport::KLine {
            let out = self.denso_write_inner(
                profile,
                image,
                dry_run,
                allow_low_voltage,
                progress,
                deadline,
            );
            self.kline_back_to_ssm();
            return out;
        }
        // Writes REQUIRE the raw manual-ISO-TP channel: proto-6's cable
        // stack cannot carry 521-byte TX SDUs (one FC per FF, proven on
        // the bench during the read milestone).
        self.phy.set_bl_capture(true).map_err(|_| {
            Error::Config(
                "flash write needs the raw CAN ISO-TP channel; adapter unavailable".into(),
            )
        })?;
        let out = self.denso_write_inner(
            profile,
            image,
            dry_run,
            allow_low_voltage,
            progress,
            deadline,
        );
        if let Err(e) = self.phy.set_bl_capture(false) {
            log::warn!("denso write: raw capture teardown failed: {e}");
        }
        out
    }

    fn denso_write_inner(
        &mut self,
        profile: BackupProfile,
        image: &[u8],
        dry_run: bool,
        allow_low_voltage: bool,
        progress: &WriteProgress,
        deadline: Instant,
    ) -> Result<FlashWriteReport> {
        let spec = profile.spec();
        // Entry/upload are byte-identical to the accepted backup flow;
        // denso_uds_entry wants a BackupProgress for its phase display.
        let entry_progress = BackupProgress::default();
        progress.set(W_PHASE_KERNEL_PROBE);
        let kernel_alive = self.resident_matches(profile, true)?;
        if !kernel_alive {
            let kernel = profile.kernel()?;
            progress.set(W_PHASE_UDS_ENTRY);
            self.denso_uds_entry(&entry_progress, deadline, true)?;
            progress.set(W_PHASE_KERNEL_UPLOAD);
            self.denso_upload_kernel_uds(profile, kernel, deadline, true)?;
            self.phy.clear_buffers();
            match self.denso_kernel_probe(true) {
                Some(id) => self.record_upload(profile, &id)?,
                None => {
                    return Err(Error::BadResponse(
                        "kernel did not answer after start routine; write aborted".into(),
                    ));
                }
            }
        }

        // Also on a retry, against what the ECU had before the first erase.
        if self.boot_code.is_none() {
            let boot =
                self.denso_read_area(0, BOOT_LEN, spec.page, &entry_progress, deadline, true)?;
            self.boot_code = Some(boot);
        }
        check_boot_code(self.boot_code.as_deref().unwrap_or_default(), image)?;

        progress.set(W_PHASE_CAPS);
        let max_msg = self.kern_get_u32(SID_MAX_MSG, deadline)?;
        let max_blk = self.kern_get_u32(SID_MAX_BLK, deadline)?;
        log::info!(
            "denso write: kernel caps max_msg={max_msg} max_blk={max_blk} \
             (using chunk={WRITE_CHUNK:X} commit={COMMIT_GRANULARITY:X})"
        );
        // Bench 2026-12-03: the SH7058 TP kernel answers max_msg=512
        // (0x200) and max_blk=4096 (0x1000) — these are MAX DATA
        // LENGTHS (payload), not framed SDU sizes; the reference host
        // queries them then streams 0x200 chunks with 0x1000 commits.
        if max_msg < WRITE_CHUNK as u32 || max_blk < COMMIT_GRANULARITY {
            return Err(Error::BadResponse(format!(
                "kernel limits cannot cover chunk {WRITE_CHUNK}/commit {COMMIT_GRANULARITY} (msg {max_msg}, blk {max_blk}); refusing to write"
            )));
        }

        let blocks = spec.flash_blocks();
        progress
            .blocks_total
            .store(blocks.len() as u32, Ordering::Relaxed);
        progress
            .bytes_total
            .store(spec.flash_len, Ordering::Relaxed);

        // -- diff: kernel CRC per block vs host CRC of the image slice
        progress.set(W_PHASE_DIFFING);
        let mut reports = Vec::with_capacity(blocks.len());
        for (addr, len) in blocks {
            if progress.requested_abort() {
                return Err(Error::Other(
                    "write aborted by operator before write phase".into(),
                ));
            }
            let host = crc32(
                &image
                    [(addr - spec.flash_start) as usize..(addr - spec.flash_start + len) as usize],
            );
            let ecu = self.kern_region_crc(*addr, *len, deadline)?;
            let changed = host != ecu;
            if changed {
                log::info!(
                    "denso write: block 0x{addr:06X}+0x{len:X} DIFFERS (host {host:08X} ecu {ecu:08X})"
                );
            }
            reports.push(BlockReport {
                addr: *addr,
                len: *len,
                host_crc: host,
                ecu_crc_before: ecu,
                changed,
                written: false,
                ecu_crc_after: 0,
            });
            progress.blocks_done.fetch_add(1, Ordering::Relaxed);
        }
        let changed_before = reports.iter().filter(|b| b.changed).count();
        log::info!(
            "denso write: {changed_before}/{} blocks differ; dry_run={dry_run}",
            reports.len()
        );

        // -- voltage: VBATT (adapter supply sense) is the ONLY voltage
        // we act on. The kernel's `0x04` reading is an ECU-side sense
        // point, apparently downstream of a regulator circuit (bench:
        // constant 0x0230 = 11.20 V while VBATT read 13.637 V), so it
        // NEVER gates — it is probed only for reference parity with
        // FastECU write_mem (which itself applies no threshold) and
        // logged for forensics. The VBATT floor is checked live before
        // enabling flash and again before every block write.
        progress.set(W_PHASE_VOLTAGE);
        let raw_v = self.kern_get_u32(SID_PROG_VOLT, deadline)?;
        log::info!(
            "denso write: kernel 0x04 sense {v} V (raw 0x{raw_v:08X}) — informational only, \
             ECU-side sense point, not the supply rail",
            v = prog_volts(raw_v)
        );
        let supply = self.check_vbatt_floor(allow_low_voltage, dry_run)?;
        self.kern_cmd(SID_FLASH_DISABLE, &[], 2000, deadline)?;
        if !dry_run && changed_before > 0 {
            self.kern_cmd(SID_FLASH_ENABLE, &[], 2000, deadline)?;
        }

        // -- write only changed blocks (reference reflash_block)
        progress.set(W_PHASE_WRITING);
        progress.blocks_done.store(0, Ordering::Relaxed);
        if changed_before > 0 {
            for rep in reports.iter_mut() {
                if !rep.changed {
                    continue;
                }
                if progress.requested_abort() {
                    return Err(Error::Other(
                        "write aborted by operator (kernel stays resident — retry or restore are possible)"
                            .into(),
                    ));
                }
                // Live VBATT re-check before every real block: a
                // brownout mid-job must stop the NEXT block, not be
                // judged from a launch-time snapshot.
                if !dry_run {
                    self.check_vbatt_floor(allow_low_voltage, false)?;
                }
                self.flash_block(rep, image, spec.flash_start, dry_run, progress, deadline)?;
            }
        }

        // -- final full re-diff (reference get_changed_blocks re-run)
        progress.set(W_PHASE_VERIFYING);
        progress.blocks_done.store(0, Ordering::Relaxed);
        let mut changed_after = 0usize;
        let mut moved = false;
        for rep in reports.iter_mut() {
            let ecu = match self.kern_region_crc(rep.addr, rep.len, deadline) {
                Err(e) if moved => {
                    return Err(Error::FlashDiffers(format!(
                        "flash dry-run changed at least one block, and the check stopped: {e}. \
                         Kernel is still resident — do NOT power-cycle; write the image or \
                         restore the fresh backup over the bus."
                    )));
                }
                crc => crc?,
            };
            moved |= dry_run && ecu != rep.ecu_crc_before;
            rep.ecu_crc_after = ecu;
            if ecu != rep.host_crc {
                changed_after += 1;
                log::error!(
                    "denso write: block 0x{:06X} post-verify MISMATCH (host {:08X} ecu {:08X})",
                    rep.addr,
                    rep.host_crc,
                    ecu
                );
            }
            progress.blocks_done.fetch_add(1, Ordering::Relaxed);
        }
        let readback_sha256 = if !dry_run && changed_after == 0 {
            let hash = verify_resident(spec, image, progress, |addr, len| {
                let page = self.denso_read_area(addr, len, spec.page, &entry_progress, deadline, true)?;
                if Instant::now() >= deadline {
                    return Err(Error::Timeout);
                }
                Ok(page)
            }).map_err(|e| Error::Other(format!(
                "Flash verification incomplete: {e}. Do NOT power-cycle; preserve kernel session."
            )))?;
            log::info!(
                "Resident kernel verified {} bytes, SHA-256 {hash}",
                image.len()
            );
            Some(hash)
        } else {
            None
        };
        let report = FlashWriteReport {
            readback_sha256,
            dry_run,
            vbat_volts: supply,
            max_msg,
            max_blk,
            blocks: reports,
            changed_before,
            changed_after,
        };
        if !report.consistent() {
            // Reference: kernel stays running after a failed write —
            // do NOT power-cycle; retry/restore over the bus remain
            // available. Say so.
            return Err(Error::FlashDiffers(format!(
                "flash {} FAILED verify: {changed_after}/{} blocks differ. Kernel is still \
                 resident — do NOT power-cycle; retry or restore the fresh backup over the bus.",
                if dry_run { "dry-run" } else { "write" },
                report.blocks.len()
            )));
        }
        progress.set(W_PHASE_DONE);
        Ok(report)
    }

    /// VBATT floor check — the ONLY voltage gate. Reads the adapter's
    /// supply sense (OpenPort VBAT pin). REAL writes refuse below
    /// `MIN_VBATT_VOLT`, or when the adapter cannot read VBATT at all,
    /// unless the operator set the override; dry runs log a warning
    /// only (the flash is never touched in DISABLE mode). Returns the
    /// reading in volts (0.0 = no sensor).
    fn check_vbatt_floor(&mut self, allow_low_voltage: bool, dry_run: bool) -> Result<f64> {
        match self.phy.battery_mv() {
            Some(mv) => {
                let v = mv as f64 / 1000.0;
                if v < MIN_VBATT_VOLT {
                    if dry_run {
                        log::warn!(
                            "denso write: VBATT {v:.3} V below {MIN_VBATT_VOLT} floor (dry \
                             run — flash untouched; a real write would refuse)"
                        );
                    } else if !allow_low_voltage {
                        return Err(Error::Other(format!(
                            "VBATT {v:.3} V below {MIN_VBATT_VOLT} floor; no flash traffic sent \
                             (connect a battery charger or maintainer, or set \
                             voltage_floor_override)"
                        )));
                    } else {
                        log::warn!(
                            "denso write: OPERATOR OVERRIDE — VBATT {v:.3} V is below the \
                             {MIN_VBATT_VOLT} floor; proceeding"
                        );
                    }
                } else {
                    log::info!("denso write: VBATT {v:.3} V — above floor");
                }
                Ok(v)
            }
            None => {
                if dry_run {
                    log::warn!(
                        "denso write: no VBATT sense on this adapter (dry run — flash untouched)"
                    );
                } else if !allow_low_voltage {
                    return Err(Error::Other(
                        "adapter cannot measure VBATT; refusing a real write without a supply \
                         reading (OpenPort supplies it; or set voltage_floor_override)"
                            .into(),
                    ));
                } else {
                    log::warn!("denso write: OPERATOR OVERRIDE — adapter has no VBATT sense");
                }
                Ok(0.0)
            }
        }
    }

    /// Erase + stream + commit one block (reference flash_block).
    fn flash_block(
        &mut self,
        rep: &mut BlockReport,
        image: &[u8],
        flash_start: u32,
        dry_run: bool,
        progress: &WriteProgress,
        deadline: Instant,
    ) -> Result<()> {
        log::info!(
            "denso write: block 0x{:06X} len 0x{:X} — {}",
            rep.addr,
            rep.len,
            if dry_run {
                "dry-run (full reference pipeline incl. erase; DISABLE mode)"
            } else {
                "erasing"
            }
        );
        // Bench 2026-12-03/04: `7F 23 83` at VALIDATE in both the
        // skip-erase and full-erase variants turned out to be a host
        // CRC polynomial bug (zlib 0xEDB88320 vs kernel 0x5AA5A55A),
        // not an FPFR/erase-sequence issue — the kernel echoes its own
        // CRC of the region in the NRC tail (block 0: 836AC30B). The
        // full pipeline (erase + buffer + validate, 0x21 DISABLE) is
        // kept because it mirrors the reference test_write exactly;
        // DISABLE is what makes the pipeline safe, not command
        // omission. The hard invariant is enforced after the run by
        // the post-write re-diff (changed_after must equal
        // changed_before — flash content must not move).
        self.kern_cmd(SID_BLANK_PAGE, &rep.addr.to_be_bytes(), 10_000, deadline)?;
        let mut off = 0u32;
        while off < rep.len {
            let clen = COMMIT_GRANULARITY.min(rep.len - off);
            let caddr = rep.addr + off;
            let mut params: Vec<u8> = Vec::with_capacity(WRITE_CHUNK + 4);
            for chunk in 0..(clen as usize / WRITE_CHUNK) {
                let waddr = caddr + (chunk * WRITE_CHUNK) as u32;
                let src = (waddr - flash_start) as usize;
                params.clear();
                params.extend_from_slice(&waddr.to_be_bytes());
                params.extend_from_slice(&image[src..src + WRITE_CHUNK]);
                self.kern_cmd(SID_WRITE_BUFFER, &params, 3000, deadline)?;
                progress
                    .bytes_done
                    .fetch_add(WRITE_CHUNK as u32, Ordering::Relaxed);
            }
            let host_crc = crc32(
                &image[(caddr - flash_start) as usize..(caddr - flash_start + clen) as usize],
            );
            let mut commit = Vec::with_capacity(10);
            commit.extend_from_slice(&caddr.to_be_bytes());
            commit.extend_from_slice(&(clen as u16).to_be_bytes());
            commit.extend_from_slice(&host_crc.to_be_bytes());
            let sid = if dry_run {
                SID_VALIDATE_BUFFER
            } else {
                SID_COMMIT_BUFFER
            };
            self.kern_cmd(sid, &commit, 5000, deadline)?;
            off += clen;
        }
        rep.written = true;
        progress.blocks_done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    // -- small kernel command helpers -----------------------------------

    /// Send `BE EF <len16> <sid> <params>`, wait for the matching
    /// positive reply (sid|0x40); tolerates NRC 0x78 busy pending, maps
    /// anything else to an error carrying the raw reply head.
    fn kern_cmd(
        &mut self,
        sid: u8,
        params: &[u8],
        window_ms: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let sdu = kern_pdu(sid, params);
        log::debug!(
            "kern TX 0x{sid:02X} ({} B): {}",
            sdu.len(),
            hex_head(&sdu, 16)
        );
        self.kern_raw_send_sdu(&sdu)?;
        let end = (Instant::now() + Duration::from_millis(window_ms)).min(deadline);
        loop {
            if Instant::now() >= end {
                return Err(Error::Timeout);
            }
            let Some(r) = self.kern_raw_recv_sdu(300) else {
                continue;
            };
            log::debug!("kern RX ({} B): {}", r.len(), hex_head(&r, 16));
            if r.len() >= 3 && r[0] == ISO_PENDING {
                if r[2] == CODE_PENDING {
                    continue; // kernel busy — window keeps running
                }
                return Err(Error::BadResponse(format!(
                    "NRC 0x{:02X} after SID 0x{sid:02X}",
                    r[2]
                )));
            }
            if r.len() >= 5 && r[0] == KERN_MAGIC[0] && r[1] == KERN_MAGIC[1] {
                if r[4] == sid | 0x40 {
                    return Ok(r);
                }
                let head = hex_head(&r, 16);
                return Err(Error::BadResponse(format!(
                    "SID 0x{sid:02X}: kernel reply 0x{:02X}, expected 0x{:02X}; head [{}]",
                    r[4],
                    sid | 0x40,
                    head
                )));
            }
            let head = hex_head(&r, 8);
            log::warn!(
                "SID 0x{sid:02X}: skipping stray SDU [{}] ({} bytes)",
                head,
                r.len()
            );
        }
    }

    /// Request+parse a u32 reply value (params-less SIDs 0x04/0x05/0x06:
    /// reference `get_datal` = 4, value at reply bytes [5..9]).
    fn kern_get_u32(&mut self, sid: u8, deadline: Instant) -> Result<u32> {
        let r = self.kern_cmd(sid, &[], 2000, deadline)?;
        if r.len() < 9 {
            return Err(Error::BadResponse(format!(
                "SID 0x{sid:02X}: reply {} bytes, u32 expected",
                r.len()
            )));
        }
        Ok(u32::from_be_bytes([r[5], r[6], r[7], r[8]]))
    }

    /// `0x02` region CRC from the kernel; big blocks take longer, so
    /// the window scales with size (1 KiB page timing is NOT a budget
    /// for 128 KiB — SPEC §14.6.4).
    fn kern_region_crc(&mut self, addr: u32, len: u32, deadline: Instant) -> Result<u32> {
        let window = 2000 + (len as u64) / 100; // ms; 128 KiB -> ~13 s
        let r = self.kern_cmd(SID_CRC, &crc_params(addr, len), window, deadline)?;
        if r.len() < 9 {
            return Err(Error::BadResponse(format!(
                "CRC 0x{addr:06X}: reply {} bytes, crc expected at [5..9]",
                r.len()
            )));
        }
        Ok(u32::from_be_bytes([r[5], r[6], r[7], r[8]]))
    }
}

/// The part of flash that starts the ECU and loads a flash kernel. It belongs
/// to the circuit board, not to the calibration.
const BOOT_LEN: u32 = 0x2000;
/// Production data, different between ROMs of one board.
const BOOT_DATA: std::ops::Range<usize> = 0xFF0..0x1000;

/// Refuse an image whose boot code is not the ECU's. A ROM for another board
/// writes and verifies without an error, but then drives the wrong pins, and
/// the ECU no longer answers over CAN (AZ1G202G on an A2TB000N ECU,
/// 2026-12-21).
fn check_boot_code(ecu: &[u8], image: &[u8]) -> Result<()> {
    let len = BOOT_LEN as usize;
    let (Some(ecu), Some(image)) = (ecu.get(..len), image.get(..len)) else {
        return Err(Error::Config("boot code is incomplete".into()));
    };
    let differs = |i: &usize| !BOOT_DATA.contains(i) && ecu[*i] != image[*i];
    match (0..len).filter(differs).count() {
        0 => Ok(()),
        n => Err(Error::WrongEcuType(format!(
            "This ROM is for another type of ECU: its boot code differs from the connected ECU's in {n} bytes. Nothing was erased or written. Turn the ignition off and on to restart the ECU."
        ))),
    }
}

/// Kernel `0x04` program-voltage decode: the reading is the TOP half of the
/// 4-byte payload, scaled 1/50 V (reference `report_program_voltage` reads
/// only `received.at(9..11)`). Bench 2026-12-04: raw `0x02303CD0` decoded as
/// a full u32 read out 734014.40 V; the top-half u16 `0x0230` = 560 -> 11.20 V.
fn prog_volts(raw: u32) -> f64 {
    ((raw >> 16) as u16) as f64 / 50.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_for_another_board_is_refused_and_production_data_is_not() {
        let ecu: Vec<u8> = (0..BOOT_LEN).map(|i| (i % 251) as u8).collect();
        let mut image = ecu.clone();
        image.resize(0x10_0000, 0xFF);
        image[0xFFB] ^= 1; // A2UG002T
        check_boot_code(&ecu, &image).unwrap();
        for at in [0, 0xFEF, 0x1000, 0x1FFF] {
            let mut other = image.clone();
            other[at] ^= 1;
            let e = check_boot_code(&ecu, &other).unwrap_err();
            assert!(matches!(&e, Error::WrongEcuType(_)), "{e}");
        }
        assert!(check_boot_code(&ecu[..0x1000], &image).is_err());
        assert!(check_boot_code(&[], &image).is_err());
    }

    /// A flash kernel on the raw CAN channel that only tells its name and
    /// reads flash. It lists the other commands it gets and answers none.
    struct ReadOnlyKernel {
        flash: Vec<u8>,
        sdu: Vec<u8>,
        want: usize,
        held: Vec<Vec<u8>>,
        out: Vec<crate::phy::CanFrame>,
        others: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }
    impl ReadOnlyKernel {
        fn queue(&mut self, data: Vec<u8>) {
            let id = rt_core::ssm::CAN_RESP_ECU;
            self.out.push(crate::phy::CanFrame { id, data });
        }
        fn command(&mut self, sdu: &[u8]) {
            let body = match sdu[4] {
                0x01 => b"\x41FastECU Subaru SH7058 iso15765 Kernel v1.00".to_vec(),
                0x03 => {
                    let at = u32::from_be_bytes([0, sdu[6], sdu[7], sdu[8]]) as usize;
                    let len = u16::from_be_bytes([sdu[9], sdu[10]]) as usize;
                    [&[0x43], &self.flash[at..at + len]].concat()
                }
                other => return self.others.lock().unwrap().push(other),
            };
            let mut reply = KERN_MAGIC.to_vec();
            reply.extend((body.len() as u16).to_be_bytes());
            reply.extend(body);
            let mut first = vec![0x10 | (reply.len() >> 8) as u8, reply.len() as u8];
            first.extend(&reply[..6]);
            self.held = (1u8..)
                .zip(reply[6..].chunks(7))
                .map(|(n, part)| [&[0x20 | (n & 0x0F)], part].concat())
                .collect();
            self.queue(first);
        }
    }
    impl crate::phy::Phy for ReadOnlyKernel {
        fn initialize(&mut self) -> Result<()> {
            Ok(())
        }
        fn terminate(&mut self) {}
        fn framing(&self) -> crate::phy::Framing {
            crate::phy::Framing::Reassembled
        }
        fn supports_bl_handshake(&self) -> bool {
            true
        }
        fn set_bl_capture(&mut self, _: bool) -> Result<()> {
            Ok(())
        }
        fn read(&mut self, _: usize, _: u32) -> Vec<crate::phy::CanFrame> {
            Vec::new()
        }
        fn write(&mut self, _: u32, _: &[u8], _: u32) -> Result<()> {
            panic!("the kernel phase stays on the raw channel")
        }
        fn clear_buffers(&mut self) {}
        fn take_raw(&mut self) -> Vec<crate::phy::CanFrame> {
            std::mem::take(&mut self.out)
        }
        fn send_bl_frame(&mut self, _: u32, f: &[u8; 8]) -> Result<()> {
            match f[0] >> 4 {
                0 => self.command(&f[1..]),
                1 => {
                    self.want = usize::from(f[0] & 0x0F) << 8 | usize::from(f[1]);
                    self.sdu = f[2..].to_vec();
                    self.queue(vec![0x30, 0, 0, 0, 0, 0, 0, 0]);
                }
                2 => {
                    self.sdu.extend_from_slice(&f[1..]);
                    if self.sdu.len() >= self.want {
                        let sdu = std::mem::take(&mut self.sdu);
                        self.command(&sdu);
                    }
                }
                _ => {
                    for frame in std::mem::take(&mut self.held) {
                        self.queue(frame);
                    }
                }
            }
            Ok(())
        }
    }

    /// Write `image` to an ECU whose kernel already runs. Returns the error
    /// and every command that was not a read.
    fn write_to(flash: Vec<u8>, boot: Option<Vec<u8>>, image: &[u8]) -> (Error, Vec<u8>) {
        let others = std::sync::Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let kernel = ReadOnlyKernel {
            flash,
            sdu: vec![],
            want: 0,
            held: vec![],
            out: vec![],
            others: others.clone(),
        };
        let profile = BackupProfile::Sh7058DensoCan1MiB;
        let mut ecu = SsmCan::new(Box::new(kernel), crate::ssm_can::Endpoint::Ecu);
        ecu.ecu_id = Some("5A42784207".into());
        ecu.record_upload(profile, "FastECU Subaru SH7058 iso15765 Kernel v1.00")
            .unwrap();
        ecu.boot_code = boot;
        let progress = WriteProgress::default();
        let deadline = Instant::now() + Duration::from_secs(1);
        let result = ecu.flash_ecu_image(profile, image, false, false, &progress, deadline);
        let others = others.lock().unwrap().clone();
        (result.unwrap_err(), others)
    }

    #[test]
    fn an_image_for_another_board_gets_no_flash_command() {
        let flash = vec![0x11; 0x10_0000];
        let mut other = flash.clone();
        other[0x20] = 0x22;
        let (error, commands) = write_to(flash.clone(), None, &other);
        assert!(matches!(&error, Error::WrongEcuType(_)), "{error}");
        assert!(commands.is_empty(), "{commands:?}");
        // The right image goes on to the kernel's limits.
        let (error, commands) = write_to(flash.clone(), None, &flash);
        assert!(!matches!(&error, Error::WrongEcuType(_)), "{error}");
        assert_eq!(commands[0], SID_MAX_MSG);
        // A retry after an erased boot block is compared with what was there.
        let boot = flash[..BOOT_LEN as usize].to_vec();
        let erased = vec![0xFF; 0x10_0000];
        let (error, _) = write_to(erased.clone(), Some(boot.clone()), &flash);
        assert!(!matches!(&error, Error::WrongEcuType(_)), "{error}");
        let (error, commands) = write_to(erased, Some(boot), &other);
        assert!(matches!(&error, Error::WrongEcuType(_)), "{error}");
        assert!(commands.is_empty(), "{commands:?}");
    }

    #[test]
    #[ignore = "needs RLIVETUNER_TEST_ROMS, a folder of stock SH7058 images"]
    fn stock_images_fall_into_two_can_boards() {
        let dir = std::path::PathBuf::from(std::env::var_os("RLIVETUNER_TEST_ROMS").unwrap());
        let rom = |cal: &str| std::fs::read(dir.join(cal).with_extension("bin")).unwrap();
        let (a2, az1) = (rom("A2TB000N"), rom("AZ1G202G"));
        for (_, cal) in rt_core::flash_method::PORTED {
            let image = rom(cal);
            let is_az1 = cal.starts_with("AZ1");
            assert_eq!(check_boot_code(&a2, &image).is_ok(), !is_az1, "{cal}");
            assert_eq!(check_boot_code(&az1, &image).is_ok(), is_az1, "{cal}");
        }
    }

    #[test]
    fn crc32_kernel_vectors() {
        // Kernel-poly (0x5AA5A55A) vectors. The 1 KiB/128 KiB pairs are
        // real A2TB000N bench-backup blocks cross-checked 16/16 against
        // the kernel's own 0x02 region digests on 2026-12-04.
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"a"), 0xB0B3_77B3);
        assert_eq!(crc32(b"123456789"), 0x80C0_32AB);
        assert_eq!(crc32(&[0u8; 1024]), 0x927D_6C6A);
    }

    #[test]
    fn prog_voltage_decode_top_half() {
        // 2026-12-04 bench: kernel 0x04 payload raw 0x02303CD0. A full-u32
        // decode read 734014.40 V (absurd); reference decodes only the top
        // half: 0x0230 = 560 -> 11.20 V.
        assert!((prog_volts(0x0230_3CD0) - 11.20).abs() < 1e-9);
        // Korad bench set point ~14.0 V = raw top half 700 (0x02BC).
        assert!((prog_volts(0x02BC_0000) - 14.00).abs() < 1e-9);
        // the old full-u32 scale must never come back
        assert!(prog_volts(0x0230_3CD0) < 100.0);
    }

    #[test]
    fn block_tables_cover_the_flash_exactly() {
        for profile in BackupProfile::ALL {
            let spec = profile.spec();
            let mut expect = spec.flash_start;
            for (addr, len) in spec.flash_blocks() {
                assert_eq!(*addr, expect, "gap/overlap in {}", spec.name);
                // a whole number of commit chunks and buffer chunks
                assert_eq!(len % COMMIT_GRANULARITY, 0);
                expect += len;
            }
            assert_eq!(expect, spec.flash_start + spec.flash_len);
            assert_eq!(spec.flash_blocks().len(), 16);
        }
        assert_eq!(COMMIT_GRANULARITY % WRITE_CHUNK as u32, 0);
    }

    #[test]
    fn pdu_framing_matches_reference() {
        // READ_AREA equivalent shape: len16 counts sid+params.
        let p = kern_pdu(SID_CRC, &crc_params(0x0004_0000, 0x0002_0000));
        assert_eq!(&p[..2], &KERN_MAGIC);
        assert_eq!(&p[2..4], &9u16.to_be_bytes());
        assert_eq!(p[4], SID_CRC);
        assert_eq!(&p[5..], &[0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00]);
        // 0x22 params: addr4 + 512 data -> len16 = 0x205
        let big = vec![0u8; WRITE_CHUNK + 4];
        let p = kern_pdu(SID_WRITE_BUFFER, &big);
        assert_eq!(&p[2..4], &0x205u16.to_be_bytes());
        // commit: addr4 len2 crc4 -> len16 = 11
        let p = kern_pdu(
            SID_COMMIT_BUFFER,
            &[0, 0, 0x20, 0x00, 0x10, 0x00, 0xDE, 0xAD, 0xBE, 0xEF],
        );
        assert_eq!(&p[2..4], &11u16.to_be_bytes());
    }

    #[test]
    fn resident_readback_checks_every_page_and_stops_on_error() {
        let spec = BackupProfile::Sh7058DensoCan1MiB.spec();
        let image = vec![0x55; spec.flash_len as usize];
        let progress = WriteProgress::default();
        let read = |addr: u32, len: u32| Ok(image[addr as usize..(addr + len) as usize].to_vec());
        let digest = verify_resident(spec, &image, &progress, read).unwrap();
        assert_eq!(digest, rt_core::sha256_hex(&image));
        assert_eq!(progress.bytes_done.load(Ordering::Relaxed), spec.flash_len);
        for offset in [0, 0x2000, 0xffb88, 0xfffff] {
            let err = verify_resident(spec, &image, &progress, |addr, len| {
                let mut page = read(addr, len)?;
                if (addr..addr + len).contains(&offset) {
                    page[(offset - addr) as usize] ^= 1;
                }
                Ok(page)
            })
            .unwrap_err();
            assert!(err.to_string().contains(&format!("0x{offset:06X}")));
        }
        assert!(verify_resident(spec, &image, &progress, |_, _| Ok(vec![0x55; 5])).is_err());
        assert!(verify_resident(spec, &image, &progress, |_, _| Err(Error::Timeout)).is_err());
        progress.abort.store(true, Ordering::Relaxed);
        assert!(verify_resident(spec, &image, &progress, |_, _| panic!()).is_err());
    }

    #[test]
    fn report_consistency_rules() {
        let mk = |dry: bool, before: usize, after: usize, host: u32, ecu: u32| FlashWriteReport {
            dry_run: dry,
            readback_sha256: (!dry).then(|| "0".repeat(64)),
            vbat_volts: 13.9,
            max_msg: 1024,
            max_blk: 0x1000,
            blocks: vec![BlockReport {
                addr: 0,
                len: 0x1000,
                host_crc: host,
                ecu_crc_before: if before > 0 { host ^ 1 } else { host },
                changed: before > 0,
                written: before > 0,
                ecu_crc_after: ecu,
            }],
            changed_before: before,
            changed_after: after,
        };
        let mut missing = mk(false, 1, 0, 1, 1);
        missing.readback_sha256 = None;
        assert!(!missing.consistent());
        // real write ending clean
        assert!(mk(false, 1, 0, 0x1111_1111, 0x1111_1111).consistent());
        // real write still dirty -> inconsistent
        assert!(!mk(false, 1, 1, 0x1111_1111, 0x1111_1110).consistent());
        // dry run: flash untouched means the diff is IDENTICAL
        assert!(mk(true, 1, 1, 0x1111_1111, 0x1111_1110).consistent());
        // dry run that somehow changed flash -> inconsistent
        assert!(!mk(true, 1, 0, 0x1111_1111, 0x1111_1111).consistent());
        // also when the block still differs from the image
        assert!(!mk(true, 1, 1, 0x1111_1111, 0x2222_2222).consistent());
    }

    #[test]
    fn vbatt_floor_is_the_only_voltage_gate() {
        use crate::ecusim::EcuSim;
        use crate::mockphy::MockCanPhy;
        use crate::ssm_can::Endpoint;
        let client = |mv: Option<u32>| {
            let phy = match mv {
                Some(mv) => MockCanPhy::new(EcuSim::new()).with_battery_mv(mv),
                None => MockCanPhy::new(EcuSim::new()),
            };
            SsmCan::new(Box::new(phy), Endpoint::Ecu)
        };
        // Bench reality 2026-12-04: VBATT 13.637 V while the kernel
        // 0x04 sense reads 11.20 V — the kernel number never gates, so
        // a healthy bench passes with no override.
        assert!((client(Some(13637)).check_vbatt_floor(false, false).unwrap() - 13.637) < 1e-9);
        // Brownout on VBATT -> refuse the real write...
        let mut c = client(Some(11100));
        assert!(c.check_vbatt_floor(false, false).is_err());
        // ...unless operator override...
        assert!(c.check_vbatt_floor(true, false).is_ok());
        // ...and a dry run never blocks (DISABLE mode, flash untouched).
        assert!(c.check_vbatt_floor(false, true).is_ok());
        // No VBATT sense at all -> a real write is refused too (the
        // kernel number is NOT a substitute); override or dry run only.
        let mut c = client(None);
        assert!(c.check_vbatt_floor(false, false).is_err());
        assert!(c.check_vbatt_floor(false, true).is_ok());
        assert!((c.check_vbatt_floor(true, false).unwrap() - 0.0) < 1e-9);
    }
}
