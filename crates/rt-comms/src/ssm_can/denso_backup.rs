// FastECU protocol adaptation by RLiveTuner contributors, 2026-12-02.
// Modified 2026-12-16 for external and bundled kernel selection.
// FastECU-derived portions remain under GNU GPL v3. No warranty.
// See LICENSES/GPL-3.0.txt and THIRD_PARTY.md.

//! Full ECU flash backup with a kernel in the RAM of the ECU. The protocol
//! below is the CAN one; `denso_kline` has what differs on K-Line.
//!
//! Protocol ported byte-for-byte from the proven open-source
//! implementations (FastECU `flash_ecu_subaru_denso_sh705x_densocan.cpp`
//! and ECUFlash's `subaru_denso_can32_sh705x` method):
//!
//! 1. probe: ask for the kernel id on the normal ISO15765 endpoint
//!    (0x7E0 -> 0x7E8). Only reuse the selected build uploaded by this client.
//! 2. Otherwise verify the selected image and load it into RAM over UDS.
//! 3. kernel phase: READ_AREA `BE EF 00 07 03 <pad> <addr24> <len16>`
//!    answers `BE EF <len16> 43 <page>` in 0x400-byte pages, ISO-TP
//!    NRC 0x78 (`7F 03 78`) means "still working, keep waiting".
//!
//! READ_AREA can read any address, but backup stays strictly inside the
//! profile's verified flash span. The host issues no flash programming
//! commands. After the kernel is running the application is suspended
//! until the ECU is power-cycled; the caller must reflect that.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};
use rt_core::flash_method::{self, Family};

use super::{SsmCan, denso_kline};
use crate::phy::Transport;

/// SHA-256 of the separately supplied ISO-TP kernel, proven on hardware.
pub const KERNEL_SH7058_SHA256: &str =
    "5fb9cb8973c6a3746e0e6a3afa328e9db57c66dd8d227ab3872cd2f80946b82e";

// Kernel-phase ISO15765 PDU framing: BE EF <len16> <sid> <params>.
pub(crate) const KERN_MAGIC: [u8; 2] = [0xBE, 0xEF];
const SID_KERNEL_ID: u8 = 0x01;
const RESP_KERNEL_ID: u8 = 0x41;
const SID_READ_AREA: u8 = 0x03;
const RESP_READ_AREA: u8 = 0x43;
const ISO_PENDING: u8 = 0x7F;
const CODE_PENDING: u8 = 0x78;

/// A flash layout, the kernel for it and the wire the kernel is loaded over.
/// `rt_core::flash_method` tells which ECU IDs they are for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupProfile {
    /// SH7058 over CAN with the separately installed FastECU kernel, the only
    /// one proven on hardware.
    Sh7058DensoCan1MiB,
    /// SH7058 over CAN with the bundled build. Never for a write or a restore.
    BundledSh7058Read,
    /// SH7058 over K-Line, bundled kernel.
    KLineSh7058,
    /// SH7055 over K-Line, bundled kernel.
    KLineSh7055,
}

/// The kernel that fits a detected ECU, picked without asking the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedKernel {
    /// For reading, and for writing unless `write_blocked`.
    pub profile: BackupProfile,
    /// Why this ECU can be read now but not written.
    pub write_blocked: Option<String>,
}

#[derive(Clone, Copy)]
pub struct DensoSpec {
    pub name: &'static str,
    pub flash_start: u32,
    pub flash_len: u32,
    pub page: u32,
    pub kernel_start: u32,
    pub transport: Transport,
    /// Flash WRITE eligibility (SPEC §14.3): true only for layouts
    /// whose block table and kernel command path are verified. Backup
    /// eligibility never implies writability.
    pub writable: bool,
    /// Flash block table used by the write pipeline (must tile
    /// flash_start..flash_start+flash_len exactly).
    pub blocks: &'static [(u32, u32)],
}

impl DensoSpec {
    pub fn flash_blocks(&self) -> &'static [(u32, u32)] {
        self.blocks
    }
}

impl BackupProfile {
    pub const NAME_SH7058: &'static str = "denso-can-sh7058-1m-v1";
    pub const BUNDLED_READ: &'static str = "denso-can-sh7058-1m-bundled-read";
    pub const NAME_KLINE_SH7058: &'static str = "denso-kline-sh7058-1m-v1";
    pub const NAME_KLINE_SH7055: &'static str = "denso-kline-sh7055-512k-v1";

    pub const ALL: [Self; 4] = [
        Self::Sh7058DensoCan1MiB,
        Self::BundledSh7058Read,
        Self::KLineSh7058,
        Self::KLineSh7055,
    ];

    /// Names of the profiles that can write, as tools list them.
    pub fn writable_names() -> Vec<&'static str> {
        let specs = Self::ALL.iter().map(BackupProfile::spec);
        specs.filter(|s| s.writable).map(|s| s.name).collect()
    }

    /// The profile that names an ECU of this kind.
    pub fn of(family: Family) -> Self {
        match family {
            Family::CanSh7058 => Self::Sh7058DensoCan1MiB,
            Family::KLineSh7058 => Self::KLineSh7058,
            Family::KLineSh7055 => Self::KLineSh7055,
        }
    }

    /// Whether this kernel fits the connected ECU. `detected` is the profile
    /// that the worker found for it.
    pub fn matches_target(self, detected: Option<&str>) -> bool {
        let target = match self {
            Self::BundledSh7058Read => Self::NAME_SH7058,
            other => other.spec().name,
        };
        detected == Some(target)
    }

    /// Pick the kernel for the ECU that the worker detected. The proven CAN
    /// kernel is a file that may be missing or wrong; then the bundled one
    /// still reads.
    pub fn detect_kernel(detected: Option<&str>) -> Option<DetectedKernel> {
        let profile = Self::from_name(detected?)?;
        Some(match profile.check_kernel() {
            Err(e) if profile == Self::Sh7058DensoCan1MiB => DetectedKernel {
                profile: Self::BundledSh7058Read,
                write_blocked: Some(e.to_string()),
            },
            _ => DetectedKernel {
                profile,
                write_blocked: None,
            },
        })
    }

    pub fn kernel_sha256(self) -> &'static str {
        match crate::kernels::for_profile(self) {
            Some(bundled) => bundled.sha256,
            None => KERNEL_SH7058_SHA256,
        }
    }

    pub fn kernel_file(self) -> &'static str {
        match crate::kernels::for_profile(self) {
            Some(bundled) => bundled.filename,
            None => "ssmk_can_tp_sh7058.bin",
        }
    }

    /// Reverse lookup for status names carried on the wire.
    pub fn from_name(name: &str) -> Option<BackupProfile> {
        Self::ALL.into_iter().find(|p| p.spec().name == name)
    }

    pub fn spec(&self) -> &'static DensoSpec {
        use crate::ssm_can::denso_write::{SH7055_BLOCKS, SH7058_BLOCKS};
        const EXTERNAL: DensoSpec = DensoSpec {
            name: BackupProfile::NAME_SH7058,
            flash_start: 0,
            flash_len: 0x0010_0000,
            page: 0x400,
            kernel_start: 0xFFFF_3000,
            transport: Transport::Can,
            writable: true,
            blocks: SH7058_BLOCKS,
        };
        const BUNDLED: DensoSpec = DensoSpec {
            name: BackupProfile::BUNDLED_READ,
            writable: false,
            ..EXTERNAL
        };
        const KLINE_SH7058: DensoSpec = DensoSpec {
            name: BackupProfile::NAME_KLINE_SH7058,
            transport: Transport::KLine,
            ..EXTERNAL
        };
        const KLINE_SH7055: DensoSpec = DensoSpec {
            name: BackupProfile::NAME_KLINE_SH7055,
            flash_len: 0x0008_0000,
            kernel_start: 0xFFFF_6004,
            blocks: SH7055_BLOCKS,
            ..KLINE_SH7058
        };
        match self {
            Self::Sh7058DensoCan1MiB => &EXTERNAL,
            Self::BundledSh7058Read => &BUNDLED,
            Self::KLineSh7058 => &KLINE_SH7058,
            Self::KLineSh7055 => &KLINE_SH7055,
        }
    }

    /// The name that this kernel gives itself once it runs.
    fn kernel_id(self) -> &'static str {
        match self {
            Self::Sh7058DensoCan1MiB | Self::BundledSh7058Read => {
                "FastECU Subaru SH7058 iso15765 Kernel v1.00"
            }
            Self::KLineSh7058 => "FastECU Subaru SH7058 K-Line Kernel v1.00",
            Self::KLineSh7055 => "FastECU Subaru SH7055 K-Line Kernel v1.00",
        }
    }

    /// The transport repeats verification on the bytes it will upload.
    pub fn check_kernel(self) -> Result<()> {
        self.kernel().map(drop)
    }

    /// Resolve once per upload, before entering the programming session.
    pub(crate) fn kernel(self) -> Result<Vec<u8>> {
        if let Some(bundled) = crate::kernels::for_profile(self) {
            return bundled.verified();
        }
        // Explicit configuration is authoritative, even when invalid. Only
        // auto-discover the known FastECU installation, never a working-directory file.
        let path = std::env::var_os("RLIVETUNER_KERNEL")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let local = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
                local
                    .is_absolute()
                    .then(|| local.join("FastECU/0.1.0-beta.5/kernels/ssmk_can_tp_sh7058.bin"))
            })
            .ok_or_else(|| {
                Error::Config("Set RLIVETUNER_KERNEL to the verified FastECU kernel.".into())
            })?;
        read_verified_kernel(&path)
    }
}

fn read_verified_kernel(path: &std::path::Path) -> Result<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(6429).read_to_end(&mut bytes))
        .map_err(|e| {
            Error::Config(format!(
                "The kernel for writing is not at {} ({e}). Install FastECU 0.1.0-beta.5, or set RLIVETUNER_KERNEL to a copy of the file.",
                path.display()
            ))
        })?;
    if bytes.len() != 6428 || !rt_core::matches_sha256(&bytes, KERNEL_SH7058_SHA256) {
        return Err(Error::Config(
            "Unrecognized kernel length or SHA-256. Upload refused.".into(),
        ));
    }
    Ok(bytes)
}

/// Wall-clock budget for one physical backup (bootloader handshake +
/// 1024 READ_AREA pages). Generous vs the observed FastECU flow which
/// finishes 1 MiB well under a minute.
pub const PHYSICAL_BACKUP_BUDGET: Duration = Duration::from_secs(420);

// BackupProgress phases (rendered by UI/MCP; monotonic per attempt).
pub const PHASE_IDLE: u8 = 0;
pub const PHASE_KERNEL_PROBE: u8 = 1;
pub const PHASE_UDS_ENTRY: u8 = 2;
pub const PHASE_SECURITY: u8 = 3;
pub const PHASE_KERNEL_UPLOAD: u8 = 4;
pub const PHASE_READING: u8 = 5;
pub const PHASE_DONE: u8 = 6;

pub fn phase_name(phase: u8) -> &'static str {
    match phase {
        PHASE_IDLE => "idle",
        PHASE_KERNEL_PROBE => "probing kernel",
        PHASE_UDS_ENTRY => "uds entry (session)",
        PHASE_SECURITY => "security access",
        PHASE_KERNEL_UPLOAD => "uploading kernel",
        PHASE_READING => "reading flash pages",
        PHASE_DONE => "complete",
        _ => "unknown",
    }
}

/// Lock-free attempt progress shared with UI/MCP while the worker bus
/// thread is occupied by the backup (command FIFO: no other bus work
/// runs meanwhile).
#[derive(Debug, Default)]
pub struct BackupProgress {
    pub phase: AtomicU8,
    pub pages_done: AtomicU32,
    pub pages_total: AtomicU32,
}

impl BackupProgress {
    pub(super) fn set(&self, phase: u8) {
        self.phase.store(phase, Ordering::Release);
    }
}

fn expected_kernel_id(profile: BackupProfile, id: &str) -> bool {
    id.trim_end_matches('\0') == profile.kernel_id()
}

fn verified_resident(uploaded: Option<BackupProfile>, selected: BackupProfile, id: &str) -> bool {
    uploaded == Some(selected) && expected_kernel_id(selected, id)
}

/// Asks the resident kernel for its id; it answers `BE EF len 41 <id>`.
const KERNEL_ID_REQUEST: [u8; 8] = [
    KERN_MAGIC[0],
    KERN_MAGIC[1],
    0x00,
    0x01,
    SID_KERNEL_ID,
    0x00,
    0x00,
    0x00,
];

/// `BE EF <len16> <sid> 00 <addr3> <page16>`; the length counts from the SID.
fn read_area_request(addr: u32, page: u32) -> [u8; 11] {
    let mut req = [0u8; 11];
    req[..2].copy_from_slice(&KERN_MAGIC);
    req[2..4].copy_from_slice(&7u16.to_be_bytes());
    req[4] = SID_READ_AREA;
    req[6..9].copy_from_slice(&addr.to_be_bytes()[1..]);
    req[9..11].copy_from_slice(&(page as u16).to_be_bytes());
    req
}

/// The page in a whole `BE EF <len16> <sid> <page>` reply.
fn page_body(sdu: &[u8], addr: u32, page: u32) -> Result<Vec<u8>> {
    let bad = |what: String| {
        Err(Error::BadResponse(format!(
            "READ_AREA 0x{addr:06X}: {what}"
        )))
    };
    if sdu.len() < 5 || sdu[..2] != KERN_MAGIC {
        return bad("malformed kernel reply".into());
    }
    if sdu[4] != RESP_READ_AREA {
        return bad(format!("kernel error reply 0x{:02X}", sdu[4]));
    }
    let body = &sdu[5..];
    if body.len() != page as usize {
        return bad(format!(
            "reply is {} bytes, {page} expected; head [{}]",
            body.len(),
            hex_head(sdu, 24)
        ));
    }
    Ok(body.to_vec())
}

/// True for the awaited reply, false to keep waiting (an unrelated message,
/// or NRC 0x78: the ECU is busy). Any other NRC is an error.
fn is_reply(sdu: &[u8], expect: u8) -> Result<bool> {
    match *sdu {
        [ISO_PENDING, _, CODE_PENDING, ..] => Ok(false),
        [ISO_PENDING, ..] => {
            let sid = sdu.get(1).copied().unwrap_or(0);
            let nrc = sdu.get(2).copied().unwrap_or(0);
            Err(Error::BadResponse(format!(
                "NRC 0x{nrc:02X} after SID 0x{sid:02X}"
            )))
        }
        [first, ..] => Ok(first == expect),
        [] => Ok(false),
    }
}

/// First `n` bytes as hex, for logs and errors.
pub(super) fn hex_head(bytes: &[u8], n: usize) -> String {
    let head: Vec<String> = bytes.iter().take(n).map(|b| format!("{b:02X}")).collect();
    head.join(" ")
}

impl SsmCan {
    /// The flash profile of the identified ECU, or why there is none, in
    /// words. Capability only: touches no bus state.
    pub(crate) fn detect_flash(&self) -> std::result::Result<&'static DensoSpec, String> {
        let Some(ecu) = self.ecu_id.as_deref() else {
            return Err("The ECU gave no ID.".into());
        };
        let detected = flash_method::detect(ecu);
        let family = detected.family().ok_or_else(|| detected.to_string())?;
        let spec = BackupProfile::of(family).spec();
        if self.transport() != spec.transport {
            return Err(format!(
                "The definition says {}, but the ECU answered on the other wire.",
                family.label()
            ));
        }
        if spec.transport == Transport::Can && !self.phy.supports_bl_handshake() {
            return Err("This adapter cannot flash an ECU.".into());
        }
        Ok(spec)
    }

    pub fn denso_backup_profile(&self) -> Option<&'static DensoSpec> {
        self.detect_flash().ok()
    }

    pub(crate) fn supports_denso_backup(&self, profile: BackupProfile) -> bool {
        profile.matches_target(self.denso_backup_profile().map(|s| s.name))
    }

    // Both releases return the same identification string. Only reuse an
    // upload whose verified origin we observed on this client.
    // Silence proves nothing: a kernel that missed one probe may answer the
    // next, so its origin is kept until the application answers.
    pub(crate) fn resident_matches(&mut self, profile: BackupProfile, raw: bool) -> Result<bool> {
        let Some(id) = self.denso_kernel_probe(raw) else {
            return Ok(false);
        };
        if !verified_resident(self.resident_profile, profile, &id) {
            return Err(Error::Config(
                "Resident kernel cannot be verified as the selected build. Operation refused."
                    .into(),
            ));
        }
        Ok(true)
    }

    /// The verified flash kernel uploaded on this connection still runs, as
    /// far as we know: the ECU's application has not answered since.
    pub(crate) fn kernel_resident(&self) -> bool {
        self.resident_profile.is_some()
    }

    pub(crate) fn record_upload(&mut self, profile: BackupProfile, id: &str) -> Result<()> {
        if !expected_kernel_id(profile, id) {
            return Err(Error::BadResponse(format!(
                "Another kernel answered than the one that was sent: {id:?}"
            )));
        }
        self.resident_profile = Some(profile);
        Ok(())
    }

    /// Read the profile's full flash span. Returns the complete image
    /// only when every page passed the exact length check; any bad
    /// page aborts the whole attempt (a short page would silently
    /// shift the rest of the image, exactly as the FastECU comment
    /// warns). Puts the ECU's application to sleep while it runs: the
    /// caller must power-cycle (or reset) the ECU afterwards.
    pub(crate) fn backup_ecu_flash(
        &mut self,
        profile: BackupProfile,
        progress: &BackupProgress,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        // Bench 2026-12-03: the cable firmware's proto-6 ISO-TP answers
        // exactly ONE flow control per first-frame, and the TP kernel
        // then stops after its first 10-frame block (a 69-byte page
        // lands, kernel id 45 bytes squeaks by). Run the kernel phase
        // as manual ISO-TP over the raw CAN channel, returning an
        // FC(30 00 00) for every kernel FF — what FastECU's byte-count
        // reads get for free. UDS entry + upload stay on proto-6.
        if self.transport() == Transport::KLine {
            let out = self.denso_backup_inner(profile, progress, deadline, true);
            self.kline_back_to_ssm();
            return out;
        }
        let raw = self.phy.set_bl_capture(true).is_ok();
        if raw {
            log::info!("denso backup: kernel phase on raw CAN ISO-TP (manual FC)");
        }
        let out = self.denso_backup_inner(profile, progress, deadline, raw);
        if raw && let Err(e) = self.phy.set_bl_capture(false) {
            log::warn!("denso backup: raw capture teardown failed: {e}");
        }
        out
    }

    pub(crate) fn denso_backup_inner(
        &mut self,
        profile: BackupProfile,
        progress: &BackupProgress,
        deadline: Instant,
        raw: bool,
    ) -> Result<Vec<u8>> {
        if !self.supports_denso_backup(profile) {
            return Err(Error::Config(
                "physical flash backup unsupported for this ECU/adapter; no backup traffic sent"
                    .into(),
            ));
        }
        let spec = profile.spec();
        progress
            .pages_total
            .store(spec.flash_len / spec.page, Ordering::Relaxed);
        progress.pages_done.store(0, Ordering::Relaxed);

        progress.set(PHASE_KERNEL_PROBE);
        // reference (ECUFlash/FastECU sub_ecu_denso_sh7058_can): a kernel
        // already resident in ECU RAM answers BEEF and survives ignition
        // cycles — straight to the read phase then. Otherwise the entry
        // is app-level UDS over the SAME 0x7E0/0x7E8 ISO15765 channel:
        // NO key cycle and NO 29-bit bootloader frames (bench: this ECU
        // never answers the FF 86 / 7A 90 link at all).
        let kernel_alive = self.resident_matches(profile, raw)?;
        if !kernel_alive {
            let kernel = profile.kernel()?;
            self.denso_uds_entry(progress, deadline, raw)?;
            progress.set(PHASE_KERNEL_UPLOAD);
            self.denso_upload_kernel_uds(profile, kernel, deadline, raw)?;
            self.phy.clear_buffers();
            // The reference flow requires a live kernel id before any read.
            match self.denso_kernel_probe(raw) {
                Some(id) => self.record_upload(profile, &id)?,
                None => {
                    self.denso_post_start_diagnostics(raw);
                    return Err(Error::BadResponse(
                        "kernel did not answer after start routine; read aborted".into(),
                    ));
                }
            }
            log::warn!(
                "denso backup: kernel stays resident in ECU RAM until an ignition \
                 cycle — SSM polling will fail until the ignition is cycled"
            );
        }

        progress.set(PHASE_READING);
        let image = self.denso_read_area(
            spec.flash_start,
            spec.flash_len,
            spec.page,
            progress,
            deadline,
            raw,
        )?;
        progress.set(PHASE_DONE);
        Ok(image)
    }

    // -- kernel phase (ISO15765 0x7E0/0x7E8, PDUs without PCI) -----------

    /// `BE EF 00 01 01 00 00 00` — the reference request_kernel_id is
    /// EIGHT bytes (3 trailing zeros are part of the kernel's fixed
    /// frame; a 5-byte probe gets no answer, bench-proven when a
    /// resident kernel ignored ours while holding the bus). Some(id)
    /// when the kernel answers 0x41. Two tries, 1.5 s each.
    pub(crate) fn denso_kernel_probe(&mut self, raw: bool) -> Option<String> {
        if let Some(line) = self.phy.kline()
            && let Err(e) = line.set_baud(denso_kline::KERNEL_BAUD)
        {
            log::warn!("K-Line speed for the kernel not set: {e}");
            return None;
        }
        if raw {
            for attempt in 0..4 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                if let Some(id) = self.denso_kernel_probe_raw() {
                    return Some(id);
                }
            }
            return None;
        }
        for attempt in 0..4 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500));
            }
            if let Some(id) = self.denso_kernel_probe_once(&KERNEL_ID_REQUEST) {
                return Some(id);
            }
        }
        None
    }

    /// Bench diagnostic after a silent post-start probe: over ~8 s,
    /// re-probe the kernel, poke SSM identify, and log EVERY frame the
    /// ECU emits. Tells kernel-alive-but-deaf from stub-dead — the one
    /// fact that decides whether the upload corrupts or the framing
    /// mismatches. Pure listen; safe on any state.
    fn denso_post_start_diagnostics(&mut self, raw: bool) {
        use std::time::Instant;
        if raw {
            let end = Instant::now() + std::time::Duration::from_millis(8000);
            let mut beef_pokes = 0u32;
            let mut ssm_pokes = 0u32;
            while Instant::now() < end {
                for fr in self.phy.take_raw() {
                    let head = hex_head(&fr.data, 8);
                    log::info!("post-start raw RX: id 0x{:08X} [{}]", fr.id, head);
                }
                if beef_pokes < 3 {
                    beef_pokes += 1;
                    let _ = self.kern_raw_send_sdu(&KERNEL_ID_REQUEST);
                } else if ssm_pokes < 2 {
                    ssm_pokes += 1;
                    let _ = self.phy.send_bl_frame(
                        rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
                        &[rt_core::ssm::SERVICE_IDENTIFY, 0x3C, 0, 0, 0, 0, 0, 0],
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(600));
            }
            log::warn!(
                "post-start RAW diagnostics done: {beef_pokes} kernel pokes, {ssm_pokes} SSM pokes, zero answers above"
            );
            return;
        }
        let end = Instant::now() + std::time::Duration::from_millis(8000);
        let mut beef_pokes = 0u32;
        let mut ssm_pokes = 0u32;
        while Instant::now() < end {
            // stray frames first (kernel may broadcast or answer an
            // earlier poke late)
            while let Some(m) = self.recv_message(50) {
                let head = hex_head(&m.data, 6);
                log::info!(
                    "post-start RX: svc 0x{:02X} len {} data [{}]",
                    m.service,
                    m.data.len() + 1,
                    head
                );
            }
            if beef_pokes < 3 {
                beef_pokes += 1;
                let _ = self
                    .phy
                    .write(rt_core::ssm::CAN_REQ_PHYSICAL_ECU, &KERNEL_ID_REQUEST, 200);
            } else if ssm_pokes < 2 {
                ssm_pokes += 1;
                let _ = self.phy.write(
                    rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
                    &[rt_core::ssm::SERVICE_IDENTIFY, 0x3C, 0, 0, 0, 0, 0, 0],
                    200,
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
        log::warn!(
            "post-start diagnostics done: {beef_pokes} kernel pokes, {ssm_pokes} SSM pokes, zero answers above"
        );
    }

    // -- raw-CAN ISO-TP transport for the kernel phase -----------------
    // The kernel implements ISO-TP itself and obeys flow control: an
    // FC that says BS=10 (the cable firmware's single-FC behaviour)
    // truncates every reply to 10 frames. We segment requests, return
    // FC(30 00 00) for every kernel FF, and answer the kernel's own FC
    // for ours. Bench tool: crates/rt-comms/examples/kernel_probe.rs.

    /// The next raw frame from the ECU, if one has arrived.
    fn kern_next_frame(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.kern_rx.is_empty() {
                self.kern_rx.extend(self.phy.take_raw());
            }
            let frame = self.kern_rx.pop_front()?;
            if frame.id == rt_core::ssm::CAN_RESP_ECU && !frame.data.is_empty() {
                return Some(frame.data);
            }
        }
    }

    /// Send one kernel-phase SDU as manual ISO-TP on raw ids 0x7E0.
    pub(crate) fn kern_raw_send_sdu(&mut self, sdu: &[u8]) -> Result<()> {
        if let Some(line) = self.phy.kline() {
            // CAN pads the short requests; here the length has to fit.
            let len = 4 + usize::from(u16::from_be_bytes([sdu[2], sdu[3]]));
            return line.send_kernel(&sdu[..len]);
        }
        self.kern_rx.clear(); // left over from the request before
        let req_id = rt_core::ssm::CAN_REQ_PHYSICAL_ECU;
        if sdu.len() <= 7 {
            let mut f = [0u8; 8];
            f[0] = sdu.len() as u8;
            f[1..1 + sdu.len()].copy_from_slice(sdu);
            return self.phy.send_bl_frame(req_id, &f);
        }
        let total = sdu.len();
        let mut ff = [0u8; 8];
        ff[0] = 0x10 | ((total >> 8) as u8 & 0x0F);
        ff[1] = (total & 0xFF) as u8;
        ff[2..8].copy_from_slice(&sdu[..6]);
        self.phy.send_bl_frame(req_id, &ff)?;
        // the kernel is the RX side: it must issue FC before our CFs
        let end = Instant::now() + Duration::from_millis(1500);
        loop {
            let frame = self.kern_next_frame();
            if frame.as_ref().is_some_and(|f| f[0] & 0xF0 == 0x30) {
                break;
            }
            if Instant::now() >= end {
                return Err(Error::BadResponse(
                    "kernel issued no flow control for our request".into(),
                ));
            }
            if frame.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let mut off = 6usize;
        let mut seq = 1u8;
        while off < total {
            let mut cf = [0xCCu8; 8];
            cf[0] = 0x20 | (seq & 0x0F);
            let n = 7.min(total - off);
            cf[1..1 + n].copy_from_slice(&sdu[off..off + n]);
            self.phy.send_bl_frame(req_id, &cf)?;
            off += n;
            seq = (seq + 1) & 0x0F;
        }
        Ok(())
    }

    /// Receive one kernel ISO-TP SDU: on FF answer FC(30 00 00) and
    /// collect CFs (strict 4-bit sequence). None on timeout.
    pub(crate) fn kern_raw_recv_sdu(&mut self, ms: u64) -> Option<Vec<u8>> {
        if let Some(line) = self.phy.kline() {
            return line.recv_kernel(ms as u32);
        }
        let end = Instant::now() + Duration::from_millis(ms);
        let mut sdu: Option<Vec<u8>> = None;
        let mut want = 0usize;
        let mut seq = 1u8;
        while Instant::now() < end {
            // Frames after the one that completes the reply stay queued.
            let Some(frame) = self.kern_next_frame() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            match (frame[0] >> 4, &mut sdu) {
                // single frame: [0xn ...n bytes]
                (0, _) => {
                    let n = (frame[0] & 0x0F) as usize;
                    if n != 0 && frame.len() > n {
                        return Some(frame[1..1 + n].to_vec());
                    }
                }
                (1, _) if frame.len() > 2 => {
                    want = (((frame[0] & 0x0F) as usize) << 8) | frame[1] as usize;
                    seq = 1;
                    sdu = Some(frame[2..].to_vec());
                    let _ = self.phy.send_bl_frame(
                        rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
                        &[0x30, 0x00, 0x00, 0, 0, 0, 0, 0],
                    );
                }
                (2, Some(body)) => {
                    if frame[0] & 0x0F != seq {
                        log::warn!("kernel CF sequence error");
                        return None;
                    }
                    seq = (seq + 1) & 0x0F;
                    body.extend_from_slice(&frame[1..]);
                    if body.len() >= want {
                        body.truncate(want);
                        return sdu;
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Kernel id probe over the raw transport: SDU
    /// `BE EF 00 01 01 00 00 00`, answer must be `BE EF len 41 <id>`.
    fn denso_kernel_probe_raw(&mut self) -> Option<String> {
        self.phy.take_raw(); // purge stale
        self.kern_raw_send_sdu(&KERNEL_ID_REQUEST).ok()?;
        let wait = match self.transport() {
            Transport::Can => 2000,
            Transport::KLine => 500,
        };
        let sdu = self.kern_raw_recv_sdu(wait)?;
        if sdu.len() >= 5
            && sdu[0] == KERN_MAGIC[0]
            && sdu[1] == KERN_MAGIC[1]
            && sdu[4] == RESP_KERNEL_ID
        {
            Some(String::from_utf8_lossy(&sdu[5..]).into_owned())
        } else {
            let head = hex_head(&sdu, 8);
            log::warn!("raw probe odd reply [{}]", head);
            None
        }
    }

    /// One READ_AREA page over the raw transport.
    fn read_page_raw(&mut self, addr: u32, page: u32, deadline: Instant) -> Result<Vec<u8>> {
        self.kern_raw_send_sdu(&read_area_request(addr, page))?;
        loop {
            match self.kern_raw_recv_sdu(3000) {
                Some(s) if s.len() >= 5 && s[..2] == KERN_MAGIC => {
                    return page_body(&s, addr, page);
                }
                Some(s) => {
                    let head = hex_head(&s, 8);
                    log::warn!("READ_AREA 0x{addr:06X}: skipping stray kernel SDU [{head}]");
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout);
                    }
                }
                None => return Err(Error::Timeout),
            }
        }
    }

    /// One READ_AREA page over the cable's own ISO-TP.
    fn read_page_message(&mut self, addr: u32, page: u32, deadline: Instant) -> Result<Vec<u8>> {
        self.deframer.reset();
        self.phy.write(
            rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
            &read_area_request(addr, page),
            1000,
        )?;
        // reference: one page per request, up to 3 s reply plus up
        // to 5 s of ISO-TP NRC 0x78 re-waits
        let rx_end = (Instant::now() + Duration::from_secs(8)).min(deadline);
        loop {
            let Some(msg) = self.recv_message(100) else {
                if Instant::now() >= rx_end {
                    return Err(Error::Timeout);
                }
                continue;
            };
            // Anything else, a busy ECU's NRC 0x78 included, is not the page.
            if msg.service == KERN_MAGIC[0] {
                return page_body(&msg.bytes(), addr, page);
            }
        }
    }

    /// READ_AREA in exact-size pages: every reply must carry its whole page
    /// or the attempt fails, since a short one would shift the rest.
    pub(super) fn denso_read_area(
        &mut self,
        start: u32,
        len: u32,
        page: u32,
        progress: &BackupProgress,
        deadline: Instant,
        raw: bool,
    ) -> Result<Vec<u8>> {
        let end = start + len;
        let mut image = Vec::with_capacity(len as usize);
        for addr in (start - start % page..end).step_by(page as usize) {
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            let body = if self.transport() == Transport::KLine {
                // One bad byte in minutes of serial data must not cost the
                // whole read. Asking for a page again is harmless.
                self.read_page_raw(addr, page, deadline).or_else(|e| {
                    log::warn!("READ_AREA 0x{addr:06X}: {e}; asking again");
                    self.phy.clear_buffers();
                    self.read_page_raw(addr, page, deadline)
                })?
            } else if raw {
                self.read_page_raw(addr, page, deadline)?
            } else {
                self.read_page_message(addr, page, deadline)?
            };
            let from = start.saturating_sub(addr) as usize;
            let to = page.min(end - addr) as usize;
            image.extend_from_slice(&body[from..to]);
            progress.pages_done.fetch_add(1, Ordering::Relaxed);
        }
        if image.len() != len as usize {
            return Err(Error::BadResponse(format!(
                "image incomplete: {} of {len} bytes",
                image.len()
            )));
        }
        Ok(image)
    }

    fn denso_kernel_probe_once(&mut self, req: &[u8]) -> Option<String> {
        self.deframer.reset();
        self.phy.clear_buffers();
        self.phy
            .write(rt_core::ssm::CAN_REQ_PHYSICAL_ECU, req, 800)
            .ok()?;
        let end = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < end {
            let Some(msg) = self.recv_message(100) else {
                continue;
            };
            if msg.service != KERN_MAGIC[0] {
                continue;
            }
            // PDU = BE EF <len16> 41 <id bytes...>
            if msg.data.len() >= 4 && msg.data[0] == KERN_MAGIC[1] && msg.data[3] == RESP_KERNEL_ID
            {
                let id = String::from_utf8_lossy(&msg.data[4..])
                    .trim_end_matches('\0')
                    .to_string();
                log::info!("Denso kernel id: {id}");
                return Some(id);
            }
            return None;
        }
        None
    }

    // -- UDS entry + kernel upload (ISO15765 0x7E0/0x7E8; reference: the
    // ECUFlash flow, ported from FastECU flash_ecu_subaru_denso_sh7058_can).
    // This ECU never answers the 29-bit FF 86 / 7A 90 bootloader link at all
    // (bench, 2026-12-02: 1671 ENTER frames on the wire with correct
    // CAN_29BIT_ID framing, zero replies) — the entry is app-level UDS with
    // NO key cycle required. --------------------------------------------------

    /// Send one ISO15765 message, wait for a reply starting with `expect`;
    /// tolerates ISO-TP NRC 0x78 (busy), maps real NRCs to errors.
    pub(super) fn denso_iso_xfer(
        &mut self,
        payload: &[u8],
        expect: u8,
        window: Duration,
        deadline: Instant,
        raw: bool,
    ) -> Result<Vec<u8>> {
        if raw {
            // whole backup runs as manual ISO-TP on the raw CAN slot
            // (proto-6 is suspended for the phase; see openport.rs)
            self.kern_raw_send_sdu(payload)?;
            let end = (Instant::now() + window).min(deadline);
            loop {
                if Instant::now() >= end {
                    return Err(Error::Other(format!(
                        "no reply to SID 0x{:02X} in {} s",
                        payload[0],
                        window.as_secs_f64()
                    )));
                }
                if let Some(sdu) = self.kern_raw_recv_sdu(300)
                    && is_reply(&sdu, expect)?
                {
                    return Ok(sdu);
                }
            }
        }
        self.deframer.reset();
        self.phy
            .write(rt_core::ssm::CAN_REQ_PHYSICAL_ECU, payload, 1000)?;
        let end = (Instant::now() + window).min(deadline);
        loop {
            let Some(msg) = self.recv_message(100) else {
                if Instant::now() >= end {
                    return Err(Error::Other(format!(
                        "no reply to SID 0x{:02X} in {} s",
                        payload[0],
                        window.as_secs_f64()
                    )));
                }
                continue;
            };
            let sdu = msg.bytes();
            if is_reply(&sdu, expect)? {
                return Ok(sdu);
            }
        }
    }

    /// Session + security access + programming session, per the reference
    /// connect_bootloader: try 10 03 and 10 43, the programming SID follows
    /// whichever connected (02 after 03, 42 after 43), security is the
    /// stock Subaru CAN seed/key (EcuTek/COBB variants live upstream; an
    /// altered ROM simply fails the 27 02 with an NRC, reported plainly).
    pub(crate) fn denso_uds_entry(
        &mut self,
        progress: &BackupProgress,
        deadline: Instant,
        raw: bool,
    ) -> Result<()> {
        progress.set(PHASE_UDS_ENTRY);
        if self.transport() == Transport::KLine {
            return self.kline_entry(progress, deadline);
        }
        let ok03 = self
            .denso_iso_xfer(
                &[0x10, 0x03],
                0x50,
                Duration::from_millis(2000),
                deadline,
                raw,
            )
            .map(|r| r.len() > 1 && r[1] == 0x03)
            .unwrap_or(false);
        let ok43 = self
            .denso_iso_xfer(
                &[0x10, 0x43],
                0x50,
                Duration::from_millis(2000),
                deadline,
                raw,
            )
            .map(|r| r.len() > 1 && r[1] == 0x43)
            .unwrap_or(false);
        if !ok03 && !ok43 {
            return Err(Error::Other(
                "extended session refused (10 03 and 10 43 both failed)".into(),
            ));
        }
        progress.set(PHASE_SECURITY);
        let seed_resp = self.denso_iso_xfer(
            &[0x27, 0x01],
            0x67,
            Duration::from_millis(2000),
            deadline,
            raw,
        )?;
        if seed_resp.len() < 6 || seed_resp[1] != 0x01 {
            return Err(Error::BadResponse(format!(
                "malformed seed reply: {}",
                seed_resp
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )));
        }
        let seed = u32::from_be_bytes([seed_resp[2], seed_resp[3], seed_resp[4], seed_resp[5]]);
        let key = subaru_stock_seed_key(seed);
        log::info!("denso entry: seed 0x{seed:08X} -> key 0x{key:08X}");
        let kb = key.to_be_bytes();
        let resp = self.denso_iso_xfer(
            &[0x27, 0x02, kb[0], kb[1], kb[2], kb[3]],
            0x67,
            Duration::from_millis(2000),
            deadline,
            raw,
        )?;
        if resp.len() < 2 || resp[1] != 0x02 {
            return Err(Error::BadResponse(
                "security access not granted by 27 02".into(),
            ));
        }
        let sid = if ok03 { 0x02 } else { 0x42 };
        self.denso_iso_xfer(
            &[0x10, sid],
            0x50,
            Duration::from_millis(2000),
            deadline,
            raw,
        )?;
        Ok(())
    }

    /// Download the kernel into ECU RAM over UDS: 34 04 33 <addr3> <len3>,
    /// vendor 0xB6 <addr3> + 128-byte encrypted blocks (the reference's
    /// final block is address-only), 37 exit, then start the kernel with
    /// 31 01 02 02 02. The payload carries the 0x5AA5A55A-sum checksum word
    /// and the fixed keystream encryption — both verified by the kernel
    /// itself, so any mistake surfaces as the post-start kernel probe
    /// failing rather than a corrupt read.
    pub(crate) fn denso_upload_kernel_uds(
        &mut self,
        profile: BackupProfile,
        mut pl: Vec<u8>,
        deadline: Instant,
        raw: bool,
    ) -> Result<()> {
        // The application let us in, so no kernel runs until this one starts.
        self.resident_profile = None;
        self.boot_code = None;
        let spec = profile.spec();
        let start = spec.kernel_start;
        if spec.transport == Transport::KLine {
            return self.kline_upload(start, &pl, deadline);
        }

        let pl_len = (pl.len() + 3) & !3;
        let maxblocks = pl_len.div_ceil(128);
        let data_len = maxblocks * 128;
        pl.resize(data_len, 0);
        let mut chk: u32 = 0;
        for &word in pl[..data_len - 4].as_chunks().0 {
            chk = chk.wrapping_add(u32::from_be_bytes(word));
        }
        chk = 0x5AA5_A55Au32.wrapping_sub(chk);
        pl[data_len - 4..].copy_from_slice(&chk.to_be_bytes());
        let enc = payload_encrypt(&pl, CAN_EKEY);

        let mut req = [0u8; 9];
        req[..3].copy_from_slice(&[0x34, 0x04, 0x33]);
        req[3..6].copy_from_slice(&start.to_be_bytes()[1..]);
        req[6..9].copy_from_slice(&((data_len as u32).to_be_bytes())[1..]);
        self.denso_iso_xfer(&req, 0x74, Duration::from_millis(3000), deadline, raw)?;

        for blockno in 0..=maxblocks {
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            let addr = start + (blockno * 128) as u32;
            let off = blockno * 128;
            let n = if blockno == maxblocks {
                0 // reference: last transfer is address-only
            } else {
                128.min(enc.len() - off)
            };
            let ab = addr.to_be_bytes();
            let mut msg = vec![0xB6, ab[1], ab[2], ab[3]];
            msg.extend_from_slice(&enc[off..off + n]);
            // the block reply exists but carries nothing the reference
            // inspects — drain it so the deframer stays clean (and log
            // first/last: a missing F6 here means the stub never got a
            // whole block, i.e. the download is corrupt before launch)
            let reply = if raw {
                self.kern_raw_send_sdu(&msg)?;
                self.kern_raw_recv_sdu(300)
                    .map(|s| (s.first().copied().unwrap_or(0), s.len()))
            } else {
                self.phy
                    .write(rt_core::ssm::CAN_REQ_PHYSICAL_ECU, &msg, 2000)?;
                self.recv_message(300)
                    .map(|m| (m.service, m.data.len() + 1))
            };
            if blockno == 0 || blockno + 1 == maxblocks || reply.is_none() {
                match reply {
                    Some((svc, len)) => {
                        log::info!("kernel block {blockno}: reply svc 0x{svc:02X} len {len}")
                    }
                    None => log::warn!("kernel block {blockno}: NO REPLY (addr 0x{addr:06X})"),
                }
            }
        }

        self.denso_iso_xfer(&[0x37], 0x77, Duration::from_millis(3000), deadline, raw)?;
        std::thread::sleep(Duration::from_millis(100));
        self.denso_iso_xfer(
            &[0x31, 0x01, 0x02, 0x02, 0x02],
            0x71,
            Duration::from_millis(3000),
            deadline,
            raw,
        )?;
        Ok(())
    }
}

// -- Subaru Denso seed/key + payload keystream --------------------------
// One shared per-word step behind both the security seed->key (16-round
// table walk) and the kernel-upload encryption (fixed 4-word key). Exact
// port of FastECU calculate_seed_key / calculate_payload (16-bit index
// truncation and wrap included).

const INDEX_TRANSFORM: [u8; 32] = [
    0x5, 0x6, 0x7, 0x1, 0x9, 0xC, 0xD, 0x8, 0xA, 0xD, 0x2, 0xB, 0xF, 0x4, 0x0, 0x3, 0xB, 0x4, 0x6,
    0x0, 0xF, 0x2, 0xD, 0x9, 0x5, 0xC, 0x1, 0xA, 0x3, 0xD, 0xE, 0x8,
];

pub(super) fn crypt_step(state: u32, ktgi: u16) -> u32 {
    let w2gi = (state & 0xFFFF) as u16;
    let w2be = (state >> 16) as u16;
    // C keeps `index` in uint32_t: the <<16 half stays live and leaks
    // into the n=3 nibble window ((index >> 12) & 0x1F spans bit 16).
    let x = u32::from(w2gi ^ ktgi);
    let index = x.wrapping_add(x << 16);
    let mut ek: u16 = 0;
    for n in 0..4u32 {
        let nib = ((index >> (n * 4)) & 0x1F) as usize;
        ek = ek.wrapping_add(u16::from(INDEX_TRANSFORM[nib]) << (n * 4));
    }
    let ek = ((u32::from(ek) >> 3) + (u32::from(ek) << 13)) as u16;
    u32::from(ek ^ w2be).wrapping_add(u32::from(w2gi) << 16)
}

/// Stock Subaru Denso CAN seed->key (the sh7058_can "stock seed key algo").
pub fn subaru_stock_seed_key(seed: u32) -> u32 {
    const KEYT: [u16; 16] = [
        0x78B1, 0x4625, 0x201C, 0x9EA5, 0xAD6B, 0x35F4, 0xFD21, 0x5E71, 0xB046, 0x7F4A, 0x4B75,
        0x93F9, 0x1895, 0x8961, 0x3ECC, 0x862B,
    ];
    let mut s = seed;
    for ki in (0..16).rev() {
        s = crypt_step(s, KEYT[ki]);
    }
    (s >> 16).wrapping_add(s.wrapping_shl(16))
}

/// Keystream the kernel payload is encrypted with before upload over CAN.
const CAN_EKEY: [u16; 4] = [0xC85B, 0x32C0, 0xE282, 0x92A0];

pub(super) fn payload_encrypt(buf: &[u8], keys: [u16; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    for &word in buf.as_chunks().0 {
        let mut word = u32::from_be_bytes(word);
        for k in keys {
            word = crypt_step(word, k);
        }
        word = (word >> 16).wrapping_add(word.wrapping_shl(16));
        out.extend_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod crypt_tests {
    use super::*;

    #[test]
    fn bundled_read_collects_all_pages_without_flash_commands() {
        use crate::phy::{CanFrame, Framing, Phy};
        use crate::ssm_can::Endpoint;

        #[derive(Default)]
        struct ResidentKernel {
            reply: Option<CanFrame>,
            offset: u32,
        }
        impl Phy for ResidentKernel {
            fn initialize(&mut self) -> Result<()> {
                Ok(())
            }
            fn terminate(&mut self) {}
            fn framing(&self) -> Framing {
                Framing::Reassembled
            }
            fn supports_bl_handshake(&self) -> bool {
                true
            }
            fn clear_buffers(&mut self) {
                self.reply = None;
            }
            fn read(&mut self, _: usize, _: u32) -> Vec<CanFrame> {
                self.reply.take().into_iter().collect()
            }
            fn write(&mut self, id: u32, req: &[u8], _: u32) -> Result<()> {
                assert_eq!(id, rt_core::ssm::CAN_REQ_PHYSICAL_ECU);
                let data = match req {
                    [0xbe, 0xef, 0, 1, 1, 0, 0, 0] => {
                        let id = b"FastECU Subaru SH7058 iso15765 Kernel v1.00\0";
                        let mut reply = vec![0xbe, 0xef, 0, id.len() as u8 + 1, 0x41];
                        reply.extend_from_slice(id);
                        reply
                    }
                    [0xbe, 0xef, 0, 7, 3, 0, a, b, c, 4, 0] => {
                        assert_eq!(u32::from_be_bytes([0, *a, *b, *c]), self.offset);
                        let mut reply = vec![0xbe, 0xef, 4, 1, 0x43];
                        reply.resize(1029, (self.offset / 1024) as u8);
                        self.offset += 1024;
                        reply
                    }
                    _ => panic!("unexpected command during read"),
                };
                self.reply = Some(CanFrame {
                    id: rt_core::ssm::CAN_RESP_ECU,
                    data,
                });
                Ok(())
            }
        }
        let profile = BackupProfile::BundledSh7058Read;
        let mut ecu = SsmCan::new(Box::<ResidentKernel>::default(), Endpoint::Ecu);
        ecu.ecu_id = Some("52125A5007".into());
        ecu.record_upload(profile, "FastECU Subaru SH7058 iso15765 Kernel v1.00")
            .unwrap();
        let progress = BackupProgress::default();
        let image = ecu
            .backup_ecu_flash(profile, &progress, Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(image.len(), 1024 * 1024);
        assert_eq!(progress.pages_done.load(Ordering::Relaxed), 1024);
        for (i, page) in image.as_chunks::<1024>().0.iter().enumerate() {
            assert!(page.iter().all(|&byte| byte == i as u8));
        }
    }

    /// A kernel on the raw CAN channel: answers READ_AREA in manual ISO-TP
    /// and records each request it gets.
    #[derive(Default)]
    struct RawKernel {
        rx: Vec<u8>,
        want: usize,
        held: Vec<[u8; 8]>,
        out: Vec<crate::phy::CanFrame>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
        sid: u8,
        page: usize,
        /// deliver all waiting frames in one read, as a busy adapter does
        batch: bool,
    }
    impl RawKernel {
        fn queue(&mut self, frame: [u8; 8]) {
            self.out.push(crate::phy::CanFrame {
                id: rt_core::ssm::CAN_RESP_ECU,
                data: frame.to_vec(),
            });
        }
    }
    impl crate::phy::Phy for RawKernel {
        fn initialize(&mut self) -> Result<()> {
            Ok(())
        }
        fn terminate(&mut self) {}
        fn framing(&self) -> crate::phy::Framing {
            crate::phy::Framing::Reassembled
        }
        fn read(&mut self, _: usize, _: u32) -> Vec<crate::phy::CanFrame> {
            panic!("raw reads stay on the raw channel")
        }
        fn write(&mut self, _: u32, _: &[u8], _: u32) -> Result<()> {
            panic!("raw reads stay on the raw channel")
        }
        fn clear_buffers(&mut self) {}
        fn take_raw(&mut self) -> Vec<crate::phy::CanFrame> {
            let n = if self.batch { self.out.len() } else { 1 };
            self.out.drain(..self.out.len().min(n)).collect()
        }
        fn send_bl_frame(&mut self, id: u32, f: &[u8; 8]) -> Result<()> {
            assert_eq!(id, rt_core::ssm::CAN_REQ_PHYSICAL_ECU);
            match f[0] >> 4 {
                1 => {
                    self.want = f[1] as usize;
                    self.rx = f[2..].to_vec();
                    self.queue([0x30, 0, 0, 0, 0, 0, 0, 0]);
                    return Ok(());
                }
                2 => self.rx.extend_from_slice(&f[1..]),
                3 => {
                    for frame in std::mem::take(&mut self.held) {
                        self.queue(frame);
                    }
                    return Ok(());
                }
                _ => panic!("unexpected frame {f:02X?}"),
            }
            if self.rx.len() < self.want {
                return Ok(());
            }
            let mut req = std::mem::take(&mut self.rx);
            req.truncate(self.want);
            let mut sdu = vec![0xBE, 0xEF, 4, 1, self.sid];
            // each byte tells its address: page number, then offset
            sdu.extend((0..self.page).map(|i| if i % 2 == 0 { req[7] } else { i as u8 }));
            self.requests.lock().unwrap().push(req);
            self.queue([0x02, 0x11, 0x22, 0, 0, 0, 0, 0]); // stray reply to skip
            // a cut-off first frame is noise
            self.out.push(crate::phy::CanFrame {
                id: rt_core::ssm::CAN_RESP_ECU,
                data: vec![0x10],
            });
            let mut first = [
                0x10 | (sdu.len() >> 8) as u8,
                sdu.len() as u8,
                0,
                0,
                0,
                0,
                0,
                0,
            ];
            first[2..].copy_from_slice(&sdu[..6]);
            self.queue(first);
            self.held = sdu[6..]
                .chunks(7)
                .enumerate()
                .map(|(i, part)| {
                    let mut f = [0xCC; 8];
                    f[0] = 0x20 | ((i + 1) & 0x0F) as u8;
                    f[1..=part.len()].copy_from_slice(part);
                    f
                })
                .collect();
            Ok(())
        }
    }

    fn raw_read(sid: u8, page: usize, batch: bool) -> (Result<Vec<u8>>, Vec<Vec<u8>>, u64) {
        let kernel = RawKernel {
            sid,
            page,
            batch,
            ..Default::default()
        };
        let requests = kernel.requests.clone();
        let mut ecu = SsmCan::new(Box::new(kernel), crate::ssm_can::Endpoint::Ecu);
        let progress = BackupProgress::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        let image = ecu.denso_read_area(0x00_1000, 2560, 1024, &progress, deadline, true);
        let requests = requests.lock().unwrap().clone();
        (
            image,
            requests,
            progress.pages_done.load(Ordering::Relaxed).into(),
        )
    }

    #[test]
    fn raw_read_asks_for_each_page_once_and_joins_them() {
        let expected: Vec<u8> = (0..2560usize)
            .map(|i| {
                if i % 2 == 0 {
                    0x10 + (i / 1024 * 4) as u8
                } else {
                    i as u8
                }
            })
            .collect();
        for batch in [false, true] {
            let (image, requests, pages) = raw_read(0x43, 1024, batch);
            assert!(image.unwrap() == expected, "batch {batch}");
            assert_eq!(pages, 3);
            let request = |hi: u8| vec![0xBE, 0xEF, 0, 7, 3, 0, 0, hi, 0, 4, 0];
            assert_eq!(requests, [request(0x10), request(0x14), request(0x18)]);
        }
    }

    #[test]
    fn raw_read_stops_at_the_first_bad_page() {
        for (sid, page, text) in [
            (0x7F, 1024, "kernel error reply 0x7F"),
            (0x43, 1000, "1000 bytes"),
        ] {
            let (image, requests, pages) = raw_read(sid, page, false);
            let error = image.unwrap_err().to_string();
            assert!(error.contains(text), "{error}");
            assert_eq!((requests.len(), pages), (1, 0));
        }
    }

    #[test]
    fn shared_id_does_not_prove_resident_build() {
        let id = "FastECU Subaru SH7058 iso15765 Kernel v1.00\0";
        let bench = BackupProfile::Sh7058DensoCan1MiB;
        let bundled = BackupProfile::BundledSh7058Read;
        assert!(verified_resident(Some(bench), bench, id));
        assert!(!verified_resident(None, bench, id));
        assert!(!verified_resident(Some(bundled), bench, id));
        assert!(!verified_resident(Some(bench), bundled, id));
        assert!(!verified_resident(Some(bench), bench, "other kernel"));
    }

    #[test]
    #[ignore = "requires an independently supplied RLIVETUNER_KERNEL file, no hardware"]
    fn external_kernel_matches_bench_pin() {
        let bytes = BackupProfile::Sh7058DensoCan1MiB.kernel().unwrap();
        assert_eq!(bytes.len(), 6428);
    }

    #[test]
    fn external_kernel_rejects_missing_and_unknown_files() {
        let path = std::env::temp_dir().join(format!("rt-invalid-kernel-{}", std::process::id()));
        std::fs::write(&path, [0u8; 6428]).unwrap();
        let result = read_verified_kernel(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(result, Err(Error::Config(_))));
        assert!(matches!(read_verified_kernel(&path), Err(Error::Config(_))));
    }

    #[test]
    fn keystream_matches_reference_shape() {
        // golden values from a faithful C-semantics transcription of
        // FastECU calculate_seed_key/calculate_payload (uint16 truncation,
        // uint32 index, promotion exactly as the C reference)
        for (seed, key) in [
            (0x0000_0000u32, 0x9671_2FA4u32),
            (0x0000_0001, 0xEE31_4EA2),
            (0x1234_5678, 0x59A0_4967),
            (0xDEAD_BEEF, 0xB6F5_2421),
            (0xFFFF_FFFF, 0x26E6_DB59),
            (0x8000_0000, 0xCEC0_EF7C),
        ] {
            assert_eq!(subaru_stock_seed_key(seed), key, "seed {seed:08X}");
        }
        for (word, enc) in [
            (0x0000_0000u32, 0xE7E2_1430u32),
            (0x0102_0304, 0xA1B0_3ADD),
            (0xDEAD_BEEF, 0x5939_1D81),
            (0xFFFF_FFFF, 0x9655_4F6E),
            (0x8000_0000, 0xFB58_9590),
        ] {
            assert_eq!(
                payload_encrypt(&word.to_be_bytes(), CAN_EKEY),
                enc.to_be_bytes().to_vec(),
                "word {word:08X}"
            );
        }
    }
}
