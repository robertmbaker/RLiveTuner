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

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};

use super::SsmCan;
use super::denso_backup::{BackupProgress, BackupProfile, DensoSpec, KERN_MAGIC};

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
            c = if c & 1 != 0 { 0x5AA5_A55A ^ (c >> 1) } else { c >> 1 };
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
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

impl FlashWriteReport {
    /// True when the attempt is fully consistent: dry-run leaves the
    /// changed set identical; a real write ends with zero changes.
    pub fn consistent(&self) -> bool {
        if self.dry_run {
            self.changed_after == self.changed_before
                && self
                    .blocks
                    .iter()
                    .all(|b| b.changed == (b.ecu_crc_after != b.host_crc))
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

/// Hex preview for log lines: first `n` bytes, space separated.
fn hex_head(bytes: &[u8], n: usize) -> String {
    bytes
        .iter()
        .take(n)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `0x02` region-CRC request params: addr4 then 0x00 + len3 (reference
/// `check_romcrc`).
fn crc_params(addr: u32, len: u32) -> [u8; 8] {
    let a = addr.to_be_bytes();
    let l = len.to_be_bytes();
    [a[0], a[1], a[2], a[3], 0x00, l[1], l[2], l[3]]
}

impl SsmCan {
    /// Capability only: the physical flash-write profile for this
    /// client (PHY raw-CAN capable + identified ECU on a WRITABLE
    /// profile). Touches no bus state.
    pub fn denso_write_profile(&self) -> Option<&'static DensoSpec> {
        let spec = self.denso_backup_profile()?;
        if spec.writable {
            Some(spec)
        } else {
            None
        }
    }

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
        // Writes REQUIRE the raw manual-ISO-TP channel: proto-6's cable
        // stack cannot carry 521-byte TX SDUs (one FC per FF, proven on
        // the bench during the read milestone).
        self.phy.set_bl_capture(true).map_err(|_| {
            Error::Config("flash write needs the raw CAN ISO-TP channel; adapter unavailable".into())
        })?;
        let out =
            self.denso_write_inner(profile, image, dry_run, allow_low_voltage, progress, deadline);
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
        let kernel_alive = self.denso_kernel_probe(true).is_some();
        if !kernel_alive {
            let kernel = profile.kernel()?;
            progress.set(W_PHASE_UDS_ENTRY);
            self.denso_uds_entry(&entry_progress, deadline, true)?;
            progress.set(W_PHASE_KERNEL_UPLOAD);
            self.denso_upload_kernel_uds(profile, kernel, deadline, true)?;
            self.phy.clear_buffers();
            match self.denso_kernel_probe(true) {
                Some(id) => log::info!("denso write: kernel launched, id: {id}"),
                None => {
                    return Err(Error::BadResponse(
                        "kernel did not answer after start routine; write aborted".into(),
                    ));
                }
            }
        }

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
                return Err(Error::Other("write aborted by operator before write phase".into()));
            }
            let host = crc32(&image[(addr - spec.flash_start) as usize
                ..(addr - spec.flash_start + len) as usize]);
            let ecu = self.kern_region_crc(*addr, *len, deadline)?;
            let changed = host != ecu;
            if changed {
                log::info!(
                    "denso write: block 0x{addr:06X}+0x{len:X} DIFFERS (host {host:08X} ecu {ecu:08X})"
                );
            }
            reports.push(BlockReport {
                addr:
                    *addr,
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
        for rep in reports.iter_mut() {
            let ecu = self.kern_region_crc(rep.addr, rep.len, deadline)?;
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
                let page = self.denso_read_area_raw(addr, len, spec.page, &entry_progress, deadline)?;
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
            return Err(Error::Other(format!(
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
                             (fix bench supply at the ECU connector, or set \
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
                         reading (OpenPort supplies it; or set voltage_floor_override)".into(),
                    ));
                } else {
                    log::warn!(
                        "denso write: OPERATOR OVERRIDE — adapter has no VBATT sense"
                    );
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
            if dry_run { "dry-run (full reference pipeline incl. erase; DISABLE mode)" } else { "erasing" }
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
                progress.bytes_done.fetch_add(WRITE_CHUNK as u32, Ordering::Relaxed);
            }
            let host_crc = crc32(
                &image[(caddr - flash_start) as usize..(caddr - flash_start + clen) as usize],
            );
            let mut commit = Vec::with_capacity(10);
            commit.extend_from_slice(&caddr.to_be_bytes());
            commit.extend_from_slice(&(clen as u16).to_be_bytes());
            commit.extend_from_slice(&host_crc.to_be_bytes());
            let sid = if dry_run { SID_VALIDATE_BUFFER } else { SID_COMMIT_BUFFER };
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
                let head: Vec<String> = r.iter().take(16).map(|b| format!("{b:02X}")).collect();
                return Err(Error::BadResponse(format!(
                    "SID 0x{sid:02X}: kernel reply 0x{:02X}, expected 0x{:02X}; head [{}]",
                    r[4],
                    sid | 0x40,
                    head.join(" ")
                )));
            }
            let head: Vec<String> = r.iter().take(8).map(|b| format!("{b:02X}")).collect();
            log::warn!(
                "SID 0x{sid:02X}: skipping stray SDU [{}] ({} bytes)",
                head.join(" "),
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

/// A2TB000N quad checksum rule (verified against the accepted bench
/// backup `a2tb000n-bench-20261203d.ecu-flash.bin` and MerpMod build
/// output): the u32 BE at 0xFFB88 must equal
/// `0x5AA5A55A − sum32BE(bytes 0x2000..=0xFFAF7)`.
pub const A2TB_CHECKSUM_STORE: usize = 0x000F_FB88;
pub const A2TB_CHECKSUM_SUM_START: usize = 0x2000;
pub const A2TB_CHECKSUM_SUM_END: usize = 0xFFAF_8; // exclusive
pub const A2TB_CHECKSUM_MAGIC: u32 = 0x5AA5_A55A;

/// Returns (ok, stored, required). A write of an image whose quad
/// checksum does not close is refused (SPEC §14.3): the ECU application
/// itself rejects a bad-checksum cal, so writing one would brick the
/// running map until reflash.
pub fn a2tb_quad_checksum(image: &[u8]) -> Option<(bool, u32, u32)> {
    if image.len() < A2TB_CHECKSUM_STORE + 4 || image.len() < A2TB_CHECKSUM_SUM_END {
        return None;
    }
    let mut sum = 0u32;
    for a in (A2TB_CHECKSUM_SUM_START..A2TB_CHECKSUM_SUM_END).step_by(4) {
        sum = sum
            .wrapping_add(u32::from_be_bytes([
                image[a],
                image[a + 1],
                image[a + 2],
                image[a + 3],
            ]));
    }
    let required = A2TB_CHECKSUM_MAGIC.wrapping_sub(sum);
    let stored = u32::from_be_bytes([
        image[A2TB_CHECKSUM_STORE],
        image[A2TB_CHECKSUM_STORE + 1],
        image[A2TB_CHECKSUM_STORE + 2],
        image[A2TB_CHECKSUM_STORE + 3],
    ]);
    Some((stored == required, stored, required))
}

/// Checksum correction for edited ROMs: recompute and patch the quad
/// at `A2TB_CHECKSUM_STORE` in memory so the rule closes. Returns
/// (old_quad, new_quad) when a repair was applied; None when the image
/// already closes or is too small for the rule. The sum range ends at
/// `A2TB_CHECKSUM_SUM_END` (before the store at 0xFFB88), so one pass
/// suffices — never rewrite the on-disk file behind the caller's back;
/// repair the in-memory image and report the written-bytes hash.
pub fn a2tb_fix_quad_checksum(image: &mut [u8]) -> Option<(u32, u32)> {
    let (ok, stored, required) = a2tb_quad_checksum(image)?;
    if ok {
        return None;
    }
    image[A2TB_CHECKSUM_STORE..A2TB_CHECKSUM_STORE + 4].copy_from_slice(&required.to_be_bytes());
    debug_assert!(a2tb_quad_checksum(image).is_some_and(|(ok, _, _)| ok));
    Some((stored, required))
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
    fn a2tb_quad_rule_self_consistent() {
        let mut img = vec![0u8; 0x0010_0000];
        // some cal content below the store address
        for (i, b) in img
            .iter_mut()
            .enumerate()
            .take(A2TB_CHECKSUM_SUM_END)
            .skip(A2TB_CHECKSUM_SUM_START)
        {
            *b = (i * 7) as u8;
        }
        let (ok, stored, required) = a2tb_quad_checksum(&img).unwrap();
        assert!(!ok); // zeros at the store do not close the sum
        img[A2TB_CHECKSUM_STORE..A2TB_CHECKSUM_STORE + 4]
            .copy_from_slice(&required.to_be_bytes());
        let (ok, stored2, _) = a2tb_quad_checksum(&img).unwrap();
        assert!(ok, "stored {stored:08X} vs {stored2:08X}");
        // one flipped cal byte breaks it again
        img[0x3000] ^= 0xFF;
        let (ok, _, _) = a2tb_quad_checksum(&img).unwrap();
        assert!(!ok);
    }

    #[test]
    fn a2tb_fix_repairs_edited_images() {
        // Same edited-ROM scenario the write gate must repair: cal
        // edits close the image again in ONE pass because the store
        // (0xFFB88) sits above the summed range (..0xFFAF8).
        let mut img = vec![0u8; 0x0010_0000];
        for (i, b) in img.iter_mut().enumerate().skip(0x3000).take(0x90) {
            *b = (i * 13) as u8; // simulated table edit
        }
        assert!(!a2tb_quad_checksum(&img).unwrap().0);
        let (old, new) = a2tb_fix_quad_checksum(&mut img).unwrap();
        assert_ne!(old, new);
        assert!(a2tb_quad_checksum(&img).unwrap().0);
        // already-closed images get no pointless patch
        assert!(a2tb_fix_quad_checksum(&mut img).is_none());
        // too-small image: rule not applicable
        assert!(a2tb_fix_quad_checksum(&mut vec![0u8; 0x1000]).is_none());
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
    fn sh7058_block_table_covers_1mib_exactly() {
        let mut covered = 0u32;
        let mut expect = 0u32;
        for (addr, len) in SH7058_BLOCKS {
            assert_eq!(*addr, expect, "gap/overlap in block table");
            expect += len;
            covered += len;
        }
        assert_eq!(covered, 0x0010_0000);
        assert_eq!(SH7058_BLOCKS.len(), 16);
        // every block is a whole number of commit chunks and buffer chunks
        for (addr, len) in SH7058_BLOCKS {
            assert_eq!(len % COMMIT_GRANULARITY, 0);
            assert_eq!(COMMIT_GRANULARITY % WRITE_CHUNK as u32, 0);
            let _ = addr;
        }
    }

    #[test]
    fn pdu_framing_matches_reference() {
        // READ_AREA equivalent shape: len16 counts sid+params.
        let p = kern_pdu(SID_CRC, &crc_params(0x0004_0000, 0x0002_0000));
        assert_eq!(&p[..2], &KERN_MAGIC);
        assert_eq!(&p[2..4], &9u16.to_be_bytes());
        assert_eq!(p[4], SID_CRC);
        assert_eq!(
            &p[5..],
            &[0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00]
        );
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
        let mut image = vec![0x55; spec.flash_len as usize];
        a2tb_fix_quad_checksum(&mut image).unwrap();
        let progress = WriteProgress::default();
        let read = |addr: u32, len: u32| Ok(image[addr as usize..(addr + len) as usize].to_vec());
        let digest = verify_resident(spec, &image, &progress, read).unwrap();
        use sha2::{Digest, Sha256};
        let expected: String = Sha256::digest(&image)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(digest, expected);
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
