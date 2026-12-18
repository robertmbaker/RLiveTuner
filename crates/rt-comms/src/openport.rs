// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021, 2026 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Native Tactrix OpenPort 2.0 physical layer (no J2534 DLL).
//!
//! Port of PyRRhic's bench-verified `pyrrhic/comms/phy/openport.py`.
//!
//! The OpenPort 2.0 presents a USB CDC-ACM interface, which Windows binds
//! to the inbox `usbser.sys` as a plain COM port (and Linux/macOS expose
//! as a tty). Everything the vendor's 32-bit-only `op20pt32.dll` does on
//! top of its proprietary kernel driver is reproduced here directly over
//! the serial link, so this phy works with no vendor driver, DLL, or
//! registry entries.
//!
//! Wire protocol is the cable's `at`/`ar` command language, per the
//! byte-for-byte command sequences the genuine Tactrix DLL (1.02.0.4868)
//! sends, as independently documented by the clean-room openport-j2534
//! and op2j2534 projects:
//!
//! ```text
//! command:  at<verb><proto> <args...> <seq>\r\n [binary payload]
//! reply:    ar<type> [<args...>] <seq>\r\n
//!
//! ati                        -> ari main code version : 1.17.4877
//! ato<proto> <flags> <baud> 0 <seq>     open channel (4th field ignored)
//! atc<proto> <seq>                      close channel
//! ats<proto> <param> <value> <seq>      SET_CONFIG
//! atg<proto> <param> <seq>              GET_CONFIG
//! atf<proto> <type> <txflags> <len> <seq>\r\n <mask..><pattern..>[<flow..>]
//! att<proto> <len> <txflags> <budget_us> <seq>\r\n <id:4BE><data..>
//! atm<proto> <interval_us> 0 <txflags> <len> <seq>\r\n <payload>
//! atn<proto> <msg_id> <seq> / atk<proto> <filter_id|-1> <seq>
//! atr <pin> <seq>                       analog read (pin 16 = VBAT)
//! ```
//!
//! Received frames arrive as binary records interleaved with ASCII
//! replies:
//!
//! ```text
//! 'a' 'r' <proto-digit> <len> <RxStatus:1> <Timestamp:4BE us> <ID:4BE> <data..>
//! ```
//!
//! with `len` counting every byte after itself. A frame is *not*
//! delivered until a matching filter exists on the channel. `att`'s
//! budget_us must be nonzero or the firmware never puts the frame on the
//! bus.
//!
//! Bench findings against live firmware 1.17.4877 (cable on USB, no bus),
//! all preserved here:
//!
//! * identify must be sent as `ati\r\n`; a bare `ati` (the vendor DLL's
//!   byte pattern) leaves the firmware's line buffer unterminated and
//!   gloms onto the next command.
//! * channel state PERSISTS across serial reconnects: an abandoned
//!   session holds its channel and a fresh `ato` answers
//!   ERR_CHANNEL_IN_USE(20); `initialize()` recovers with `ata` + retry.
//! * with no bus partner every `att` answers ERR_TIMEOUT(9) once the
//!   transmit budget expires (empty bus expires in ~1.2 s), and a
//!   LOOPBACK echo never rescues the transmit — the host read timeout
//!   MUST out-wait the firmware budget (budget + 700 ms) or the late
//!   reply poisons the next command. Frames the cable emits about OUR
//!   transmit (status 0x10 indication, 0x20 loopback echo, on channel 5
//!   even when configured on channel 6) are filtered out of `read()`.
//! * payloads that confuse the cable's ISO-TP engine draw
//!   ERR_INVALID_MSG(10) and can knock its parser out of step (bisak
//!   sec 9.1). The engine resyncs by dropping bytes and matching seq
//!   numbers on replies, and `write` recovers once with CRLF flush +
//!   `atz` + channel/filter rebuild + retry (the reference driver's
//!   recipe).
//! * on channel 6 the firmware IS the ISO-TP layer: our `write` payload
//!   is a PDU, and the cable prepends the PCI bytes itself — identical
//!   to what it does behind `op20pt32.dll`, so the command stream on the
//!   wire matches the DLL's proven reflash path byte-for-byte.
//!
//! Deviation from the Python: PyRRhic hands raw CAN frames (PCI intact)
//! to `ssm.SSM_CAN._iso_tp_reassemble`. The Rust `phy::Phy` contract has
//! no raw frames for this device (`Framing::Reassembled`: `read()`
//! returns full SSM messages with the PCI stripped), so the ISO-TP
//! deframing from `_iso_tp_reassemble` (SF / FF+CF / driver-stripped
//! detection, CF sequence check mod 16) lives in this phy's `read()`
//! instead. The detection rules are ported verbatim.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};

use crate::phy::{CanFrame, Framing, Phy};

// ---------------------------------------------------------------------------
// Interface discovery
// ---------------------------------------------------------------------------

pub const OP2_VID: u16 = 0x0403;
pub const OP2_PID: u16 = 0xCC4D;

/// Manual port override, accepting `COM8` or `Display Name|COM8`:
/// `RLIVETUNER_OPENPORT_PORT="COM8"`.
pub const OPENPORT_PORT_ENV: &str = "RLIVETUNER_OPENPORT_PORT";

/// Return `[(display_name, port)]` for every attached OpenPort 2.0
/// (VID 0x0403 / PID 0xCC4D), plus any env-override entry.
pub fn find_interfaces() -> Vec<(String, String)> {
    let mut ifaces: Vec<(String, String)> = Vec::new();
    match serialport::available_ports() {
        Ok(ports) => {
            for p in ports {
                if let serialport::SerialPortType::UsbPort(usb) = &p.port_type {
                    if usb.vid == OP2_VID && usb.pid == OP2_PID {
                        ifaces.push((
                            format!("Openport 2.0 ({})", p.port_name),
                            p.port_name.clone(),
                        ));
                    }
                }
            }
        }
        Err(e) => log::warn!("OpenPort port scan failed: {e}"),
    }
    if let Ok(ovr) = std::env::var(OPENPORT_PORT_ENV) {
        let ovr = ovr.trim();
        if !ovr.is_empty() {
            if let Some((name, port)) = ovr.split_once('|') {
                let (name, port) = (name.trim(), port.trim());
                if !port.is_empty() && !ifaces.iter().any(|(_, p)| p == port) {
                    ifaces.push((name.to_string(), port.to_string()));
                }
            } else if !ifaces.iter().any(|(_, p)| p == ovr) {
                ifaces.push((format!("Openport 2.0 ({ovr})"), ovr.to_string()));
            }
        }
    }
    ifaces
}

// ---------------------------------------------------------------------------
// Protocol / error constants (J2534 numbering; kept local so this module
// never needs a J2534 binding or any native library)
// ---------------------------------------------------------------------------

pub mod proto {
    pub const ISO9141: u8 = 3;
    pub const ISO14230: u8 = 4;
    pub const CAN: u8 = 5;
    pub const ISO15765: u8 = 6;
}

pub const TXFLAGS_ISO15765_FRAME_PAD: u8 = 0x40;
/// J2534 CAN_29BIT_ID message flag: extended (29-bit) identifiers.
/// The AT wire carries TxFlags as a decimal integer, so this value
/// (>255) selects extended framing on `att5`/`atm5` — the exact flag
/// ECUFlash/FastECU pass for Subaru DensoCAN bootloader frames.
pub const TXFLAGS_CAN_29BIT_ID: u32 = 0x100;
/// J2534 CAN_ID_BOTH: receive both 11-bit and 29-bit ids on one
/// channel — the Denso BL answers the CHECK with app-level ids that
/// FastECU reads on its 29-bit connection, so receive must be both-wide
pub const TXFLAGS_CAN_ID_BOTH: u32 = 0x800;

// J2534 error codes the cable reports on `are` replies.
pub mod cable_err {
    pub const NOT_SUPPORTED: u16 = 1;
    pub const INVALID_DEVICE_ID: u16 = 2;
    pub const INVALID_PROTOCOL_ID: u16 = 3;
    pub const NULL_PARAMETER: u16 = 5;
    pub const FAILED: u16 = 7;
    pub const NAME_NOT_FOUND: u16 = 8;
    pub const TIMEOUT: u16 = 9;
    pub const INVALID_MSG: u16 = 10;
    pub const EXCEEDED_LIMIT: u16 = 12;
    pub const INVALID_TIME_INTERVAL: u16 = 13;
    pub const PIN_INVALID: u16 = 19;
    pub const CHANNEL_IN_USE: u16 = 20;
    pub const INVALID_FILTER_ID: u16 = 22;
    pub const INVALID_BAUDRATE: u16 = 25;
}

fn cable_err_name(code: u16) -> &'static str {
    match code {
        1 => "ERR_NOT_SUPPORTED",
        2 => "ERR_INVALID_DEVICE_ID",
        3 => "ERR_INVALID_PROTOCOL_ID",
        5 => "ERR_NULL_PARAMETER",
        7 => "ERR_FAILED",
        8 => "ERR_NAME_NOT_FOUND",
        9 => "ERR_TIMEOUT",
        10 => "ERR_INVALID_MSG",
        12 => "ERR_EXCEEDED_LIMIT",
        13 => "ERR_INVALID_TIME_INTERVAL",
        19 => "ERR_PIN_INVALID",
        20 => "ERR_CHANNEL_IN_USE",
        22 => "ERR_INVALID_FILTER_ID",
        25 => "ERR_INVALID_BAUDRATE",
        _ => "ERR_UNKNOWN",
    }
}

/// Cable-reported error; `code` is the standard J2534 error number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CableError {
    pub code: u16,
}

impl CableError {
    pub fn name(&self) -> &'static str {
        cable_err_name(self.code)
    }
}

impl std::fmt::Display for CableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OpenPort error {} ({})", self.code, self.name())
    }
}

/// Everything that can go wrong on the engine layer.
#[derive(Debug)]
pub enum AtError {
    /// The cable answered `are <code> <seq>`.
    Cable(CableError),
    /// The cable never produced a reply carrying our seq suffix.
    Timeout(String),
    /// Serial link failure.
    Io(io::Error),
}

impl std::fmt::Display for AtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtError::Cable(e) => write!(f, "{e}"),
            AtError::Timeout(cmd) => write!(f, "OpenPort command \"{cmd}\" timed out"),
            AtError::Io(e) => write!(f, "OpenPort io error: {e}"),
        }
    }
}

impl From<AtError> for Error {
    fn from(e: AtError) -> Error {
        match e {
            AtError::Cable(CableError {
                code: cable_err::TIMEOUT,
            }) => Error::OpenPortTimeout,
            AtError::Cable(c) => Error::Other(c.to_string()),
            AtError::Timeout(_) => Error::Timeout,
            AtError::Io(e) => Error::Io(e),
        }
    }
}

/// One received ISO15765/CAN frame as the cable reports it (PCI intact);
/// the phy's ISO-TP deframer turns these into `CanFrame`s.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenportMsg {
    pub proto: u8,
    pub rx_status: u8,
    pub timestamp_us: u32,
    pub can_id: u32,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// Byte-level transport under the AT engine. The real port is
/// `SerialTransport` (a `Box<dyn serialport::SerialPort>`); unit tests
/// substitute a scripted fake cable.
///
/// `read_avail` must be non-blocking: return whatever bytes are already
/// buffered (empty vec when none).
pub trait OpenportTransport: Send + 'static {
    fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize>;
    fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>>;
    /// Optional native wait. `None` retains the legacy timed polling path.
    fn wait_input(&mut self, _timeout: Duration) -> Option<io::Result<bool>> {
        None
    }
    fn uses_event_io(&self) -> bool {
        false
    }
    fn clear_input(&mut self) {}

    /// Open this transport by OS port path. Only meaningful for the real
    /// serial transport; fakes report unsupported.
    fn open_path(_path: &str) -> io::Result<Self>
    where
        Self: Sized,
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this transport cannot be opened by port path",
        ))
    }

    fn write_all_bytes(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = self.write_bytes(data)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "write zero"));
            }
            data = &data[n..];
        }
        Ok(())
    }
}

/// Real CDC-ACM serial port bound to the OpenPort 2.0.
pub struct SerialTransport(Box<dyn OpenportTransport>);

struct PollingSerial(Box<dyn serialport::SerialPort>);

impl SerialTransport {
    pub fn open(path: &str) -> io::Result<Self> {
        #[cfg(windows)]
        if std::env::var_os("RLIVETUNER_OPENPORT_LEGACY").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            let port = crate::event_serial::EventSerial::open(path)?;
            log::debug!("OpenPort: using overlapped serial I/O on {path}");
            return Ok(Self(Box::new(port)));
        }
        Self::open_legacy(path)
    }

    /// Original timed-polling backend, for comparisons and compatibility.
    pub fn open_legacy(path: &str) -> io::Result<Self> {
        let port = serialport::new(path, 115200)
            .timeout(Duration::from_millis(50))
            .open()
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self(Box::new(PollingSerial(port))))
    }
}

impl OpenportTransport for SerialTransport {
    fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write_bytes(data)
    }

    fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
        self.0.read_avail(max)
    }

    fn wait_input(&mut self, timeout: Duration) -> Option<io::Result<bool>> {
        self.0.wait_input(timeout)
    }

    fn uses_event_io(&self) -> bool {
        self.0.uses_event_io()
    }

    fn clear_input(&mut self) {
        self.0.clear_input();
    }

    fn open_path(path: &str) -> io::Result<Self> {
        Self::open(path)
    }
}

impl OpenportTransport for PollingSerial {
    fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
        std::io::Write::write(&mut self.0, data)
    }

    fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
        self.0
            .set_timeout(Duration::ZERO)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut buf = vec![0u8; max.min(4096).max(1)];
        match std::io::Read::read(&mut self.0, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn clear_input(&mut self) {
        let _ = self.0.clear(serialport::ClearBuffer::Input);
    }
}

// ---------------------------------------------------------------------------
// AT command engine
// ---------------------------------------------------------------------------

const ASCII_TYPES: &[u8] = b"oeigrfm"; // aro are ari arg arr arf arm
const PROTO_DIGITS: &[u8] = b"123456";

fn hex_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// `att` budget in microseconds: minimum 100 ms (nonzero or the firmware
/// never puts the frame on the bus), matching Python
/// `max(timeout_ms * 1000, 100000) if timeout_ms else 1000000`.
pub fn transmit_budget_us(timeout_ms: u32) -> u64 {
    if timeout_ms == 0 {
        1_000_000
    } else {
        (timeout_ms as u64 * 1000).max(100_000)
    }
}

/// Serial command/reply engine for one OpenPort 2.0. Generic over the
/// transport so unit tests can drive a scripted fake cable.
pub struct AtEngine<T: OpenportTransport> {
    t: T,
    buf: VecDeque<u8>,
    rx: VecDeque<OpenportMsg>, // received OpenportMsg queue
    #[cfg(test)]
    selector_capture: bool,
    #[cfg(test)]
    selector_capture_dropped: u64,
    last_reply: Option<String>, // most recent ASCII reply line
    seq: u32,
    version: Option<String>,
}

impl<T: OpenportTransport> AtEngine<T> {
    pub fn new(transport: T) -> Self {
        let mut eng = Self {
            t: transport,
            buf: VecDeque::new(),
            rx: VecDeque::new(),
            #[cfg(test)]
            selector_capture: false,
            #[cfg(test)]
            selector_capture_dropped: 0,
            last_reply: None,
            seq: 0,
            version: None,
        };
        // bisak 9.1: Tactrix's DLL opens every session with CRLF flushes
        // so a parser left mid-line by an earlier session is realigned.
        let _ = eng.t.write_all_bytes(b"\r\n\r\n");
        eng
    }

    pub fn into_transport(self) -> T {
        self.t
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.t
    }

    // -- low-level stream parsing ------------------------------------------

    /// Pull at most one parseable record off the wire within the budget.
    /// Returns true if a record was consumed.
    fn fill(&mut self, timeout_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if self.parse_buffered() {
                return true;
            }
            match self.t.read_avail(4096) {
                Ok(chunk) if !chunk.is_empty() => {
                    self.buf.extend(chunk);
                    if self.t.uses_event_io() && self.parse_buffered() {
                        return true;
                    }
                }
                Ok(_) => {}
                Err(e) => log::debug!("OpenPort read error: {e}"),
            }
            if Instant::now() < deadline {
                match self
                    .t
                    .wait_input(deadline.saturating_duration_since(Instant::now()))
                {
                    None => std::thread::sleep(Duration::from_millis(1)),
                    Some(Ok(true)) => {}
                    Some(Ok(false)) => return self.parse_buffered(),
                    Some(Err(e)) => {
                        log::debug!("OpenPort input wait failed: {e}");
                        return false;
                    }
                }
            } else {
                if let Ok(chunk) = self.t.read_avail(4096) {
                    self.buf.extend(chunk);
                }
                return self.parse_buffered();
            }
        }
    }

    /// Resynchronization may discard bytes without producing a record.
    fn parse_buffered(&mut self) -> bool {
        loop {
            let before = self.buf.len();
            if self.parse() {
                return true;
            }
            if self.buf.len() == before {
                return false;
            }
        }
    }

    /// Consume one complete record from the head of `buf` if present.
    fn parse(&mut self) -> bool {
        // skip stray line endings / partial bytes
        while matches!(self.buf.front(), Some(b'\r') | Some(b'\n')) {
            self.buf.pop_front();
        }
        if self.buf.len() < 3 {
            return false;
        }
        let a = self.buf[0];
        let r = self.buf[1];
        if a != b'a' || r != b'r' {
            // parser desynchronised; drop one byte and resync (bisak 9.1)
            log::debug!("OpenPort stream resync, dropping {:#04x}", self.buf[0]);
            self.buf.pop_front();
            return false;
        }
        let third = self.buf[2];
        if PROTO_DIGITS.contains(&third) {
            if self.buf.len() < 4 {
                return false;
            }
            let ln = self.buf[3] as usize; // counts every byte after itself
            if self.buf.len() < 4 + ln {
                return false;
            }
            let rec: Vec<u8> = self.buf.drain(0..4 + ln).collect();
            let rec = &rec[4..];
            if ln < 9 {
                log::debug!("OpenPort short RX record len={ln}");
                return true;
            }
            let rx_status = rec[0];
            let timestamp_us = u32::from_be_bytes([rec[1], rec[2], rec[3], rec[4]]);
            let can_id = u32::from_be_bytes([rec[5], rec[6], rec[7], rec[8]]);
            #[cfg(test)]
            if self.selector_capture {
                use rt_core::dynamic_push_v2::{DATA_ID, REQUEST_ID};
                if third == b'5' && matches!(can_id, REQUEST_ID | DATA_ID) {
                    if self.rx.len() < 512 {
                        self.rx.push_back(OpenportMsg {
                            proto: proto::CAN,
                            rx_status,
                            timestamp_us,
                            can_id,
                            data: rec[9..].to_vec(),
                        });
                    } else {
                        self.selector_capture_dropped += 1;
                    }
                }
                return true;
            }
            if rx_status & 0x30 != 0 {
                // 0x10 transmit indication / 0x20 loopback echo (bisak
                // PROTOCOL.md sec 7.2 + 7.7): the cable talking about OUR
                // frame, never bus data. The echo only follows a
                // successful transmit and lands on channel 5 even when
                // LOOPBACK was set on channel 6.
                log::debug!("OpenPort RX status {rx_status:#04x} skipped");
                return true;
            }
            self.rx.push_back(OpenportMsg {
                proto: third - b'0',
                rx_status,
                timestamp_us,
                can_id,
                data: rec[9..].to_vec(),
            });
            true
        } else if ASCII_TYPES.contains(&third) {
            let nl = match self.buf.iter().position(|&b| b == b'\n') {
                Some(i) => i,
                None => return false,
            };
            let raw: Vec<u8> = self.buf.drain(0..=nl).collect();
            let line = String::from_utf8_lossy(&raw).trim().to_string();
            log::debug!("OpenPort reply: {line}");
            self.last_reply = Some(line);
            true
        } else {
            // 'a','r',? — unknown; drop to resync
            self.buf.pop_front();
            false
        }
    }

    // -- command layer ------------------------------------------------------

    /// Send `line` (without seq), attach our seq number, optionally follow
    /// CRLF with a raw payload, and wait for the reply ending with our seq
    /// (suffix match; stale/duplicate seqs are dropped per bisak sec 3).
    /// Returns the reply string.
    pub fn cmd(
        &mut self,
        line: &str,
        payload: Option<&[u8]>,
        wait_ms: u64,
    ) -> std::result::Result<String, AtError> {
        self.seq += 1;
        let seq = self.seq;
        let full = format!("{line} {seq}");
        log::debug!("OpenPort cmd -> {full}");
        if let Some(p) = payload {
            log::debug!("OpenPort cmd payload -> {}", hex_encode(p));
        }
        self.t
            .write_all_bytes(full.as_bytes())
            .map_err(AtError::Io)?;
        self.t.write_all_bytes(b"\r\n").map_err(AtError::Io)?;
        if let Some(p) = payload {
            self.t.write_all_bytes(p).map_err(AtError::Io)?;
        }
        let expect_suffix = format!(" {seq}");
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            self.fill(5);
            let matched = self
                .last_reply
                .as_ref()
                .is_some_and(|reply| reply.ends_with(&expect_suffix));
            if matched {
                // consume it so the next call cannot match the same seq
                let reply = self.last_reply.take().unwrap();
                if reply.starts_with("are") {
                    let fields: Vec<&str> = reply.split_whitespace().collect();
                    let code = fields.get(1).and_then(|s| s.parse().ok()).unwrap_or(7);
                    return Err(AtError::Cable(CableError { code }));
                }
                return Ok(reply);
            }
            // a reply with a stale/absent seq is dropped per bisak sec 3
        }
        // preserve evidence: AtError::Timeout loses the command name when
        // mapped to Error::Timeout, and callers like the DensoBL ENTER
        // spam tolerate transient AT stalls — without this line the cable
        // stall is invisible after the fact.
        log::warn!("OpenPort cmd timed out after {wait_ms} ms: {full}");
        Err(AtError::Timeout(full))
    }

    // -- identify / analog --------------------------------------------------

    /// NOTE: a bare `ati` (the vendor DLL's byte pattern) leaves the
    /// firmware's line buffer unterminated and gloms onto the next
    /// command; `ati\r\n` is answered cleanly (bench-verified).
    pub fn identify(&mut self) -> Option<&str> {
        let _ = self.t.write_all_bytes(b"ati\r\n");
        let deadline = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < deadline {
            self.fill(5);
            if self
                .last_reply
                .as_ref()
                .is_some_and(|r| r.starts_with("ari"))
            {
                let reply = self.last_reply.take().unwrap();
                self.version = Some(reply[4..].trim().to_string());
                return self.version.as_deref();
            }
        }
        None
    }

    /// `arr <pin> <mV> <seq>`
    pub fn read_pin(&mut self, pin: u8) -> std::result::Result<u32, AtError> {
        let r = self.cmd(&format!("atr {pin}"), None, 5000)?;
        r.split_whitespace()
            .nth(2)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| AtError::Io(io::Error::other(format!("bad arr reply: {r}"))))
    }

    // -- channels -----------------------------------------------------------

    pub fn open_channel(
        &mut self,
        proto: u8,
        baud: u32,
        flags: u32,
    ) -> std::result::Result<(), AtError> {
        self.cmd(&format!("ato{proto} {flags} {baud} 0"), None, 500)
            .map(|_| ())
    }

    pub fn close_channel(&mut self, proto: u8) -> std::result::Result<(), AtError> {
        self.cmd(&format!("atc{proto}"), None, 500).map(|_| ())
    }

    pub fn set_config(
        &mut self,
        proto: u8,
        param: u32,
        value: u32,
    ) -> std::result::Result<(), AtError> {
        self.cmd(&format!("ats{proto} {param} {value}"), None, 500)
            .map(|_| ())
    }

    /// `arg<p> <param> <val> <seq>`
    pub fn get_config(
        &mut self,
        proto: u8,
        param: u32,
    ) -> std::result::Result<Option<u32>, AtError> {
        let r = self.cmd(&format!("atg{proto} {param}"), None, 5000)?;
        Ok(r.split_whitespace().nth(2).and_then(|s| s.parse().ok()))
    }

    /// `atf<p> <type> <txflags> <msg_len> <seq>` + payload of whole
    /// `msg_len`-byte messages (mask, pattern, [flow] big-endian CAN ids
    /// for a FLOW_CONTROL_FILTER); `msg_len` is the length of ONE
    /// message. Reply `arf<p> <filter_id> <seq>`.
    pub fn start_filter(
        &mut self,
        proto: u8,
        ftype: u8,
        txflags: u8,
        msg_len: u8,
        payload: &[u8],
    ) -> std::result::Result<u32, AtError> {
        let r = self.cmd(
            &format!("atf{proto} {ftype} {txflags} {msg_len}"),
            Some(payload),
            500,
        )?;
        r.split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| AtError::Io(io::Error::other(format!("bad arf reply: {r}"))))
    }

    pub fn stop_filter(&mut self, proto: u8, filter_id: u32) -> std::result::Result<(), AtError> {
        self.cmd(&format!("atk{proto} {filter_id}"), None, 500)
            .map(|_| ())
    }

    pub fn transmit(
        &mut self,
        proto: u8,
        body: &[u8],
        txflags: u32,
        timeout_ms: u32,
    ) -> std::result::Result<(), AtError> {
        let budget_us = transmit_budget_us(timeout_ms);
        // an empty bus takes ~1.2 s to expire the firmware budget (bisak
        // 9.2); the host must out-wait it or the late reply poisons the
        // next command.
        let wait_ms = budget_us / 1000 + 700;
        self.cmd(
            &format!("att{proto} {} {txflags} {budget_us}", body.len()),
            Some(body),
            wait_ms,
        )
        .map(|_| ())
    }

    /// `arm<p> <msg_id> <seq>`
    pub fn start_periodic(
        &mut self,
        proto: u8,
        interval_us: u32,
        body: &[u8],
        txflags: u32,
    ) -> std::result::Result<u32, AtError> {
        let r = self.cmd(
            &format!("atm{proto} {interval_us} 0 {txflags} {}", body.len()),
            Some(body),
            500,
        )?;
        r.split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| AtError::Io(io::Error::other(format!("bad arm reply: {r}"))))
    }

    pub fn stop_periodic(&mut self, proto: u8, msg_id: u32) -> std::result::Result<(), AtError> {
        self.cmd(&format!("atn{proto} {msg_id}"), None, 500)
            .map(|_| ())
    }

    pub fn close_all(&mut self) {
        let _ = self.cmd("ata", None, 500);
    }

    // -- state reset (used by the ERR_INVALID_MSG recovery) -----------------

    pub fn raw_write(&mut self, data: &[u8]) {
        let _ = self.t.write_all_bytes(data);
    }

    pub fn reset_state(&mut self) {
        self.buf.clear();
        self.rx.clear();
    }

    /// Move every complete frame currently on the wire into the queue.
    pub fn pump_rx(&mut self) {
        for _ in 0..4096 {
            let before = self.buf.len();
            if self.parse() {
                continue;
            }
            // a desync drop shortens buf: keep parsing, don't stop on
            // a parse() that made progress
            if self.buf.len() != before {
                continue;
            }
            match self.t.read_avail(4096) {
                Ok(chunk) if !chunk.is_empty() => self.buf.extend(chunk),
                _ => break,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Phy implementation: OpenPort 2.0 channel 6 (ISO15765)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PartialIsoTp {
    can_id: u32,
    total: usize,
    seq: u32,
    data: Vec<u8>,
}

enum PhySource<T: OpenportTransport> {
    /// Re-open the serial port by OS path on each initialize().
    Path(String),
    /// Fixed transport (unit-test fakes); parked while torn down.
    Cable(Option<T>),
}

/// OpenPort 2.0 channel 6 (ISO15765) — the phy used by Subaru SSM CAN,
/// mirroring the vendor DLL's command stream byte-for-byte (`ato6` +
/// `att6 <len> 64 <budget>`). The firmware runs ISO-TP on this channel:
/// `write` hands it the same PDU the DLL would, and the cable builds the
/// first/consecutive frames exactly as it does behind `op20pt32.dll`.
/// `read()` returns complete PCI-stripped SSM messages
/// (`Framing::Reassembled`).
pub struct OpenPortIso15765<T: OpenportTransport = SerialTransport> {
    source: PhySource<T>,
    eng: Option<AtEngine<T>>,
    baud: u32,
    flags: u32,
    /// The params the genuine Tactrix DLL sends for an ISO15765 channel
    /// (measured: `ats6 30 0` / `ats6 31 0`).
    ioctl: Vec<(u32, u32)>,
    /// FLOW_CONTROL_FILTER (mask, pattern, flow) CAN ids. Defaults match
    /// the J2534 phy: 0xFFFFFFFF / 0x7E8 / 0x7E0.
    flow_filter: (u32, u32, u32),
    filter_id: Option<u32>,
    initialized: bool,
    partial: Option<PartialIsoTp>,
    /// CAN ids of ECU-patch broadcast telemetry (CustomCan mailboxes).
    /// Non-empty => a second, raw CAN channel (proto 5) with one NORMAL
    /// receive filter per id is up; frames land in `raw_inbox` and are
    /// drained via `take_raw` (they survive `clear_buffers`).
    bc_ids: Vec<u32>,
    can_channel_open: bool,
    /// connect flags the CAN protocol slot was last opened with
    /// (0 = standard 11-bit framing; TXFLAGS_CAN_29BIT_ID for the
    /// Denso bootloader path — the firmware keeps one slot per
    /// protocol and 29-bit ids never go out a flags-0 channel)
    can_channel_flags: u32,
    can_filter_ids: Vec<u32>,
    /// NORMAL receive filter (exact DensoBL reply id) active only for a
    /// bootloader handshake; separate from the telemetry filters.
    bl_filter_id: Option<u32>,
    raw_inbox: std::collections::VecDeque<CanFrame>,
}

impl OpenPortIso15765<SerialTransport> {
    /// Resolve an interface display name (from `find_interfaces()`,
    /// including the `RLIVETUNER_OPENPORT_PORT` override) to its port.
    pub fn new(interface_name: &str) -> Result<Self> {
        let map = find_interfaces();
        let port = map
            .iter()
            .find(|(name, path)| name == interface_name || path == interface_name)
            .map(|(_, path)| path.clone())
            .ok_or_else(|| {
                let known: Vec<&str> = map.iter().map(|(n, _)| n.as_str()).collect();
                Error::Config(format!(
                    "Unknown OpenPort interface '{interface_name}' (known: {known:?})"
                ))
            })?;
        Ok(Self::from_path(port))
    }

    /// First discovered/overridden OpenPort 2.0.
    pub fn auto() -> Result<Self> {
        let map = find_interfaces();
        let (_name, port) = map
            .into_iter()
            .next()
            .ok_or_else(|| Error::Config("no OpenPort 2.0 found".to_string()))?;
        Ok(Self::from_path(port))
    }

    fn from_path(port: String) -> Self {
        Self {
            source: PhySource::Path(port),
            eng: None,
            baud: 500_000,
            flags: 0,
            ioctl: vec![(30, 0), (31, 0)], // ISO15765_BS / ISO15765_STMIN
            flow_filter: (
                0x7FF, // standard 11-bit CAN ID
                rt_core::ssm::CAN_RESP_ECU,
                rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
            ),
            filter_id: None,
            initialized: false,
            partial: None,
            bc_ids: Vec::new(),
            can_channel_open: false,
            can_filter_ids: Vec::new(),
            bl_filter_id: None,
            can_channel_flags: 0,
            raw_inbox: std::collections::VecDeque::new(),
        }
    }
}

impl<T: OpenportTransport> OpenPortIso15765<T> {
    /// Drive a caller-provided transport (scripted fake in tests).
    pub fn with_transport(transport: T) -> Self {
        Self {
            source: PhySource::Cable(Some(transport)),
            eng: None,
            baud: 500_000,
            flags: 0,
            ioctl: vec![(30, 0), (31, 0)],
            flow_filter: (
                0x7FF, // standard 11-bit CAN ID
                rt_core::ssm::CAN_RESP_ECU,
                rt_core::ssm::CAN_REQ_PHYSICAL_ECU,
            ),
            filter_id: None,
            initialized: false,
            partial: None,
            bc_ids: Vec::new(),
            can_channel_open: false,
            can_filter_ids: Vec::new(),
            bl_filter_id: None,
            can_channel_flags: 0,
            raw_inbox: std::collections::VecDeque::new(),
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Whether the initialized transport waits for serial input events.
    pub fn uses_event_io(&self) -> bool {
        self.eng.as_ref().is_some_and(|eng| eng.t.uses_event_io())
    }

    pub fn firmware_version(&self) -> Option<&str> {
        self.eng.as_ref().and_then(|e| e.version())
    }

    fn eng_mut(&mut self) -> Result<&mut AtEngine<T>> {
        self.eng
            .as_mut()
            .ok_or_else(|| Error::Other("OpenPort engine is not open".to_string()))
    }

    /// Open the raw CAN channel (proto 5) with one NORMAL receive
    /// filter per configured broadcast id. Only valid after
    /// `initialize()` put an engine on the wire.
    fn open_can_channel(&mut self) -> Result<()> {
        let ids = self.bc_ids.clone();
        let baud = self.baud;
        let mut fids: Vec<u32> = Vec::new();
        let flags = self.can_channel_flags;
        {
            let eng = self.eng_mut()?;
            eng.open_channel(proto::CAN, baud, flags)?;
            for &id in ids.iter().filter(|_| flags == 0) {
                // NORMAL filter (J2534 type 1), 4-byte CAN ids:
                // payload = mask ++ pattern
                let payload = [0xFFFF_FFFFu32.to_be_bytes(), id.to_be_bytes()].concat();
                match eng.start_filter(proto::CAN, 1, 0, 4, &payload) {
                    Ok(fid) => fids.push(fid),
                    Err(e) => {
                        for fid in &fids {
                            let _ = eng.stop_filter(proto::CAN, *fid);
                        }
                        let _ = eng.close_channel(proto::CAN);
                        return Err(e.into());
                    }
                }
            }
        }
        self.can_channel_open = true;
        self.can_filter_ids = fids;
        Ok(())
    }

    fn open_channel_and_filters(&mut self) -> Result<()> {
        // open_channel with the ERR_CHANNEL_IN_USE(20) dance: firmware
        // 1.17 keeps channel state across serial reconnects, so a
        // crashed/abandoned session can hold the channel (bench-verified).
        // ata closes everything; retry once.
        let baud = self.baud;
        let flags = self.flags;
        {
            let eng = self.eng_mut()?;
            match eng.open_channel(proto::ISO15765, baud, flags) {
                Err(AtError::Cable(CableError {
                    code: cable_err::CHANNEL_IN_USE,
                })) => {
                    log::debug!("OpenPort channel in use; ata + retry");
                    eng.close_all();
                    eng.open_channel(proto::ISO15765, baud, flags)?;
                }
                Err(e) => return Err(e.into()),
                Ok(()) => {}
            }
        }
        for (param, value) in self.ioctl.clone() {
            // best-effort: the cable answers ERR_NOT_SUPPORTED for params
            // it does not implement; match the genuine DLL's tolerance
            // rather than failing channel setup
            if let Err(e) = self.eng_mut()?.set_config(proto::ISO15765, param, value) {
                log::debug!("OpenPort SET_CONFIG {param}={value} skipped: {e}");
            }
        }
        // FLOW_CONTROL_FILTER like the J2534 phy: auto flow control keyed
        // to the ECU request id (atf6 3 64 4 + mask/pattern/flow).
        let (mask, pattern, flow) = self.flow_filter;
        let payload = [
            mask.to_be_bytes(),
            pattern.to_be_bytes(),
            flow.to_be_bytes(),
        ]
        .concat();
        let fid = self.eng_mut()?.start_filter(
            proto::ISO15765,
            3,
            TXFLAGS_ISO15765_FRAME_PAD,
            4,
            &payload,
        )?;
        self.filter_id = Some(fid);
        log::debug!("OpenPort flow-control filter id {fid}");
        if !self.bc_ids.is_empty() {
            // parser recovery (atz) wipes every channel and filter:
            // re-arm the broadcast channel best-effort — losing
            // telemetry must not kill the poll path
            if let Err(e) = self.open_can_channel() {
                log::warn!("OpenPort broadcast channel rebuild failed: {e}");
            }
        }
        if self.bl_filter_id.is_some() {
            // an in-flight DensoBL handshake: re-arm the capture filter
            // (a live backup is mid-transaction; recovery must restore
            // the RX subscription or the next BL check fails)
            if !self.can_channel_open
                && let Err(e) = self.open_can_channel()
            {
                log::warn!("OpenPort BL capture channel rebuild failed: {e}");
            }
            if self.can_channel_open {
                match self.eng_mut()?.start_filter(proto::CAN, 1, 0, 4, &[0u8; 8]) {
                    Ok(fid) => self.bl_filter_id = Some(fid),
                    Err(e) => {
                        log::warn!("OpenPort BL capture filter rebuild failed: {e}");
                        self.bl_filter_id = None;
                    }
                }
            }
        }
        self.clear_buffers();
        Ok(())
    }

    /// bisak 9.1: a payload that trips the cable's ISO-TP engine knocks
    /// its line parser out of step; the recovery recipe is CRLF flush +
    /// atz (which wipes channels and filters), then rebuild everything.
    fn recover_parser(&mut self) -> Result<()> {
        log::debug!("OpenPort ERR_INVALID_MSG: parser resync + rebuild");
        let eng = self.eng_mut()?;
        eng.raw_write(b"\r\n\r\n");
        eng.reset_state();
        if let Err(e) = eng.cmd("atz", None, 2000) {
            log::debug!("OpenPort atz during resync: {e}");
        }
        eng.reset_state();
        self.filter_id = None;
        self.partial = None;
        self.open_channel_and_filters()
    }

    // -- extras -------------------------------------------------------------

    /// VBAT pin voltage in millivolts (works with no channel open).
    pub fn read_battery_mv(&mut self) -> Result<u32> {
        if self.eng.is_none() {
            let transport = match &mut self.source {
                PhySource::Path(p) => T::open_path(p).map_err(Error::Io)?,
                PhySource::Cable(slot) => slot
                    .take()
                    .ok_or_else(|| Error::Config("OpenPort transport is in use".to_string()))?,
            };
            let mut eng = AtEngine::new(transport);
            let _ = eng.identify();
            self.eng = Some(eng);
        }
        let mv = self.eng_mut()?.read_pin(16).map_err(Error::from)?;
        if !self.initialized {
            if let Some(eng) = self.eng.take() {
                if let PhySource::Cable(slot) = &mut self.source {
                    *slot = Some(eng.into_transport());
                }
            }
        }
        Ok(mv)
    }

    /// Firmware-scheduled periodic message (jitter-free logging).
    pub fn start_periodic_msg(
        &mut self,
        interval_us: u32,
        can_id: u32,
        payload: &[u8],
        txflags: u32,
    ) -> Result<u32> {
        let body = [can_id.to_be_bytes().as_slice(), payload].concat();
        self.eng_mut()?
            .start_periodic(proto::ISO15765, interval_us, &body, txflags)
            .map_err(Error::from)
    }

    pub fn stop_periodic_msg(&mut self, msg_id: u32) -> Result<()> {
        self.eng_mut()?
            .stop_periodic(proto::ISO15765, msg_id)
            .map_err(Error::from)
    }

    // -- ISO-TP deframing (ported from ssm.SSM_CAN._iso_tp_reassemble) -----
    //
    // The Rust Phy contract says Reassembled: `read()` delivers full
    // SSM messages with the PCI stripped, so the deframer that Python
    // keeps in the protocol layer lives here. Detection rules ported
    // verbatim: FF (0x1_), CF (0x2_) only when a partial is active,
    // SF (0x00 LL, LL in 1..=7, honoring the declared length on a
    // zero-padded frame), and driver-stripped payloads whose first byte
    // >= 0x40 (an SSM service response never collides with the FF/CF
    // nibbles, so detection is unambiguous).

    fn push_message(&mut self, msg: &OpenportMsg, out: &mut Vec<CanFrame>) {
        let body = &msg.data;
        let b0 = match body.first() {
            Some(b) => *b,
            None => return,
        };
        if (b0 & 0xF0) == 0x10 {
            // first frame
            if body.len() < 2 {
                return;
            }
            let total = (((b0 & 0x0F) as usize) << 8) | body[1] as usize;
            let mut p = PartialIsoTp {
                can_id: msg.can_id,
                total,
                seq: 1,
                data: body[2..].to_vec(),
            };
            if p.data.len() >= p.total {
                let data = std::mem::take(&mut p.data);
                self.partial = None;
                out.push(CanFrame {
                    id: msg.can_id,
                    data: data[..total].to_vec(),
                });
            } else {
                self.partial = Some(p);
            }
        } else if self.partial.is_some() && (b0 & 0xF0) == 0x20 {
            // consecutive frame; sequence number is a 4-bit field that
            // wraps mod 16
            let expect_seq = {
                let p = self.partial.as_ref().unwrap();
                if p.can_id != msg.can_id {
                    return;
                }
                p.seq % 16
            };
            if (b0 & 0x0F) as u32 != expect_seq {
                log::debug!(
                    "ISO-TP CF sequence error: got {:#x}, expected {expect_seq}",
                    b0 & 0x0F
                );
                self.partial = None;
                return;
            }
            let done = {
                let p = self.partial.as_mut().unwrap();
                p.data.extend_from_slice(&body[1..]);
                p.seq += 1;
                p.data.len() >= p.total
            };
            if done {
                let p = self.partial.take().unwrap();
                out.push(CanFrame {
                    id: p.can_id,
                    data: p.data[..p.total].to_vec(),
                });
            }
        } else if b0 == 0x00
            && body.len() >= 3
            && (1..=7).contains(&body[1])
            && body.len() >= 2 + body[1] as usize
        {
            // single frame with PCI, honoring the declared length
            // (the frame itself may be ISO15765 zero-padded)
            self.partial = None;
            out.push(CanFrame {
                id: msg.can_id,
                data: body[2..2 + body[1] as usize].to_vec(),
            });
        } else if (1..=7).contains(&b0) && body.len() > b0 as usize {
            // Classic CAN single frame with one-byte PCI and optional padding.
            self.partial = None;
            out.push(CanFrame {
                id: msg.can_id,
                data: body[1..=b0 as usize].to_vec(),
            });
        } else if b0 >= 0x40 {
            // PCI already stripped by the driver: pass through
            out.push(CanFrame {
                id: msg.can_id,
                data: body.to_vec(),
            });
        }
        // anything else (lone CF, malformed SF) is dropped, as in Python
    }
}

fn send_push_control<T: OpenportTransport>(
    phy: &mut OpenPortIso15765<T>,
    frame: [u8; 8],
) -> Result<()> {
    use rt_core::dynamic_push_v2::{DATA_ID, REQUEST_ID};
    if !phy.can_channel_open || !phy.bc_ids.contains(&DATA_ID) {
        return Err(Error::Config("dynamic push CAN channel unavailable".into()));
    }
    let mut body = [0u8; 12];
    body[..4].copy_from_slice(&REQUEST_ID.to_be_bytes());
    body[4..].copy_from_slice(&frame);
    phy.eng_mut()?
        .transmit(proto::CAN, &body, 0, 100)
        .map_err(Error::from)
}

impl<T: OpenportTransport> Phy for OpenPortIso15765<T> {
    fn supports_vehicle_info(&self) -> bool {
        true
    }

    fn battery_mv(&mut self) -> Option<u32> {
        self.read_battery_mv().ok()
    }
    /// the real adapter is the rate limit: every cycle is a full
    /// blocking ISO-TP transaction, so no artificial sleep between
    /// cycles (the 30 Hz app refresh is a UI concern, not a bus one)
    fn paced(&self) -> bool {
        false
    }

    fn initialize(&mut self) -> Result<()> {
        if self.initialized {
            return Ok(());
        }
        let transport = match &mut self.source {
            PhySource::Path(p) => {
                log::debug!(
                    "Initializing OpenPort phy on {p} (proto=6, baud={})",
                    self.baud
                );
                T::open_path(p).map_err(Error::Io)?
            }
            PhySource::Cable(slot) => slot
                .take()
                .ok_or_else(|| Error::Config("OpenPort transport is in use".to_string()))?,
        };
        let mut eng = AtEngine::new(transport);
        let ver = eng.identify().ok_or_else(|| {
            Error::Config("no ari reply — not an OpenPort on that port".to_string())
        })?;
        log::debug!("OpenPort firmware: {ver}");
        self.eng = Some(eng);
        if let Err(e) = self.open_channel_and_filters() {
            if let Some(eng) = self.eng.take() {
                if let PhySource::Cable(slot) = &mut self.source {
                    *slot = Some(eng.into_transport());
                }
            }
            return Err(e);
        }
        self.initialized = true;
        Ok(())
    }

    fn terminate(&mut self) {
        if self.initialized {
            if let Some(eng) = self.eng.as_mut() {
                if let Some(fid) = self.filter_id.take() {
                    let _ = eng.stop_filter(proto::ISO15765, fid);
                }
                for fid in std::mem::take(&mut self.can_filter_ids) {
                    let _ = eng.stop_filter(proto::CAN, fid);
                }
                if self.can_channel_open {
                    let _ = eng.close_channel(proto::CAN);
                    self.can_channel_open = false;
                }
                let _ = eng.close_channel(proto::ISO15765);
            }
        }
        if let Some(eng) = self.eng.take() {
            if let PhySource::Cable(slot) = &mut self.source {
                *slot = Some(eng.into_transport());
            }
            // Path source: dropping the engine closes the serial port.
        }
        self.filter_id = None;
        self.initialized = false;
        self.partial = None;
    }

    fn framing(&self) -> Framing {
        Framing::Reassembled
    }

    fn read(&mut self, num_msgs: usize, timeout_ms: u32) -> Vec<CanFrame> {
        if !self.initialized {
            log::warn!("Read attempted on an uninitialized interface.");
            return Vec::new();
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut msgs = Vec::new();
        while msgs.len() < num_msgs {
            {
                let eng = match self.eng.as_mut() {
                    Some(e) => e,
                    None => break,
                };
                eng.pump_rx();
            }
            while msgs.len() < num_msgs {
                let msg = match self.eng.as_mut() {
                    Some(e) if !e.rx.is_empty() => e.rx.pop_front().unwrap(),
                    _ => break,
                };
                if msg.proto == proto::CAN {
                    // raw broadcast telemetry never enters the
                    // request/response stream; drain via take_raw
                    self.raw_inbox.push_back(CanFrame {
                        id: msg.can_id,
                        data: msg.data,
                    });
                    continue;
                }
                self.push_message(&msg, &mut msgs);
            }
            if msgs.len() >= num_msgs || Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .eng
                .as_mut()
                .and_then(|eng| eng.t.wait_input(remaining))
            {
                None => std::thread::sleep(Duration::from_millis(2)),
                Some(Ok(true)) => {}
                Some(Ok(false)) => break,
                Some(Err(e)) => {
                    log::debug!("OpenPort input wait failed: {e}");
                    break;
                }
            }
        }
        msgs
    }

    fn write(&mut self, can_id: u32, payload: &[u8], timeout_ms: u32) -> Result<()> {
        if !self.initialized {
            return Err(Error::Other("Interface is not initialized!".to_string()));
        }
        let body = [can_id.to_be_bytes().as_slice(), payload].concat();
        log::debug!("OpenPort Write -> {}", hex_encode(&body));
        let result = self.eng_mut()?.transmit(
            proto::ISO15765,
            &body,
            TXFLAGS_ISO15765_FRAME_PAD as u32,
            timeout_ms,
        );
        match result {
            Ok(()) => Ok(()),
            Err(AtError::Cable(CableError {
                code: cable_err::INVALID_MSG,
            })) => {
                // ERR_INVALID_MSG: the cable's parser tripped mid-payload
                // (bisak 9.1). Resync + rebuild the channel once and
                // retry; a second failure surfaces to the caller.
                self.recover_parser()?;
                self.eng_mut()?
                    .transmit(
                        proto::ISO15765,
                        &body,
                        TXFLAGS_ISO15765_FRAME_PAD as u32,
                        timeout_ms,
                    )
                    .map_err(Error::from)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn clear_buffers(&mut self) {
        self.partial = None;
        if let Some(eng) = self.eng.as_mut() {
            // parse everything the cable already delivered BEFORE the
            // purge, then categorize: broadcast records are rescued,
            // stale ISO-TP state is thrown away with the UART FIFO
            eng.pump_rx();
            let n = eng.rx.len();
            for _ in 0..n {
                if let Some(m) = eng.rx.pop_front() {
                    if m.proto == proto::CAN {
                        self.raw_inbox.push_back(CanFrame {
                            id: m.can_id,
                            data: m.data,
                        });
                    }
                }
            }
            // The raw subscription shares this byte stream with ISO-TP.
            // Do not truncate a channel-5 record that pump_rx has begun;
            // its suffix can arrive with the next AT command's reply.
            if self.can_channel_open && eng.buf.iter().take(3).eq(b"ar5") {
                return;
            }
            eng.reset_state();
            eng.t.clear_input();
            eng.pump_rx();
            // records that completed parsing during the purge window
            // are rescued too
            while let Some(m) = eng.rx.pop_front() {
                if m.proto == proto::CAN {
                    self.raw_inbox.push_back(CanFrame {
                        id: m.can_id,
                        data: m.data,
                    });
                }
            }
        }
    }

    fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
        if !self.initialized {
            return Err(Error::Config(
                "broadcast enable before initialize".to_string(),
            ));
        }
        if ids.is_empty() {
            return Ok(false);
        }
        self.bc_ids = ids.to_vec();
        if self.can_channel_open {
            if let Some(eng) = self.eng.as_mut() {
                for fid in std::mem::take(&mut self.can_filter_ids) {
                    let _ = eng.stop_filter(proto::CAN, fid);
                }
                let _ = eng.close_channel(proto::CAN);
            }
            self.can_channel_open = false;
        }
        self.raw_inbox.clear();
        if let Some(eng) = self.eng.as_mut() {
            eng.pump_rx();
            // A queued capability from the old raw subscription is not an
            // idle barrier for the new one. Do not disturb ISO-TP records.
            eng.rx.retain(|record| record.proto != proto::CAN);
        }
        self.open_can_channel()?;
        let pretty: Vec<String> = ids.iter().map(|i| format!("{i:03X}")).collect();
        log::info!("OpenPort broadcast channel up: {}", pretty.join(" "));
        Ok(true)
    }

    fn send_push_v2(&mut self, frame: [u8; 8]) -> Result<()> {
        send_push_control(self, frame)
    }

    fn supports_bl_handshake(&self) -> bool {
        self.initialized
    }

    fn send_bl_frame(&mut self, id: u32, data: &[u8; 8]) -> Result<()> {
        if !self.can_channel_open {
            return Err(Error::Config("bootloader raw CAN channel not open".into()));
        }
        let mut body = [0u8; 12];
        body[..4].copy_from_slice(&id.to_be_bytes());
        body[4..].copy_from_slice(data);
        // Bench 2026-12-03: flagging every frame CAN_29BIT_ID makes the
        // cable emit an EXTENDED frame even for an 11-bit id — the ECU
        // (and its kernel) only listen for standard 0x7E0 and never
        // saw our probes, while our pass-all capture still echoed the
        // extended frame back, hiding the fault. Pick framing by id.
        let flags = if id <= 0x7FF { 0 } else { TXFLAGS_CAN_29BIT_ID };
        self.eng_mut()?
            .transmit(proto::CAN, &body, flags, 300)
            .map_err(Error::from)
    }

    fn set_bl_capture(&mut self, on: bool) -> Result<()> {
        if !self.initialized {
            return Err(Error::Config("bootloader capture before initialize".into()));
        }
        if on {
            if self.bl_filter_id.is_some() {
                return Ok(());
            }
            // proto-6 (ISO15765) owns the single physical CAN slot: a
            // 29-bit+BOTH connect fails ERR_CHANNEL_IN_USE while it is
            // up (bench 2026-12-03), and its flow filter also swallows
            // 0x7E8 before any raw capture sees it. Disconnect it
            // first; teardown restores it via open_channel_and_filters.
            if self.filter_id.take().is_some() {
                let eng = self.eng_mut()?;
                if let Err(e) = eng.close_channel(proto::ISO15765) {
                    log::warn!("OpenPort proto-6 suspend close failed: {e}");
                }
                self.partial = None;
                log::info!("OpenPort proto-6 suspended for raw CAN phase");
            }
            // The firmware keeps ONE CAN protocol slot and the frame
            // width is fixed by its CONNECT flags: a channel opened
            // with flags=0 (the broadcast subscription) never puts a
            // 29-bit id on the wire. The reference flow disconnects
            // app-mode CAN and reconnects with CAN_29BIT_ID for the
            // whole BL phase; mirror that — close the slot, reopen it
            // with extended framing, then arm capture.
            if self.can_channel_open {
                let fids = std::mem::take(&mut self.can_filter_ids);
                let eng = self.eng_mut()?;
                for fid in fids {
                    let _ = eng.stop_filter(proto::CAN, fid);
                }
                if let Err(e) = eng.close_channel(proto::CAN) {
                    log::warn!("OpenPort CAN slot close failed: {e}");
                }
                self.can_channel_open = false;
            }
            self.can_channel_flags = TXFLAGS_CAN_29BIT_ID | TXFLAGS_CAN_ID_BOTH;
            if let Err(e) = self.open_can_channel() {
                log::warn!(
                    "OpenPort 29-bit+BOTH slot open failed ({e}); retrying 29-bit only"
                );
                self.can_channel_flags = TXFLAGS_CAN_29BIT_ID;
                self.open_can_channel()?;
            }
            // Pass-all NORMAL filter (mask 0, pattern 0): the Denso BL
            // answers with app-level ids nobody else uses, and ECUFlash's
            // own CAN read path proves pass-all works on this firmware.
            // The backup engine matches on payload, not id.
            let fid = self
                .eng_mut()?
                .start_filter(proto::CAN, 1, 0, 4, &[0u8; 8])
                .map_err(Error::from)?;
            self.bl_filter_id = Some(fid);
            log::info!("OpenPort DensoBL capture armed (29-bit slot, filter {fid})");
            Ok(())
        } else {
            if let Some(fid) = self.bl_filter_id.take()
                && let Some(eng) = self.eng.as_mut()
            {
                let _ = eng.stop_filter(proto::CAN, fid);
            }
            if self.can_channel_flags != 0 {
                // hand the slot back to standard framing and rebuild
                // the broadcast subscriptions the poll path owns
                let fids = std::mem::take(&mut self.can_filter_ids);
                if let Ok(eng) = self.eng_mut() {
                    for fid in fids {
                        let _ = eng.stop_filter(proto::CAN, fid);
                    }
                    let _ = eng.close_channel(proto::CAN);
                }
                self.can_channel_open = false;
                self.can_channel_flags = 0;
                if !self.bc_ids.is_empty() {
                    if let Err(e) = self.open_can_channel() {
                        log::warn!("OpenPort broadcast channel restore failed: {e}");
                    }
                }
            }
            if self.filter_id.is_none() {
                // bring proto-6 back for normal SSM polling
                if let Err(e) = self.open_channel_and_filters() {
                    log::warn!("OpenPort proto-6 restore failed: {e}");
                }
            }
            Ok(())
        }
    }

    fn start_bl_spam(&mut self, id: u32, data: &[u8; 8], interval_us: u32) -> Result<u32> {
        if !self.can_channel_open {
            return Err(Error::Config("bootloader raw CAN channel not open".into()));
        }
        let mut body = [0u8; 12];
        body[..4].copy_from_slice(&id.to_be_bytes());
        body[4..].copy_from_slice(data);
        self.eng_mut()?
            .start_periodic(proto::CAN, interval_us, &body, TXFLAGS_CAN_29BIT_ID)
            .map_err(Error::from)
    }

    fn stop_bl_spam(&mut self, handle: u32) -> Result<()> {
        self.eng_mut()?
            .stop_periodic(proto::CAN, handle)
            .map_err(Error::from)
    }

    fn take_raw(&mut self) -> Vec<CanFrame> {
        if let Some(eng) = self.eng.as_mut() {
            eng.pump_rx();
            // route ch5 records to the inbox; ch6 records stay queued
            // for the request/response read path, in order
            let n = eng.rx.len();
            for _ in 0..n {
                match eng.rx.pop_front() {
                    Some(m) if m.proto == proto::CAN => self.raw_inbox.push_back(CanFrame {
                        id: m.can_id,
                        data: m.data,
                    }),
                    Some(m) => eng.rx.push_back(m),
                    None => break,
                }
            }
        }
        std::mem::take(&mut self.raw_inbox).into_iter().collect()
    }
}

// ===========================================================================
// Unit tests — scripted fake cable, no hardware
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    mod selector_probe {
        use super::*;
        include!("selector_bench.rs");
    }

    /// Scripted OpenPort 2.0 cable simulator — a port of PyRRhic's
    /// `pyrrhic/tests/comms/phy/openport_sim.py::FakeOpenPort`, modelling
    /// the firmware behaviour the phy depends on (bisak/openport-j2534
    /// PROTOCOL.md): CRLF command lines with optional binary payloads,
    /// seq echo on every reply, `ati` -> `ari`, ERR_CHANNEL_IN_USE(20),
    /// config store, filter/periodic bookkeeping, no-bus -> ERR_TIMEOUT(9)
    /// on `att` (LOOPBACK never rescues it), and the measured 0x10/0x20
    /// self-frames on a successful transmit.
    use std::collections::HashMap;

    struct FakeCable {
        firmware: String,
        vbat_mv: u32,
        out: Vec<u8>, // bytes for the phy to read
        commands: Vec<(String, Option<Vec<u8>>)>,
        inbuf: Vec<u8>,
        expect_payload: usize,
        pending_line: Option<String>,
        pending_payload: Vec<u8>,
        channels: HashMap<u8, (u32, u32)>, // proto -> (baud, flags)
        config: HashMap<(u8, i64), i64>,
        filters: HashMap<(u8, u32), (u8, u8, Vec<Vec<u8>>)>,
        periodics: HashMap<(u8, u32), Vec<u8>>,
        next_filter_id: u32,
        next_periodic_id: u32,
        bus_partner: bool,
        scripted: std::collections::VecDeque<Vec<(u32, Vec<u8>)>>,
        auto_responder: Option<Box<dyn FnMut(u32, &[u8]) -> Option<Vec<u8>> + Send>>,
        fail_next: HashMap<String, u16>,
        ts: u32,
    }

    impl FakeCable {
        fn new() -> Self {
            Self {
                firmware: "1.17.4877".to_string(),
                vbat_mv: 12045,
                out: Vec::new(),
                commands: Vec::new(),
                inbuf: Vec::new(),
                expect_payload: 0,
                pending_line: None,
                pending_payload: Vec::new(),
                channels: HashMap::new(),
                config: HashMap::new(),
                filters: HashMap::new(),
                periodics: HashMap::new(),
                next_filter_id: 0,
                next_periodic_id: 0,
                bus_partner: false,
                scripted: Default::default(),
                auto_responder: None,
                fail_next: HashMap::new(),
                ts: 1000,
            }
        }

        // -- transport duck type -------------------------------------------

        fn feed(&mut self, data: &[u8]) {
            self.inbuf.extend_from_slice(data);
            loop {
                if self.expect_payload > 0 {
                    let take = self.expect_payload.min(self.inbuf.len());
                    self.pending_payload.extend(self.inbuf.drain(..take));
                    self.expect_payload -= take;
                    if self.expect_payload == 0 {
                        let line = self.pending_line.take().unwrap();
                        let payload = std::mem::take(&mut self.pending_payload);
                        self.finish(&line, Some(&payload));
                    } else {
                        return;
                    }
                    continue;
                }
                let nl = match self.inbuf.iter().position(|&b| b == b'\n') {
                    Some(i) => i,
                    None => {
                        // the DLL's identify probe is a bare `ati` with
                        // no terminator
                        if self.inbuf.ends_with(b"ati") {
                            let n = self.inbuf.len();
                            self.inbuf.truncate(n - 3);
                            self.finish("ati", None);
                        }
                        return;
                    }
                };
                let line = String::from_utf8_lossy(&self.inbuf[..nl])
                    .trim()
                    .to_string();
                self.inbuf.drain(..=nl);
                if line.is_empty() {
                    continue;
                }
                let paylen = payload_len(&line);
                if paylen > 0 {
                    self.pending_line = Some(line);
                    self.expect_payload = paylen;
                    continue;
                }
                self.finish(&line, None);
            }
        }

        fn reply(&mut self, text: &str, seq: Option<u32>) {
            self.out.extend_from_slice(text.as_bytes());
            if let Some(s) = seq {
                self.out.extend(format!(" {s}").as_bytes());
            }
            self.out.extend(b"\r\n");
        }

        fn err(&mut self, code: u16, seq: Option<u32>) {
            self.reply(&format!("are {code}"), seq);
        }

        fn push_record(&mut self, proto: u8, status: u8, ts: u32, id: u32, data: &[u8]) {
            let ln = 1 + 4 + 4 + data.len(); // status + ts + id + data
            self.out.extend(b"ar");
            self.out.push(b'0' + proto);
            self.out.push(ln as u8);
            self.out.push(status);
            self.out.extend(ts.to_be_bytes());
            self.out.extend(id.to_be_bytes());
            self.out.extend(data);
        }

        fn finish(&mut self, line: &str, payload: Option<&[u8]>) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let cmd = parts[0].to_string();
            let seq: Option<u32> = if parts.len() > 1 {
                parts[parts.len() - 1].parse().ok()
            } else {
                None
            };
            self.commands
                .push((line.to_string(), payload.map(|p| p.to_vec())));

            if cmd == "ati" {
                self.reply(&format!("ari main code version : {}", self.firmware), None);
                return;
            }
            if cmd == "ata" || cmd == "atz" {
                self.channels.clear();
                self.filters.clear();
                self.periodics.clear();
                self.next_filter_id = 0;
                self.reply("aro", seq);
                return;
            }
            if cmd == "atd" {
                self.channels.clear();
                self.reply("aro", seq);
                return;
            }
            if cmd == "atr" {
                let pin: u8 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                if matches!(pin, 8 | 12 | 16 | 17) {
                    let mv = if pin == 16 { self.vbat_mv } else { 3300 };
                    self.reply(&format!("arr {pin} {mv}"), seq);
                } else {
                    self.err(19, seq);
                }
                return;
            }
            let verb = *cmd.as_bytes().get(2).unwrap_or(&0);
            let proto: u8 = cmd
                .as_bytes()
                .get(3)
                .map(|b| b.wrapping_sub(b'0'))
                .unwrap_or(0);

            match verb {
                b'o' => {
                    // ato<proto> <flags> <baud> 0 <seq>
                    if !matches!(proto, 3..=6) {
                        self.err(3, seq);
                    } else if self.channels.contains_key(&proto) {
                        self.err(20, seq);
                    } else {
                        let baud: u32 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                        let flags: u32 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                        self.channels.insert(proto, (baud, flags));
                        self.reply("aro", seq);
                    }
                }
                b'c' => {
                    self.channels.remove(&proto);
                    self.filters.retain(|(p, _), _| *p != proto);
                    self.reply("aro", seq);
                }
                b's' => {
                    // ats<proto> <param> <value> <seq>
                    let param: i64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                    if matches!(proto, 5 | 6) && !matches!(param, 1 | 3 | 23 | 24 | 30 | 31) {
                        self.err(1, seq);
                    } else {
                        let value: i64 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                        self.config.insert((proto, param), value);
                        self.reply("aro", seq);
                    }
                }
                b'g' => {
                    let param: i64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                    match self.config.get(&(proto, param)) {
                        Some(v) => self.reply(&format!("arg{proto} {param} {v}"), seq),
                        None => self.err(1, seq),
                    }
                }
                b'f' => {
                    // atf<proto> <type> <txflags> <len> <seq> + msgs
                    if !self.channels.contains_key(&proto) {
                        self.err(3, seq);
                        return;
                    }
                    let ftype: u8 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                    if !matches!(ftype, 1 | 2 | 3) {
                        self.err(22, seq);
                        return;
                    }
                    let fid = self.next_filter_id;
                    self.next_filter_id += 1;
                    let ln: usize = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let payload = payload.unwrap_or(&[]);
                    let msgs: Vec<Vec<u8>> = if ln == 0 {
                        Vec::new()
                    } else {
                        payload
                            .chunks(ln)
                            .filter(|c| c.len() == ln)
                            .map(<[u8]>::to_vec)
                            .collect()
                    };
                    let txflags: u8 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                    self.filters.insert((proto, fid), (ftype, txflags, msgs));
                    self.reply(&format!("arf{proto} {fid}"), seq);
                }
                b'k' => {
                    let fid: i64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(-99);
                    if fid == -1 {
                        self.filters.retain(|(p, _), _| *p != proto);
                        self.reply("aro", seq);
                    } else if self.filters.remove(&(proto, fid as u32)).is_some() {
                        self.reply("aro", seq);
                    } else {
                        self.err(22, seq);
                    }
                }
                b't' => {
                    // att<proto> <len> <txflags> <budget> <seq> + payload
                    if !self.channels.contains_key(&proto) {
                        self.err(3, seq);
                        return;
                    }
                    if let Some(code) = self.fail_next.remove("att") {
                        self.err(code, seq);
                        return;
                    }
                    let payload = payload.unwrap_or(&[]);
                    if payload.is_empty() {
                        self.err(7, seq);
                        return;
                    }
                    let budget: i64 = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
                    if budget <= 0 {
                        self.err(9, seq);
                        return;
                    }
                    let body = payload;
                    let can_id: Option<u32> = if body.len() >= 4 {
                        Some(u32::from_be_bytes([body[0], body[1], body[2], body[3]]))
                    } else {
                        None
                    };
                    let data: &[u8] = if body.len() >= 4 { &body[4..] } else { body };
                    if !self.bus_partner {
                        // bare bench: no node ACKs, transmit times out.
                        // LOOPBACK never rescues it — the echo follows a
                        // *successful* transmit (bisak sec 7.7, measured).
                        self.err(9, seq);
                        return;
                    }
                    self.ts += 250;
                    if self.config.get(&(proto, 3)).copied().unwrap_or(0) != 0 {
                        // transmit indication: ar<p> status 0x10, CAN id
                        // in the id field, no data
                        self.push_record(proto, 0x10, self.ts, can_id.unwrap_or(0), &[]);
                        // loopback echo: always channel 5, status 0x20, id
                        // field is four zero bytes instead of the CAN id
                        self.push_record(5, 0x20, self.ts, 0, &[]);
                    }
                    if let Some(records) = self.scripted.pop_front() {
                        for (id, frame) in records {
                            self.push_record(proto, 0, self.ts, id, &frame);
                        }
                    }
                    if self.auto_responder.is_some() {
                        let reply =
                            (self.auto_responder.as_mut().unwrap())(can_id.unwrap_or(0), data);
                        if let Some(reply) = reply {
                            self.ts += 5000;
                            self.push_record(proto, 0x00, self.ts, 0x7E8, &reply);
                        }
                    }
                    self.reply("aro", seq);
                }
                b'm' => {
                    // atm<proto> <interval> 0 <txf> <len> <seq> + payload
                    let mid = self.next_periodic_id;
                    self.next_periodic_id += 1;
                    self.periodics.insert(
                        (proto, mid),
                        payload.map(<[u8]>::to_vec).unwrap_or_default(),
                    );
                    self.reply(&format!("arm{proto} {mid}"), seq);
                }
                b'n' => {
                    let mid: u32 = parts
                        .get(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(u32::MAX);
                    if self.periodics.remove(&(proto, mid)).is_some() {
                        self.reply("aro", seq);
                    } else {
                        self.err(13, seq);
                    }
                }
                _ => self.err(7, seq),
            }
        }
    }

    fn payload_len(line: &str) -> usize {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            return 0;
        }
        let cmd = parts[0];
        if cmd.starts_with("att") {
            // <len> <txflags> <budget> <seq>
            return parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        }
        if cmd.starts_with("atf") {
            // <type> <txflags> <len> <seq>
            let ln: usize = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
            return ln
                * if parts.get(1).copied() == Some("3") {
                    3
                } else {
                    2
                };
        }
        if cmd.starts_with("atm") {
            // <interval> 0 <txflags> <len> <seq>
            return parts.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
        }
        0
    }

    impl OpenportTransport for FakeCable {
        fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
            self.feed(data);
            Ok(data.len())
        }
        fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
            let n = max.min(self.out.len());
            Ok(self.out.drain(..n).collect())
        }
        fn clear_input(&mut self) {
            self.out.clear();
        }
    }

    /// Cable behind a lock so several phy instances can share one cable's
    /// channel state across serial reconnects (the bench-verified
    /// ERR_CHANNEL_IN_USE(20) scenario).
    #[derive(Clone)]
    struct SharedCable(Arc<Mutex<FakeCable>>);

    impl OpenportTransport for SharedCable {
        fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write_bytes(data)
        }
        fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
            self.0.lock().unwrap().read_avail(max)
        }
        fn clear_input(&mut self) {
            self.0.lock().unwrap().clear_input();
        }
    }

    fn rx_record(proto: u8, status: u8, ts: u32, id: u32, data: &[u8]) -> Vec<u8> {
        let ln = 1 + 4 + 4 + data.len();
        let mut v = Vec::new();
        v.extend(b"ar");
        v.push(b'0' + proto);
        v.push(ln as u8);
        v.push(status);
        v.extend(ts.to_be_bytes());
        v.extend(id.to_be_bytes());
        v.extend(data);
        v
    }

    fn init_phy(cable: &Arc<Mutex<FakeCable>>) -> OpenPortIso15765<SharedCable> {
        let mut phy = OpenPortIso15765::with_transport(SharedCable(Arc::clone(cable)));
        phy.initialize().expect("initialize");
        phy
    }

    fn commands(cable: &Arc<Mutex<FakeCable>>) -> Vec<String> {
        cable
            .lock()
            .unwrap()
            .commands
            .iter()
            .map(|(l, _)| l.clone())
            .collect()
    }

    // -- identify / init command stream ------------------------------------

    #[test]
    fn identify_parses_ari_reply() {
        let mut eng = AtEngine::new(FakeCable::new());
        let ver = eng.identify().expect("ari reply").to_string();
        assert!(ver.contains("1.17.4877"), "{ver}");
        assert_eq!(eng.version(), Some(ver.as_str()));
    }

    #[test]
    fn initialize_emits_measured_command_sequence() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let phy = init_phy(&cable);
        assert!(phy.is_initialized());
        let cmds = cable
            .lock()
            .unwrap()
            .commands
            .iter()
            .map(|(line, payload)| (line.clone(), payload.clone()))
            .collect::<Vec<_>>();
        let lines: Vec<&str> = cmds.iter().map(|(l, _)| l.as_str()).collect();
        // identify first (no seq), then channel, configs, flow filter
        assert_eq!(lines[0], "ati");
        assert!(
            lines.iter().any(|l| l.starts_with("ato6 0 500000 0 ")),
            "no ato: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("ats6 30 0 ")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("ats6 31 0 ")),
            "{lines:?}"
        );
        let fp = cmds
            .iter()
            .find(|(l, _)| l.starts_with("atf6 3 64 4 "))
            .map(|(_, p)| p.clone().unwrap_or_default())
            .expect("no atf6 flow filter");
        let expect: Vec<u8> = [0_u8, 0, 7, 0xFF]
            .into_iter()
            .chain(0x7E8u32.to_be_bytes())
            .chain(0x7E0u32.to_be_bytes())
            .collect();
        assert_eq!(fp, expect, "flow filter bytes");
        assert!(phy.firmware_version().unwrap().contains("1.17.4877"));
    }

    #[test]
    fn battery_read_pin16() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = OpenPortIso15765::with_transport(SharedCable(Arc::clone(&cable)));
        let mv = phy.read_battery_mv().expect("arr reply");
        assert_eq!(mv, 12045);
        assert!(!phy.is_initialized());
    }

    // -- channel-in-use recovery (channel state persists across reconnects) --

    #[test]
    fn channel_in_use_recovery_ata_retry() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let phy1 = init_phy(&cable);
        drop(phy1); // walk away without terminate: channel 6 stays open

        let mut phy2 = OpenPortIso15765::with_transport(SharedCable(Arc::clone(&cable)));
        phy2.initialize().expect("ata + retry must recover");
        assert!(phy2.is_initialized());
        let cmds = commands(&cable);
        let ata_at = cmds
            .iter()
            .rposition(|c| c.starts_with("ata "))
            .expect("ata during recovery");
        let ato_after = cmds[ata_at..]
            .iter()
            .any(|c| c.starts_with("ato6 0 500000 0 "));
        assert!(ato_after, "retry ato missing: {cmds:?}");
    }

    // -- write paths ---------------------------------------------------------

    #[test]
    fn write_no_bus_partner_maps_to_err_timeout() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        let err = phy
            .write(
                0x7E0,
                &[0xA8, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00],
                100,
            )
            .expect_err("expected ERR_TIMEOUT from bare bench");
        assert_eq!(err.to_string(), "OpenPort error 9 (ERR_TIMEOUT)");
        assert!(
            !matches!(err, Error::Other(_)),
            "untyped adapter timeout: {err}"
        );

        cable.lock().unwrap().fail_next.insert("att".into(), 7);
        let other = phy.write(0x7E0, &[0xA8, 0x00], 100).unwrap_err();
        assert!(
            matches!(other, Error::Other(_)),
            "non-timeout status was reclassified: {other}"
        );
        assert_eq!(other.to_string(), "OpenPort error 7 (ERR_FAILED)");
    }

    #[test]
    fn att_shape_and_self_frame_filtering() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        // LOOPBACK does not rescue a transmit when there is no bus
        // (bisak 7.7)
        phy.eng_mut().unwrap().set_config(6, 3, 1).unwrap();
        let err = phy
            .write(0x7E8, &[0xA8, 0x00, 0x18, 0x00, 0x00], 100)
            .expect_err("LOOPBACK must not rescue a no-bus transmit");
        assert!(err.to_string().contains("ERR_TIMEOUT"), "{err}");

        // with an ACKing bus partner the transmit succeeds; the 0x10
        // transmit indication and the 0x20 channel-5 loopback echo must be
        // filtered out of read()
        cable.lock().unwrap().bus_partner = true;
        phy.eng_mut().unwrap().set_config(6, 3, 1).unwrap();
        phy.write(0x7E8, &[0xA8, 0x00, 0x18, 0x00, 0x00], 100)
            .expect("transmit with bus partner");
        let msgs = phy.read(1, 150);
        assert!(msgs.is_empty(), "self-frames leaked into read(): {msgs:?}");
        let guard = cable.lock().unwrap();
        let (att, payload) = guard
            .commands
            .iter()
            .rev()
            .find(|(l, _)| l.starts_with("att6"))
            .cloned()
            .expect("att6");
        drop(guard);
        let parts: Vec<&str> = att.split_whitespace().collect();
        assert_eq!(parts[1], "9", "body len 4+5: {att}"); // id + payload
        assert_eq!(parts[2], "64", "txflags ISO15765_FRAME_PAD: {att}");
        assert!(parts[3].parse::<u64>().unwrap() >= 100_000, "{att}");
        // and the recorded payload is <id:4BE><pdu>
        let payload = payload.expect("att payload");
        assert_eq!(&payload[..4], &0x7E8u32.to_be_bytes());
        assert_eq!(&payload[4..], &[0xA8, 0x00, 0x18, 0x00, 0x00]);
    }

    #[test]
    fn err_invalid_msg_recovery_rebuilds_and_retries() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        cable.lock().unwrap().bus_partner = true;
        cable
            .lock()
            .unwrap()
            .fail_next
            .insert("att".to_string(), cable_err::INVALID_MSG);
        // must NOT raise: resync + atz + rebuild + retry, transparently
        phy.write(
            0x7E0,
            &[0xA8, 0x00, 0x08, 0x05, 0xA0, 0x80, 0x68, 0x00],
            100,
        )
        .expect("recovery must succeed");
        let cmds = commands(&cable);
        let tail = &cmds[cmds.len().saturating_sub(7)..];
        assert!(tail.iter().any(|c| c.starts_with("atz")), "{tail:?}");
        assert!(tail.iter().any(|c| c.starts_with("ato6")), "{tail:?}");
        assert!(tail.iter().any(|c| c.starts_with("atf6")), "{tail:?}");
        assert!(tail.last().unwrap().starts_with("att6"), "{tail:?}");
    }

    // -- RX parsing ----------------------------------------------------------

    #[test]
    fn rx_parse_multi_record_and_status_filter() {
        let mut eng = AtEngine::new(FakeCable::new());
        let mut stream = Vec::new();
        // leading garbage: parser must resync one byte at a time
        stream.extend(b"\xFF\xFE");
        stream.extend(rx_record(
            6,
            0x00,
            0x0012_3456,
            0x7E8,
            &[0x00, 0x02, 0xE8, 0x0C],
        ));
        // transmit indication on ch6 — skipped
        stream.extend(rx_record(6, 0x10, 0x0000_1000, 0x7E0, &[]));
        // loopback echo on ch5 (even though configured on ch6) — skipped
        stream.extend(rx_record(5, 0x20, 0x0000_1000, 0x0000_0000, &[0xA8]));
        stream.extend(rx_record(6, 0x00, 0x0000_2000, 0x7E9, &[0x00, 0x01, 0xF0]));
        eng.transport_mut().out.extend_from_slice(&stream);
        eng.pump_rx(); // byte-resync over garbage, parse every record
        assert!(eng.buf.is_empty(), "every record consumed");
        assert_eq!(eng.rx.len(), 2, "status 0x30 frames filtered");
        let m0 = &eng.rx[0];
        assert_eq!(m0.can_id, 0x7E8);
        assert_eq!(m0.data, vec![0x00, 0x02, 0xE8, 0x0C]);
        assert_eq!(m0.timestamp_us, 0x0012_3456);
        assert_eq!(m0.proto, 6);
        let m1 = &eng.rx[1];
        assert_eq!(m1.can_id, 0x7E9);
        assert_eq!(m1.data, vec![0x00, 0x01, 0xF0]);
    }

    #[test]
    fn rx_parse_partial_record_reassembles_next_fill() {
        let mut eng = AtEngine::new(FakeCable::new());
        let rec = rx_record(6, 0x00, 7, 0x7E8, &[0x00, 0x02, 0xE8, 0x0C]);
        eng.transport_mut().out.extend_from_slice(&rec[..5]);
        eng.fill(0);
        assert!(!eng.parse(), "partial record must not parse");
        assert!(eng.rx.is_empty());
        eng.transport_mut().out.extend_from_slice(&rec[5..]);
        assert!(eng.fill(0));
        assert_eq!(eng.rx.len(), 1);
    }

    #[test]
    fn rx_short_record_consumed_but_dropped() {
        let mut eng = AtEngine::new(FakeCable::new());
        // 'ar6' with len 4 < 9: complete record, but no msg queued
        eng.transport_mut()
            .out
            .extend_from_slice(b"ar6\x04\x00\x00\x00\x01");
        assert!(eng.fill(0));
        assert!(eng.rx.is_empty());
    }

    #[test]
    fn cmd_stale_seq_reply_dropped() {
        // A reply already sitting on the wire with a foreign seq must not
        // be matched; the engine only accepts its own suffix.
        let mut fake = FakeCable::new();
        fake.out.extend(b"aro 999\r\n");
        let mut eng = AtEngine::new(fake);
        let mv = eng.read_pin(16).expect("must match our seq suffix");
        assert_eq!(mv, 12045);
    }

    #[test]
    fn command_parser_drains_buffered_reply_after_stray_bytes() {
        struct EventInput;
        impl OpenportTransport for EventInput {
            fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn read_avail(&mut self, _: usize) -> io::Result<Vec<u8>> {
                Ok(Vec::new())
            }
            fn wait_input(&mut self, _: Duration) -> Option<io::Result<bool>> {
                panic!("must parse buffered reply before waiting")
            }
        }
        let mut eng = AtEngine::new(EventInput);
        eng.buf.extend(b"??aro 1\r\n");
        assert!(eng.fill(10));
        assert_eq!(eng.last_reply.as_deref(), Some("aro 1"));
    }

    #[test]
    fn cmd_desync_resync_and_dup_seq_not_rematched() {
        // garbage + stale replies injected ahead of the cable's real
        // reply: engine must byte-resync and match only the current seq.
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut eng = AtEngine::new(SharedCable(Arc::clone(&cable)));
        // first command establishes seq=1
        eng.cmd("ato6 0 500000 0", None, 500).unwrap();
        {
            let mut c = cable.lock().unwrap();
            c.out.extend(b"\xAB"); // desync byte
            c.out.extend(b"aro 999\r\n"); // foreign seq
            c.out.extend(b"aro 1\r\n"); // duplicate of a consumed seq
        }
        let reply = eng
            .cmd("atr 16", None, 500)
            .expect("must match current seq");
        assert!(reply.starts_with("arr 16 12045"), "{reply}");
        // the matched reply was consumed; a later cmd needs its own seq
        let r2 = eng.cmd("atr 16", None, 500).expect("second atr");
        assert!(r2.starts_with("arr"), "{r2}");
    }

    // -- budget math ----------------------------------------------------------

    #[test]
    fn att_budget_floor_and_scaling() {
        // requirement: budget_us >= 100000 always; scales with timeout;
        // zero timeout -> 1 s default
        assert_eq!(transmit_budget_us(0), 1_000_000);
        assert_eq!(transmit_budget_us(1), 100_000);
        assert_eq!(transmit_budget_us(100), 100_000);
        assert_eq!(transmit_budget_us(5000), 5_000_000);
        // host read timeout must out-wait the firmware budget:
        // wait_ms = budget/1000 + 700. With the 1 s default budget an
        // empty bus (~1.2 s to expire, bisak 9.2) is always out-waited.
        let wait_default = transmit_budget_us(0) / 1000 + 700;
        assert!(wait_default >= 1200, "{wait_default}");
        assert_eq!(transmit_budget_us(100) / 1000 + 700, 800);
    }

    // -- full RX round trip + ISO-TP deframing (Reassembled contract) --------

    #[test]
    fn write_then_autoresponder_roundtrip() {
        // mirrors the PyRRhic selftest: auto_responder emulates an ECU
        // answering on the bus as a status-0x00 binary record
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        {
            let mut c = cable.lock().unwrap();
            c.bus_partner = true;
            c.auto_responder = Some(Box::new(|_cid, _data| Some(vec![0x00, 0x02, 0xE8, 0x0C])));
        }
        let mut phy = init_phy(&cable);
        phy.write(
            0x7E0,
            &[0xA8, 0x00, 0x08, 0x05, 0xA0, 0x80, 0x68, 0x00],
            100,
        )
        .expect("write with bus partner");
        let msgs = phy.read(1, 300);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert_eq!(msgs[0].id, 0x7E8);
        // PCI stripped: service byte first (deviation from Python, where
        // this strip lives in SSM_CAN._iso_tp_reassemble)
        assert_eq!(msgs[0].data, vec![0xE8, 0x0C]);
    }

    #[test]
    fn mode09_worker_forgets_previous_vehicle() {
        use crate::worker::{WorkerCommand, spawn_worker};
        use rt_core::{defs::builtin_param_set, translator::Translator};
        let worker = spawn_worker(
            None,
            Translator::new(builtin_param_set()),
            "",
            20,
            None,
            None,
            Default::default(),
        );
        for epoch in 1..=2 {
            let cable = Arc::new(Mutex::new(FakeCable::new()));
            let phy = init_phy(&cable);
            {
                let mut c = cable.lock().unwrap();
                c.bus_partner = true;
                c.auto_responder = Some(Box::new(move |_, req| {
                    Some(match req {
                        [0xAA] => vec![0xEA, 0, 0, 0, 1, 2, 3, 4, 5],
                        [0xA8, ..] => b"\xE8A2TB000N".to_vec(),
                        [9, 0] => vec![0x49, 0, 0x40, 0, 0, 0],
                        [9, 2] if epoch == 1 => b"\x49\x02\x014S3BL676586000001".to_vec(),
                        _ => vec![0x7f, req[0], 0x11],
                    })
                }));
            }
            worker
                .send(WorkerCommand::Connect {
                    phy: Box::new(phy),
                    label: "fake".into(),
                })
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            while worker.status.load().connection_epoch != epoch {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            let status = worker.status.load_full();
            assert!(status.connected);
            assert_eq!(status.ecu_id, "0102030405");
            assert_eq!(
                status.reported_vin(),
                (epoch == 1).then_some("4S3BL676586000001")
            );
            worker.send(WorkerCommand::Disconnect).unwrap();
            while worker.status.load().connected {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(worker.status.load().vehicle_info.is_none());
        }
    }

    #[test]
    fn mode09_serial_identification() {
        use crate::ssm_can::{Endpoint, SsmCan};
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let phy = init_phy(&cable);
        {
            let mut c = cable.lock().unwrap();
            c.bus_partner = true;
            c.scripted.push_back(vec![
                (0x7E0, vec![]),
                (0x7E8, vec![6, 0x49, 0, 0x55, 0, 0, 0, 0]),
            ]);
            c.scripted.push_back(vec![
                (0x7E8, vec![]),
                (0x7E9, vec![0x49, 2, 0]),
                (0x7E8, vec![0x48, 2, 0]),
                (0x7E8, vec![0x49, 4, 0]),
                (0x7E8, vec![0x7F, 9, 0x78]),
                (0x7E8, b"\x10\x14\x49\x02\x014S3".to_vec()),
                (0x7E8, b"\x21BL67658".to_vec()),
                (0x7E8, b"\x226000001".to_vec()),
            ]);
            let mut cal = vec![0x49, 4, 2];
            for id in [b"A2TB000N", b"33092304"] {
                cal.extend(id);
                cal.extend([0; 8]);
            }
            c.scripted.push_back(vec![(0x7E8, cal)]);
            c.scripted.push_back(vec![(
                0x7E8,
                vec![0, 7, 0x49, 6, 1, 0xE0, 0xC6, 0x28, 0x80],
            )]);
        }
        let mut client = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        let info = client.vehicle_info().unwrap();
        assert_eq!(info.vin.unwrap(), "4S3BL676586000001");
        assert_eq!(info.calibration_ids, ["A2TB000N", "33092304"]);
        assert_eq!(info.cvns, ["E0C62880"]);
        let c = cable.lock().unwrap();
        let requests: Vec<_> = c
            .commands
            .iter()
            .filter(|(line, _)| line.starts_with("att6 6 64 "))
            .map(|(_, p)| p.clone().unwrap())
            .collect();
        assert_eq!(
            requests,
            [0, 2, 4, 6].map(|pid| vec![0, 0, 7, 0xE0, 9, pid])
        );
        drop(c);
        client.set_endpoint(Endpoint::Tcu);
        assert!(client.vehicle_info().is_none());
    }

    #[test]
    fn mode09_negative_and_pending_timeout() {
        use crate::ssm_can::{Endpoint, SsmCan};
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let phy = init_phy(&cable);
        {
            let mut c = cable.lock().unwrap();
            c.bus_partner = true;
            for code in [0x12, 0x78] {
                c.scripted
                    .push_back(vec![(0x7E8, vec![0x49, 0, 0x40, 0, 0, 0])]);
                c.scripted.push_back(vec![(0x7E8, vec![0x7F, 9, code])]);
            }
        }
        let mut client = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        assert_eq!(client.vehicle_info().unwrap().vin, Err("unsupported"));
        let start = Instant::now();
        assert_eq!(client.vehicle_info().unwrap().vin, Err("timeout"));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn read_reassembles_ff_plus_cf() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        let ff: Vec<u8> = [&[0x10, 0x0C][..], &[0, 1, 2, 3, 4, 5]].concat();
        let cf: Vec<u8> = [&[0x21][..], &[6, 7, 8, 9, 10, 11]].concat();
        {
            let mut c = cable.lock().unwrap();
            c.push_record(6, 0x00, 100, 0x7E8, &ff);
            c.push_record(6, 0x00, 150, 0x7E8, &cf);
        }
        let msgs = phy.read(1, 200);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert_eq!(msgs[0].id, 0x7E8);
        assert_eq!(msgs[0].data, (0u8..12).collect::<Vec<u8>>());
    }

    #[test]
    fn read_passes_through_stripped_and_drops_lone_cf() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        {
            let mut c = cable.lock().unwrap();
            // lone CF with no partial: dropped
            c.push_record(6, 0x00, 1, 0x7E8, &[0x21, 1, 2, 3, 4, 5, 6, 7]);
            // already-stripped payload (service byte >= 0x40): pass-through
            c.push_record(6, 0x00, 2, 0x7E8, &[0xE8, 0x0C, b'A', b'B']);
        }
        let msgs = phy.read(4, 200);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert_eq!(msgs[0].data, vec![0xE8, 0x0C, b'A', b'B']);
    }

    // -- periodic messages -----------------------------------------------------

    #[test]
    fn periodic_message_start_stop() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        let mid = phy
            .start_periodic_msg(100_000, 0x7E8, &[0xA8, 0x00], 0)
            .expect("atm");
        phy.stop_periodic_msg(mid).expect("atn");
        let cmds = commands(&cable);
        assert!(
            cmds.iter().any(|c| c.starts_with("atm6 100000 0 0 6 ")),
            "{cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.starts_with(&format!("atn6 {mid}"))),
            "{cmds:?}"
        );
    }

    // -- teardown ----------------------------------------------------------------

    #[test]
    fn terminate_emits_stop_filter_then_close_channel() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        phy.terminate();
        assert!(!phy.is_initialized());
        let cmds = commands(&cable);
        let tail = &cmds[cmds.len() - 2..];
        assert!(tail[0].starts_with("atk6"), "{tail:?}");
        assert!(tail[1].starts_with("atc6"), "{tail:?}");
    }

    /// broadcast telemetry on the raw CAN channel: enable opens ch5 +
    /// one NORMAL filter per id, records reach take_raw, and the
    /// per-request clear_buffers purge must not eat them
    #[test]
    fn broadcast_channel_receive_path_survives_clear_buffers() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        assert!(phy.enable_broadcast(&[0x640, 0x641]).unwrap());
        let cmds = commands(&cable);
        assert!(cmds.iter().any(|c| c.starts_with("ato5")), "{cmds:?}");
        let nfilters = cmds.iter().filter(|c| c.starts_with("atf5")).count();
        assert_eq!(nfilters, 2, "{cmds:?}");
        // a 0x640 frame on ch5 must land in take_raw, never in read()
        cable.lock().unwrap().push_record(
            5,
            0x00,
            1234,
            0x640,
            &[0x42, 0x42, 0x00, 0x00, 0x43, 0x96, 0x00, 0x00],
        );
        let raw = phy.take_raw();
        assert_eq!(raw.len(), 1, "{raw:?}");
        assert_eq!(raw[0].id, 0x640);
        // frames already queued when the poll cycle purges must survive
        cable.lock().unwrap().push_record(
            5,
            0x00,
            1235,
            0x641,
            &[90, 40, 35, 85, 0x3F, 0x60, 0, 0],
        );
        phy.clear_buffers();
        let raw = phy.take_raw();
        assert_eq!(raw.len(), 1, "{raw:?}");
        assert_eq!(raw[0].id, 0x641);
        // terminate tears ch5 down too
        phy.terminate();
        let cmds = commands(&cable);
        let tail = &cmds[cmds.len() - 4..];
        assert!(tail.iter().any(|c| c.starts_with("atk5")), "{tail:?}");
        assert!(tail.iter().any(|c| c.starts_with("atc5")), "{tail:?}");
    }

    #[test]
    fn a8_poll_preserves_split_raw_record_and_drops_stale_iso_reply() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        assert!(phy.enable_broadcast(&[0x643]).unwrap());
        let capability = rt_core::dynamic_push_v2::CAPABILITY;
        let record = rx_record(5, 0, 1234, 0x643, &capability);
        let stale = rx_record(6, 0, 1233, 0x7e8, &[0xe8, 99]);
        let fresh = rx_record(6, 0, 1235, 0x7e8, &[0xe8, 42]);
        {
            let mut c = cable.lock().unwrap();
            c.out.extend(stale);
            c.out.extend(&record[..10]);
        }
        phy.clear_buffers();
        {
            let mut c = cable.lock().unwrap();
            c.out.extend(&record[10..]);
            c.out.extend(fresh);
        }
        let reply = phy.read(1, 10);
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[0].data, [0xe8, 42]);
        let raw = phy.take_raw();
        assert_eq!(
            raw.len(),
            1,
            "the in-progress raw record must survive the poll boundary"
        );
        assert_eq!(raw[0].data, capability);
    }

    #[test]
    fn reopening_broadcast_drops_old_capability_but_preserves_new_raw_records() {
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        let capability = rt_core::dynamic_push_v2::CAPABILITY;
        assert!(phy.enable_broadcast(&[0x643]).unwrap());
        cable
            .lock()
            .unwrap()
            .push_record(5, 0, 1, 0x643, &capability);
        phy.clear_buffers(); // move first prior-subscription record to raw_inbox
        cable
            .lock()
            .unwrap()
            .push_record(5, 0, 2, 0x643, &capability);
        assert!(phy.enable_broadcast(&[0x643]).unwrap());
        assert!(phy.take_raw().is_empty());
        cable
            .lock()
            .unwrap()
            .push_record(5, 0, 3, 0x643, &capability);
        let fresh = phy.take_raw();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].data, capability);
    }

    #[test]
    fn v2_begin_adapter_error_survives_successful_release() {
        use crate::{
            dynamic_push_v2::DynamicPushV2,
            ssm_can::{Endpoint, SsmCan},
        };
        use rt_core::{defs::builtin_param_set, dynamic_push::DATA_ID, translator::Translator};
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        assert!(phy.enable_broadcast(&[DATA_ID]).unwrap());
        {
            let mut c = cable.lock().unwrap();
            c.bus_partner = true;
            c.fail_next.insert("att".into(), 9);
        }
        let mut client = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        let mut push = DynamicPushV2::default();
        let mut tr = Translator::new(builtin_param_set());
        push.receive(
            &rt_core::dynamic_push_v2::CAPABILITY,
            false,
            Instant::now(),
            &tr,
        );
        push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
        push.drive(&mut client, true, Instant::now());
        assert!(
            push.status
                .error
                .as_deref()
                .unwrap()
                .contains("ERR_TIMEOUT")
        );
        push.drive(&mut client, true, Instant::now()); // cleanup succeeds
        assert!(
            commands(&cable)
                .iter()
                .rev()
                .take(2)
                .all(|cmd| cmd.starts_with("att5 "))
        );
        let error = push
            .status
            .error
            .as_deref()
            .expect("release erased the BEGIN failure");
        assert!(
            error.contains("BEGIN") && error.contains("ERR_TIMEOUT"),
            "{error}"
        );
    }

    #[test]
    fn read_on_uninitialized_returns_empty() {
        let mut phy =
            OpenPortIso15765::with_transport(SharedCable(Arc::new(Mutex::new(FakeCable::new()))));
        assert!(phy.read(1, 10).is_empty());
        assert_eq!(phy.framing(), Framing::Reassembled);
    }

    #[test]
    fn v2_selector_transmits_exact_catalog_frame_on_raw_can() {
        use rt_core::dynamic_push_v2::{DATA_ID, Layout};
        let cable = Arc::new(Mutex::new(FakeCable::new()));
        let mut phy = init_phy(&cable);
        let layout = Layout::new(0x07, 0x98).unwrap();
        assert!(phy.send_push_v2(layout.request(41, 0)).is_err());
        assert!(phy.enable_broadcast(&[DATA_ID]).unwrap());
        cable.lock().unwrap().bus_partner = true;
        phy.send_push_v2(layout.request(41, 0)).unwrap();
        let cable = cable.lock().unwrap();
        let (command, bytes) = cable.commands.last().unwrap();
        assert!(command.starts_with("att5 12 0 "), "{command}");
        assert_eq!(
            bytes.as_deref(),
            Some(&[0, 0, 0x06, 0x42, 0xD6, 41, 0, 0, 0x5F, 0xAB, 0x1B, 0xD5][..])
        );
    }

    // -- live-cable test -----------------------------------------------------------
    //
    // NOT plugged into an ECU: identify + analog pin-16 read only, no CAN
    // traffic. Run:
    //   RLIVETUNER_OPENPORT_PORT=COM8 cargo test -p rt-comms --lib openport -- --ignored

    #[test]
    #[ignore = "requires a physical OpenPort 2.0; set RLIVETUNER_OPENPORT_PORT"]
    fn live_identify_and_vbat() {
        let ovr = std::env::var(OPENPORT_PORT_ENV).unwrap_or_default();
        let ovr = ovr.trim();
        if ovr.is_empty() {
            eprintln!("{OPENPORT_PORT_ENV} not set; skipping live OpenPort test");
            return;
        }
        let port = ovr.rsplit('|').next().unwrap_or(ovr).trim();
        let transport = SerialTransport::open(port).expect("open serial port");
        let mut eng = AtEngine::new(transport);
        let ver = eng
            .identify()
            .map(|s| s.to_string())
            .expect("no ari reply — is an OpenPort 2.0 attached?");
        let mv = eng.read_pin(16).expect("atr 16 (VBAT)");
        println!("live OpenPort firmware: {ver}, VBAT {mv} mV");
        assert!(mv > 0);
    }

    /// bench diagnostic: replay the whole init sequence step by step and
    /// print each cable reply, so an `are <code>` failure can be pinned
    /// to the exact AT command. Then arm the broadcast channel and
    /// listen 2 s for mailbox records.
    #[test]
    #[ignore = "needs the OpenPort + powered ECU at the bench"]
    fn live_at_trace() {
        let ovr = std::env::var(OPENPORT_PORT_ENV).unwrap_or_default();
        let ovr = ovr.trim();
        if ovr.is_empty() {
            eprintln!("{OPENPORT_PORT_ENV} not set; skipping live trace");
            return;
        }
        let port = ovr.rsplit('|').next().unwrap_or(ovr).trim();
        let transport = SerialTransport::open(port).expect("open serial port");
        let mut eng = AtEngine::new(transport);
        let ver = eng.identify().map(|s| s.to_string());
        eprintln!("identify -> {ver:?}");
        eprintln!("atr 16 -> {:?}", eng.read_pin(16));
        // wipe any stale channel state first (firmware keeps it across
        // serial reconnects)
        eprintln!("atz -> {:?}", eng.cmd("atz", None, 2000));
        // raw CAN channel: open, catch-all filter, and just LISTEN.
        eprintln!("ato5 0 500000 0 -> {:?}", eng.open_channel(5, 500000, 0));
        let p = [0u32.to_be_bytes(), 0u32.to_be_bytes()].concat();
        eprintln!("atf5 all -> {:?}", eng.start_filter(5, 1, 0, 4, &p));
        let mut seen = 0;
        for _ in 0..40 {
            if eng.fill(50) {
                if let Some(r) = eng.last_reply.take() {
                    if r.starts_with("ar") {
                        seen += 1;
                        eprintln!("rx: {r}");
                    }
                }
            }
        }
        eprintln!("seen {seen} frames in ~2 s of passive listen");
        // does the firmware police ACKs? transmit to a lone id and see
        let lone = [
            0x123u32.to_be_bytes().as_slice(),
            &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ]
        .concat();
        eprintln!("att5 lone id -> {:?}", eng.transmit(5, &lone, 0, 1000));
        // AA vehicle-id request: the known-good bench request for this ECU
        let aa = [
            0x7E0u32.to_be_bytes().as_slice(),
            &[0x02, 0xAA, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ]
        .concat();
        eprintln!("att5 AA -> {:?}", eng.transmit(5, &aa, 0, 1000));
        let mut seen2 = 0;
        for _ in 0..60 {
            if eng.fill(50) {
                if let Some(r) = eng.last_reply.take() {
                    if r.starts_with("ar") {
                        seen2 += 1;
                        eprintln!("rx2: {r}");
                    }
                }
            }
        }
        eprintln!("seen {seen2} more after AA on raw CAN");
        let _ = eng.close_channel(5);
    }
}
