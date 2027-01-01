// FastECU protocol adaptation by RLiveTuner contributors, 2026-12-30.
// FastECU-derived portions remain under GNU GPL v3. No warranty.
// See LICENSES/GPL-3.0.txt and THIRD_PARTY.md.

//! Loading the flash kernel into an SH7055 or SH7058 ECU over K-Line, ported
//! from FastECU `flash_ecu_subaru_denso_sh705x_kline.cpp`. Once the kernel
//! runs, `denso_backup` and `denso_write` drive it as they do over CAN: the
//! command set is the same, and only the framing differs.
//!
//! Tested against a simulated ECU only. The seed table and the upload cipher
//! are also present in the stock ROMs of these ECUs.

use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};
use rt_core::security::{KEYMAT_SH705X_KLINE, calculate_key_from_seed};

use super::SsmCan;
use super::denso_backup::{BackupProgress, PHASE_SECURITY, payload_encrypt};
use crate::openport::kline::SSM_BAUD;

/// Speed at which the boot code takes the kernel.
const UPLOAD_BAUD: u32 = 15_625;
/// Speed of the running kernel.
pub(super) const KERNEL_BAUD: u32 = 62_500;
const BLOCK: usize = 0x80;
const EKEY: [u16; 4] = [0x7856, 0xCE22, 0xF513, 0x6E86];
const REPLY: Duration = Duration::from_secs(3);

/// The kernel as it goes over the line: a last word makes the low half of the
/// sum of all words 0x5AA5, and everything is encrypted.
fn upload_payload(kernel: &[u8]) -> Vec<u8> {
    let mut payload = kernel.to_vec();
    payload.resize((kernel.len() + 2).next_multiple_of(4) - 2, 0);
    let words = payload.chunks(4).map(|word| match *word {
        [_, _, hi, lo] => u16::from_be_bytes([hi, lo]),
        _ => 0, // the high half of the last word
    });
    let sum = words.fold(0u16, u16::wrapping_add);
    payload.extend(0x5AA5u16.wrapping_sub(sum).to_be_bytes());
    payload_encrypt(&payload, EKEY)
}

impl SsmCan {
    fn kline_baud(&mut self, baud: u32) -> Result<()> {
        self.phy
            .kline()
            .ok_or_else(|| Error::Config("K-Line channel not open".into()))?
            .set_baud(baud)
    }

    /// Whatever the kernel phase did, the application speaks SSM next.
    pub(super) fn kline_back_to_ssm(&mut self) {
        if let Err(e) = self.kline_baud(SSM_BAUD) {
            log::warn!("K-Line speed not reset: {e}");
        }
    }

    /// One request of the entry, which must be answered with `expect`.
    fn kline_step(&mut self, request: &[u8], expect: &[u8], deadline: Instant) -> Result<Vec<u8>> {
        let reply = self.denso_iso_xfer(request, expect[0], REPLY, deadline, false)?;
        if !reply.starts_with(expect) {
            return Err(Error::BadResponse(format!(
                "SID 0x{:02X}: reply [{}]",
                request[0],
                super::denso_backup::hex_head(&reply, 8)
            )));
        }
        Ok(reply)
    }

    /// Unlock the application and enter its programming session.
    pub(super) fn kline_entry(
        &mut self,
        progress: &BackupProgress,
        deadline: Instant,
    ) -> Result<()> {
        self.kline_baud(SSM_BAUD)?;
        std::thread::sleep(Duration::from_millis(100));
        self.kline_step(&[0x81], &[0xC1], deadline)?;
        self.kline_step(&[0x83, 0x00], &[0xC3], deadline)?;
        progress.set(PHASE_SECURITY);
        let reply = self.kline_step(&[0x27, 0x01], &[0x67, 0x01], deadline)?;
        let Some(&seed) = reply.get(2..).and_then(|rest| rest.first_chunk::<4>()) else {
            return Err(Error::BadResponse("malformed seed reply".into()));
        };
        let [a, b, c, d] = calculate_key_from_seed(seed, &KEYMAT_SH705X_KLINE);
        self.kline_step(&[0x27, 0x02, a, b, c, d], &[0x67, 0x02], deadline)?;
        self.kline_step(&[0x10, 0x85, 0x02], &[0x50], deadline)?;
        Ok(())
    }

    /// Send the kernel to `start` in ECU RAM and jump to it.
    pub(super) fn kline_upload(
        &mut self,
        start: u32,
        kernel: &[u8],
        deadline: Instant,
    ) -> Result<()> {
        self.kline_baud(UPLOAD_BAUD)?;
        let payload = upload_payload(kernel);
        let [_, a, b, c] = start.to_be_bytes();
        let [_, x, y, z] = (payload.len() as u32).to_be_bytes();
        self.kline_step(&[0x34, a, b, c, 0x04, x, y, z], &[0x74], deadline)?;
        for (addr, block) in (start..).step_by(BLOCK).zip(payload.chunks(BLOCK)) {
            let [_, a, b, c] = addr.to_be_bytes();
            let request = [&[0x36, a, b, c], block].concat();
            self.kline_step(&request, &[0x76], deadline)?;
        }
        self.kline_step(&[0x31, 0x01, 0x01], &[0x71], deadline)?;
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::super::denso_backup::{BackupProfile, crypt_step};
    use super::super::denso_write::{WriteProgress, crc32};
    use super::*;
    use crate::openport::{OpenPortIso15765, OpenportTransport};
    use crate::phy::Transport;
    use crate::ssm_can::Endpoint;

    const SEED: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

    #[derive(PartialEq, Debug)]
    enum Mode {
        App,
        Upload,
        Kernel,
    }

    /// An OpenPort with an SH7055 or SH7058 ECU on its K-Line and nothing on
    /// CAN. Bytes sent at another speed than the ECU's are noise to it.
    struct Cable {
        profile: BackupProfile,
        id: [u8; 5],
        mode: Mode,
        baud: u32,
        line: Vec<u8>,
        payload: Option<(String, usize)>,
        out: VecDeque<u8>,
        ram: Vec<u8>,
        flash: Vec<u8>,
        buffer: Vec<u8>,
        writable: bool,
        rpm: u16,
        /// spoil the sum of this many page replies
        spoil: usize,
        sids: Vec<u8>,
    }

    fn sum(bytes: &[u8]) -> u8 {
        bytes.iter().fold(0, |s: u8, b| s.wrapping_add(*b))
    }

    fn decrypt(word: [u8; 4]) -> [u8; 4] {
        let mut word = u32::from_be_bytes(word).rotate_left(16);
        for key in EKEY.into_iter().rev() {
            let lo = word >> 16;
            let hi = (word ^ crypt_step(lo, key)) & 0xFFFF;
            word = hi << 16 | lo;
        }
        word.to_be_bytes()
    }

    impl Cable {
        fn new(profile: BackupProfile, id: [u8; 5]) -> Self {
            let len = profile.spec().flash_len as usize;
            let mut flash: Vec<u8> = (0..len).map(|i| (i / 7 + i / 1024) as u8).collect();
            let table = len - 0x480;
            flash[table..table + 0x100].fill(0);
            flash[table..table + 4].copy_from_slice(&0x2000u32.to_be_bytes());
            let last = (table - 0x89) as u32;
            flash[table + 4..table + 8].copy_from_slice(&last.to_be_bytes());
            rt_core::rom_identity::fix_checksums(&mut flash).unwrap();
            Self {
                profile,
                id,
                mode: Mode::App,
                baud: 0,
                line: vec![],
                payload: None,
                out: VecDeque::new(),
                ram: vec![],
                flash,
                buffer: vec![0; 0x1000],
                writable: false,
                rpm: 0,
                spoil: 0,
                sids: vec![],
            }
        }

        /// Bytes from the ECU, in the records that the cable makes of them.
        fn receive(&mut self, bytes: &[u8]) {
            let mut record = |status: u8, data: &[u8]| {
                self.out.extend(b"ar3");
                self.out.push_back(data.len() as u8 + 1);
                self.out.push_back(status);
                self.out.extend(data);
            };
            record(0x80, &[0, 0, 0, 1]);
            for part in bytes.chunks(80) {
                record(0, part);
            }
            record(0x40, &[0, 0, 0, 2]);
        }

        fn ssm(&mut self, frame: &[u8]) {
            let (body, check) = frame.split_at(frame.len() - 1);
            assert_eq!(body[..3], [0x80, 0x10, 0xF0]);
            assert_eq!(
                (usize::from(body[3]), check[0]),
                (body.len() - 4, sum(body))
            );
            let kernel_at = self.profile.spec().kernel_start;
            let reply: Vec<u8> = match &body[4..] {
                [0xBF] => [&[0xFF, 1, 2, 3], &self.id[..], &[0; 8]].concat(),
                [0xA8, 0, 0, 0, 0x0E, 0, 0, 0x0F, 0, 0, 0x10] => {
                    let [hi, lo] = (self.rpm * 4).to_be_bytes();
                    vec![0xE8, hi, lo, 0]
                }
                [0x81] => vec![0xC1, 0xEF, 0x8F],
                [0x83, 0] => vec![0xC3, 0, 1, 2],
                [0x27, 1] => [&[0x67, 1], &SEED[..]].concat(),
                [0x27, 2, key @ ..] => {
                    assert_eq!(key, calculate_key_from_seed(SEED, &KEYMAT_SH705X_KLINE));
                    vec![0x67, 2]
                }
                [0x10, 0x85, 2] => {
                    self.mode = Mode::Upload;
                    vec![0x50, 0x85]
                }
                [0x34, a, b, c, 4, len @ ..] => {
                    assert_eq!([0xFF, *a, *b, *c], kernel_at.to_be_bytes());
                    let want = u32::from_be_bytes([0, len[0], len[1], len[2]]) as usize;
                    let size = self.profile.kernel().unwrap().len();
                    assert_eq!(want, size + 4);
                    vec![0x74, 0x84]
                }
                [0x36, a, b, c, data @ ..] => {
                    let at = u32::from_be_bytes([0xFF, *a, *b, *c]) - kernel_at;
                    assert_eq!(at as usize, self.ram.len());
                    for word in data.as_chunks().0 {
                        self.ram.extend(decrypt(*word));
                    }
                    vec![0x76]
                }
                [0x31, 1, 1] => {
                    let words = self.ram.as_chunks().0.iter();
                    let total = words.fold(0u32, |s, w| s.wrapping_add(u32::from_be_bytes(*w)));
                    assert_eq!(total & 0xFFFF, 0x5AA5);
                    let kernel = self.profile.kernel().unwrap();
                    assert!(self.ram.starts_with(&kernel));
                    self.mode = Mode::Kernel;
                    vec![0x71]
                }
                other => panic!("unexpected request {other:02X?}"),
            };
            let mut frame = vec![0x80, 0xF0, 0x10, reply.len() as u8];
            frame.extend(reply);
            frame.push(sum(&frame));
            self.receive(&frame);
        }

        fn kernel(&mut self, frame: &[u8]) {
            let (body, check) = frame.split_at(frame.len() - 1);
            assert_eq!(body[..2], [0xBE, 0xEF]);
            let len = usize::from(u16::from_be_bytes([body[2], body[3]]));
            assert_eq!((len, check[0]), (body.len() - 4, sum(body)));
            let sid = body[4];
            self.sids.push(sid);
            let args = &body[5..];
            let at = |i: usize| u32::from_be_bytes(args[i..i + 4].try_into().unwrap()) as usize;
            let mut reply = vec![sid | 0x40];
            match sid {
                1 => {
                    let family = match self.profile {
                        BackupProfile::KLineSh7055 => "SH7055",
                        _ => "SH7058",
                    };
                    reply.extend(format!("FastECU Subaru {family} K-Line Kernel v1.00").bytes());
                }
                2 => reply.extend(crc32(&self.flash[at(0)..at(0) + at(4)]).to_be_bytes()),
                3 => {
                    let len = usize::from(u16::from_be_bytes([args[4], args[5]]));
                    reply.extend(&self.flash[at(0)..at(0) + len]);
                }
                4 => reply.extend([2, 0x30, 0, 0]),
                5 => reply.extend(0x200u32.to_be_bytes()),
                6 => reply.extend(0x1000u32.to_be_bytes()),
                0x20 | 0x21 => self.writable = sid == 0x20,
                0x22 => {
                    let start = at(0) % 0x1000;
                    self.buffer[start..start + 0x200].copy_from_slice(&args[4..]);
                }
                0x23 | 0x24 => {
                    assert_eq!(args[4..6], [0x10, 0]);
                    assert_eq!(at(6) as u32, crc32(&self.buffer));
                    if sid == 0x24 && self.writable {
                        let start = at(0);
                        self.flash[start..start + 0x1000].copy_from_slice(&self.buffer);
                    }
                }
                0x25 => {
                    let blocks = self.profile.spec().flash_blocks();
                    let block = blocks.iter().find(|b| b.0 as usize == at(0)).unwrap();
                    if self.writable {
                        self.flash[at(0)..at(0) + block.1 as usize].fill(0xFF);
                    }
                }
                other => panic!("unexpected kernel command {other:02X}"),
            }
            let mut frame = vec![0xBE, 0xEF];
            frame.extend((reply.len() as u16).to_be_bytes());
            frame.extend(reply);
            frame.push(sum(&frame));
            if sid == 3 && self.spoil > 0 {
                self.spoil -= 1;
                *frame.last_mut().unwrap() ^= 1;
            }
            self.receive(&frame);
        }

        fn command(&mut self, line: &str, payload: &[u8]) {
            let words: Vec<&str> = line.split_whitespace().collect();
            let seq = words.last().unwrap();
            let answer = match words[0] {
                "ati" => "ari main code version : 1.17.4877\r\n".into(),
                "atr" => format!("arr 16 13800 {seq}\r\n"),
                "att6" => format!("are 9 {seq}\r\n"), // nobody on CAN
                "att3" => {
                    match (&self.mode, self.baud) {
                        (Mode::App, SSM_BAUD) | (Mode::Upload, UPLOAD_BAUD) => self.ssm(payload),
                        (Mode::Kernel, KERNEL_BAUD) => self.kernel(payload),
                        _ => {}
                    }
                    format!("aro {seq}\r\n")
                }
                other => {
                    if other == "ato3" {
                        assert_eq!(words[1..3], ["512", "4800"]);
                        self.baud = SSM_BAUD;
                    } else if other == "ats3" && words[1] == "1" {
                        self.baud = words[2].parse().unwrap();
                    }
                    match other.strip_prefix("atf") {
                        Some(proto) => format!("arf{proto} 0 {seq}\r\n"),
                        None => format!("aro {seq}\r\n"),
                    }
                }
            };
            // The confirmation follows what the ECU already said.
            self.out.extend(answer.bytes());
        }
    }

    #[derive(Clone)]
    struct Shared(Arc<Mutex<Cable>>);

    impl OpenportTransport for Shared {
        fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut c = self.0.lock().unwrap();
            for &byte in data {
                c.line.push(byte);
                if let Some((command, want)) = c.payload.take() {
                    if c.line.len() == want {
                        let payload = std::mem::take(&mut c.line);
                        c.command(&command, &payload);
                    } else {
                        c.payload = Some((command, want));
                    }
                } else if byte == b'\n' {
                    let line = String::from_utf8(std::mem::take(&mut c.line)).unwrap();
                    let line = line.trim();
                    let words: Vec<&str> = line.split(' ').collect();
                    let want = match &line[..line.len().min(3)] {
                        "" => continue,
                        "att" => words[1].parse().unwrap(),
                        "atf" => {
                            words[3].parse::<usize>().unwrap() * if words[1] == "3" { 3 } else { 2 }
                        }
                        _ => 0,
                    };
                    if want == 0 {
                        c.command(line, &[]);
                    } else {
                        c.payload = Some((line.to_owned(), want));
                    }
                }
            }
            Ok(data.len())
        }
        fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
            let mut c = self.0.lock().unwrap();
            let n = max.min(c.out.len());
            Ok(c.out.drain(..n).collect())
        }
        fn clear_input(&mut self) {
            self.0.lock().unwrap().out.clear();
        }
    }

    fn connect(profile: BackupProfile, id: [u8; 5]) -> (SsmCan, Arc<Mutex<Cable>>) {
        let cable = Arc::new(Mutex::new(Cable::new(profile, id)));
        let phy = OpenPortIso15765::with_transport(Shared(cable.clone()));
        let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        ecu.initialize().unwrap();
        ecu.ecu_init().unwrap();
        (ecu, cable)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// Find the ECU on K-Line, choose its kernel, read it, and write it.
    fn round_trip(profile: BackupProfile, id: [u8; 5]) {
        let (mut ecu, cable) = connect(profile, id);
        assert_eq!(ecu.transport(), Transport::KLine);
        let id: String = id.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(ecu.ecu_id.as_deref(), Some(&*id));
        let found = ecu.denso_backup_profile().map(|s| s.name);
        let kernel = BackupProfile::detect_kernel(found).unwrap();
        assert_eq!((kernel.profile, kernel.write_blocked), (profile, None));
        ecu.require_standstill().unwrap();
        cable.lock().unwrap().rpm = 800;
        let error = ecu.require_standstill().unwrap_err().to_string();
        assert!(error.contains("800 rpm"), "{error}");

        // one spoilt page is asked for again
        cable.lock().unwrap().spoil = 1;
        let read = ecu
            .backup_ecu_flash(profile, &BackupProgress::default(), deadline())
            .unwrap();
        assert!(read == cable.lock().unwrap().flash);
        // the application is asked at its own speed afterwards
        assert_eq!(cable.lock().unwrap().baud, SSM_BAUD);

        let mut image = read.clone();
        image[0x5_0123] ^= 0x55;
        rt_core::rom_identity::fix_checksums(&mut image).unwrap();
        let mut write = |image: &[u8], dry_run| {
            let progress = WriteProgress::default();
            ecu.flash_ecu_image(profile, image, dry_run, false, &progress, deadline())
        };
        let mut other_board = image.clone();
        other_board[0x20] ^= 1;
        cable.lock().unwrap().sids.clear();
        let error = write(&other_board, false).unwrap_err();
        assert!(matches!(error, Error::WrongEcuType(_)), "{error}");
        assert!(cable.lock().unwrap().sids.iter().all(|sid| *sid <= 3));
        assert!(write(&image, true).unwrap().consistent());
        assert!(read == cable.lock().unwrap().flash);
        let report = write(&image, false).unwrap();
        assert!(report.consistent() && report.changed_before == 2);
        assert!(image == cable.lock().unwrap().flash);
    }

    #[test]
    fn k_line_ecus_are_found_read_and_written_with_their_own_kernel() {
        let dir = std::env::temp_dir().join(format!("rlt-kline-defs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (id, method, processor) in [
            ("AB00000055", "sti04", "SH7055"),
            ("AB00000058", "sti05", "SH7058"),
            ("AB000000CA", "subarucan", "SH7058"),
        ] {
            let xml = format!(
                "<rom><romid><ecuid>{id}</ecuid><memmodel>{processor}</memmodel>\
                 <flashmethod>{method}</flashmethod></romid></rom>"
            );
            std::fs::write(dir.join(format!("{id}.xml")), xml).unwrap();
        }
        rt_core::flash_method::use_definitions(Some(dir.clone()));
        round_trip(BackupProfile::KLineSh7055, [0xAB, 0, 0, 0, 0x55]);
        round_trip(BackupProfile::KLineSh7058, [0xAB, 0, 0, 0, 0x58]);
        // An ECU that should be on CAN gets no kernel over K-Line, and neither
        // does one that no definition knows.
        for (last, reason) in [(0xCA, "other wire"), (0x01, "No ECUFlash definition")] {
            let (ecu, _) = connect(BackupProfile::KLineSh7058, [0xAB, 0, 0, 0, last]);
            let error = ecu.detect_flash().map(|s| s.name).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_adapter_with_no_ecu_stays_on_can() {
        let cable = Arc::new(Mutex::new(Cable::new(BackupProfile::KLineSh7055, [1; 5])));
        cable.lock().unwrap().mode = Mode::Kernel; // deaf to SSM
        let phy = OpenPortIso15765::with_transport(Shared(cable));
        let mut ecu = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        ecu.initialize().unwrap();
        assert!(matches!(ecu.ecu_init(), Err(Error::OpenPortTimeout)));
        assert_eq!(ecu.transport(), Transport::Can);
    }
}
