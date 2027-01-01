// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! SSM client over any [`Phy`] — the Rust counterpart of PyRRhic's
//! CAN protocol layer (`SSM_CAN`): request/response pairing, NAK
//! surfacing, framing-mode-aware receive, seed/key unlock.

pub mod denso_backup;
mod denso_kline;
pub mod denso_write;
mod obd;
mod vehicle_info;

use std::time::{Duration, Instant};

use rt_core::error::{Error, Result};
use rt_core::isotp::{Deframer, IsoTpPacket};
use rt_core::ssm::*;

use crate::livatune::MAX_READ_PAYLOAD;
use crate::phy::{CanFrame, Framing, Phy, Transport};

pub struct SsmCan {
    resident_profile: Option<denso_backup::BackupProfile>,
    /// the ECU's boot code, read before the kernel that runs now erased any
    boot_code: Option<Vec<u8>>,
    phy: Box<dyn Phy>,
    /// an ECU answered on this connection, so its wire is known
    wire_known: bool,
    resp_id: u32,
    deframer: Deframer,
    pub ecu_id: Option<String>,
    /// CAN ids of enabled ECU-patch broadcast telemetry
    bc_ids: Vec<u32>,
    bc_inbox: std::collections::VecDeque<CanFrame>,
    /// raw frames of the flash kernel not looked at yet: one read of the
    /// adapter can hold the end of one reply and the start of the next
    kern_rx: std::collections::VecDeque<CanFrame>,
}

fn mock_page(data: &[u8], page_id: [u8; 4]) -> Result<&[u8]> {
    if data.len() != 4 + crate::mock_flash::PAGE_BYTES || !data.starts_with(&page_id) {
        return Err(Error::BadResponse(format!(
            "mock flash page {}: wrong length or page ID",
            u32::from_be_bytes(page_id)
        )));
    }
    Ok(&data[4..])
}

impl SsmCan {
    pub(crate) fn diagnostic_fixture(
        &mut self,
    ) -> Option<&mut crate::diagnostics::DiagnosticFixture> {
        self.phy.diagnostic_fixture()
    }

    pub(crate) fn supports_mock_flash(&self) -> bool {
        // A status label, ECU ID, framing or generic fixture alone is not
        // evidence that the wire transport is the in-process simulator.
        self.phy.as_ref().type_id() == std::any::TypeId::of::<crate::mockphy::MockCanPhy>()
            && self.ecu_id.as_deref() == Some(crate::mock_flash::FlashProfile::ECU_ID)
    }

    pub(crate) fn backup_mock_flash(
        &mut self,
        profile: crate::mock_flash::FlashProfile,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        use crate::mock_flash::{
            BACKUP_BUDGET, FlashProfile, PAGE_BYTES, PAGE_COUNT, PAGE_REPLY, READ_PAGE,
        };
        if !self.supports_mock_flash() {
            return Err(Error::Config(
                "mock flash backup unsupported; no backup traffic sent".into(),
            ));
        }
        let deadline = deadline.min(Instant::now() + BACKUP_BUDGET);
        match profile {
            FlashProfile::MockDenso1MiB => {
                let mut image = Vec::with_capacity(FlashProfile::SIZE);
                for page in 0..PAGE_COUNT {
                    let millis = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(100);
                    if millis == 0 {
                        return Err(Error::Timeout);
                    }
                    let page_id = page.to_be_bytes();
                    let mut request = [READ_PAGE, 0, 0, 0, 0];
                    request[1..].copy_from_slice(&page_id);
                    let reply = self.request(&request, PAGE_REPLY, millis as u32)?;
                    image.extend_from_slice(mock_page(&reply.data, page_id)?);
                }
                if Instant::now() >= deadline {
                    return Err(Error::Timeout);
                }
                debug_assert_eq!(image.len(), PAGE_BYTES * PAGE_COUNT as usize);
                Ok(image)
            }
        }
    }

    /// whether the worker should pace this link to a fixed period
    pub fn paced(&self) -> bool {
        self.phy.paced()
    }

    pub fn new(phy: Box<dyn Phy>, endpoint: Endpoint) -> Self {
        let resp_id = match endpoint {
            Endpoint::Ecu => CAN_RESP_ECU,
            Endpoint::Tcu => CAN_RESP_TCU,
        };
        Self {
            phy,
            wire_known: false,
            resident_profile: None,
            boot_code: None,
            resp_id,
            deframer: Deframer::new(),
            ecu_id: None,
            bc_ids: Vec::new(),
            bc_inbox: std::collections::VecDeque::new(),
            kern_rx: std::collections::VecDeque::new(),
        }
    }

    /// Start receiving ECU-patch broadcast telemetry for these CAN ids
    /// (CustomCan mailboxes). Frames are routed to an inbox during
    /// normal traffic; `take_broadcasts` drains it. Ok(true) when the
    /// PHY can actually deliver them.
    pub fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
        let ok = self.phy.enable_broadcast(ids)?;
        if ok {
            self.bc_ids = ids.to_vec();
            self.bc_inbox.clear();
        }
        Ok(ok)
    }

    /// Drain broadcast frames seen since the last call (both the
    /// client-side inbox and any PHY-side raw queue).
    pub fn take_broadcasts(&mut self) -> Vec<CanFrame> {
        let mut out: Vec<CanFrame> = std::mem::take(&mut self.bc_inbox).into_iter().collect();
        out.extend(self.phy.take_raw());
        out
    }

    pub(crate) fn send_push_v2(&mut self, frame: [u8; 8]) -> Result<()> {
        self.phy.send_push_v2(frame)
    }

    /// Bring the physical layer up (opens the cable/serial link and
    /// programs the ISO15765 channel + flow filter). The Connect path
    /// MUST call this before any SSM transaction: an OpenPort transport
    /// refuses read/write until initialized (live-bench bug: every
    /// ecu_init died with "Interface is not initialized!").
    pub fn initialize(&mut self) -> Result<()> {
        self.phy.initialize()
    }

    #[cfg(test)]
    pub fn set_endpoint(&mut self, endpoint: Endpoint) {
        self.resp_id = match endpoint {
            Endpoint::Ecu => CAN_RESP_ECU,
            Endpoint::Tcu => CAN_RESP_TCU,
        };
    }

    fn recv_message(&mut self, timeout_ms: u32) -> Option<IsoTpPacket> {
        match self.phy.framing() {
            Framing::Reassembled => {
                let frame = self.phy.read(1, timeout_ms).into_iter().next()?;
                if frame.id != self.resp_id || frame.data.is_empty() {
                    if self.bc_ids.contains(&frame.id) {
                        self.bc_inbox.push_back(frame);
                    }
                    return None;
                }
                Some(IsoTpPacket {
                    service: frame.data[0],
                    data: frame.data[1..].to_vec(),
                })
            }
            Framing::RawFrames => {
                let frames = self.phy.read(256, timeout_ms);
                // drain the WHOLE batch even after the reply completes:
                // broadcast frames ride in the same queue and must not
                // be dropped by an early return
                let mut reply = None;
                for f in frames {
                    if f.id != self.resp_id {
                        if self.bc_ids.contains(&f.id) {
                            self.bc_inbox.push_back(f);
                        }
                        continue;
                    }
                    if let Some(msg) = self.deframer.push_can_frame(f.id, &f.data)
                        && reply.is_none()
                    {
                        reply = Some(msg);
                    }
                }
                reply
            }
        }
    }

    /// Send a request, wait for `expected` service (or surface a NAK).
    fn request(&mut self, req: &[u8], expected: u8, timeout_ms: u32) -> Result<IsoTpPacket> {
        self.request_with_phase(req, expected, timeout_ms, &mut "transmit")
    }

    fn request_with_phase(
        &mut self,
        req: &[u8],
        expected: u8,
        timeout_ms: u32,
        phase: &mut &'static str,
    ) -> Result<IsoTpPacket> {
        self.deframer.reset();
        self.phy.clear_buffers();
        *phase = "transmit";
        self.phy.write(CAN_REQ_PHYSICAL_ECU, req, timeout_ms)?;
        *phase = "reply";
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while Instant::now() < deadline {
            if let Some(msg) = self.recv_message(100) {
                if msg.service == expected {
                    return Ok(msg);
                }
                if msg.service == RESP_NACK {
                    // data = [offending service, NAK code]
                    let code = msg.data.get(1).copied().unwrap_or(0);
                    return Err(Error::Nak {
                        service: req[0],
                        code,
                    });
                }
                log::debug!("ssm: skipping unexpected service 0x{:02X}", msg.service);
            }
        }
        Err(Error::Timeout)
    }

    /// The wire in use: CAN, or K-Line for an older ECU.
    pub fn transport(&self) -> Transport {
        self.phy.transport()
    }

    /// `AA` identify: caches the ECU id, returns the raw response data. Until
    /// an ECU has answered on this connection, silence on CAN is followed by a
    /// try on K-Line, which ECUs before 2007 use.
    pub fn ecu_init(&mut self) -> Result<Vec<u8>> {
        let msg = match self.request(&[SERVICE_IDENTIFY], RESP_IDENTIFY, 3000) {
            Err(e @ (Error::Timeout | Error::OpenPortTimeout))
                if !self.wire_known && self.resident_profile.is_none() =>
            {
                self.identify_on_kline().ok_or(e)?
            }
            answer => answer?,
        };
        self.wire_known = true;
        // Never retain the previous ID after a short or blank identify reply.
        self.resident_profile = None;
        self.ecu_id = msg
            .data
            .get(3..8)
            .filter(|id| id.iter().any(|&b| b != 0))
            .map(|id| id.iter().map(|b| format!("{b:02X}")).collect());
        Ok(msg.data)
    }

    /// Leaves the PHY on K-Line only if an ECU answers there.
    fn identify_on_kline(&mut self) -> Option<IsoTpPacket> {
        match self.phy.set_transport(Transport::KLine) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                log::warn!("K-Line channel not available: {e}");
                return None;
            }
        }
        match self.request(&[SERVICE_IDENTIFY], RESP_IDENTIFY, 1000) {
            Ok(msg) => {
                log::info!("the ECU answers on K-Line");
                Some(msg)
            }
            Err(e) => {
                log::debug!("no ECU on K-Line either: {e}");
                if let Err(e) = self.phy.set_transport(Transport::Can) {
                    log::warn!("CAN channel not restored: {e}");
                }
                None
            }
        }
    }

    /// Refuse to stop an ECU that runs an engine or a moving car: a flash
    /// kernel ends the application, and with it injection and ignition.
    pub(crate) fn require_standstill(&mut self) -> Result<()> {
        // engine speed (rpm x 4, two bytes) and vehicle speed (km/h)
        let data = self
            .read_addresses_bounded(&[0x0E, 0x0F, 0x10], 1000)
            .map_err(|e| {
                Error::Config(format!(
                    "The ECU did not confirm that the engine is off ({e}). Nothing was started."
                ))
            })?;
        match data[..] {
            [0, 0, 0] => Ok(()),
            [hi, lo, speed] => Err(Error::Config(format!(
                "The engine runs or the car moves ({} rpm, {speed} km/h). Park, switch the engine off, turn the ignition back on and try again. Nothing was started.",
                u16::from_be_bytes([hi, lo]) / 4
            ))),
            _ => Err(Error::BadResponse("engine speed reply too short".into())),
        }
    }

    /// `A8` read-addresses: returns one byte per requested address.
    pub fn read_addresses(&mut self, addrs: &[u32]) -> Result<Vec<u8>> {
        self.read_addresses_with_phase(addrs, &mut "transmit")
    }

    pub(crate) fn read_addresses_with_phase(
        &mut self,
        addrs: &[u32],
        phase: &mut &'static str,
    ) -> Result<Vec<u8>> {
        let data = self.read_addresses_raw_with_phase(addrs, phase)?;
        if data.len() < addrs.len() {
            return Err(Error::BadResponse(format!(
                "A8 response too short: {} < {}",
                data.len(),
                addrs.len()
            )));
        }
        Ok(data[..addrs.len()].to_vec())
    }

    /// `A8` variant returning the full payload without a length check —
    /// used by [`SsmCan::read_consecutive`], which accepts a short reply.
    /// The 68-byte cap once blamed on the ECU was the OpenPort splitting
    /// long replies; the bench ECU answers all 84 addresses.
    pub fn read_addresses_raw(&mut self, addrs: &[u32]) -> Result<Vec<u8>> {
        self.read_addresses_raw_with_phase(addrs, &mut "transmit")
    }

    fn read_addresses_raw_with_phase(
        &mut self,
        addrs: &[u32],
        phase: &mut &'static str,
    ) -> Result<Vec<u8>> {
        self.read_addresses_with_timeout(addrs, 2000, phase)
    }

    pub(crate) fn read_addresses_bounded(
        &mut self,
        addrs: &[u32],
        timeout_ms: u32,
    ) -> Result<Vec<u8>> {
        self.read_addresses_with_timeout(addrs, timeout_ms, &mut "transmit")
    }

    fn read_addresses_with_timeout(
        &mut self,
        addrs: &[u32],
        timeout_ms: u32,
        phase: &mut &'static str,
    ) -> Result<Vec<u8>> {
        let mut req = vec![SERVICE_READ_ADDRESSES, 0x00];
        for a in addrs {
            req.extend(addr3(*a));
        }
        let msg = self.request_with_phase(&req, RESP_READ_ADDRESSES, timeout_ms, phase)?;
        Ok(msg.data)
    }

    /// `A0` read-memory block (<=256 bytes); validates the address echo.
    ///
    /// NOTE (bench-verified on A2TB000N `52125A5007`): the app-level
    /// CAN-SSM handler never answers service `A0` at ANY address —
    /// requests fall silent. RAM-window pulls must use
    /// [`SsmCan::read_consecutive`] (service `A8`), matching PyRRhic's
    /// `generate_livetune_query` (`func = 'read_addresses'`).
    pub fn read_block(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        if len == 0 || len > 256 {
            return Err(Error::BadResponse("read_block length out of range".into()));
        }
        let mut req = vec![SERVICE_READ_BLOCK, 0x00];
        req.extend(addr3(addr));
        req.push((len - 1) as u8);
        let msg = self.request(&req, RESP_READ_BLOCK, 2000)?;
        if msg.data.len() < 3 + len || msg.data[..3] != addr3(addr) {
            return Err(Error::BadResponse("A0 echo mismatch".into()));
        }
        Ok(msg.data[3..3 + len].to_vec())
    }

    /// `B0` write-memory block.
    pub fn write_block(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() || data.len() > 256 {
            return Err(Error::BadResponse("write_block length out of range".into()));
        }
        let mut req = vec![SERVICE_WRITE_BLOCK];
        req.extend(addr3(addr));
        req.push((data.len() - 1) as u8);
        req.extend_from_slice(data);
        self.request(&req, RESP_WRITE_BLOCK, 2000)?;
        Ok(())
    }

    /// `B7` MerpMod RAM-tune writer (patch `_RamtuneWriteSvc` @ 0x93C24).
    /// Frame is byte-identical to [`SsmCan::write_block`] by design; only
    /// the service byte differs. The patch answers (bench: B0 gets no
    /// answer at all on this ECU's CAN-SSM handler), gates strictly to the
    /// RAM hole, self-verifies with a read-back (NAK 0x22 on mismatch),
    /// and acks `F7 <count-1>`. This is the RAM-tune push write path.
    pub fn write_ramtune(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() || data.len() > 256 {
            return Err(Error::BadResponse(
                "write_ramtune length out of range".into(),
            ));
        }
        let mut req = vec![SERVICE_WRITE_RAMTUNE];
        req.extend(addr3(addr));
        req.push((data.len() - 1) as u8);
        req.extend_from_slice(data);
        self.request(&req, RESP_WRITE_RAMTUNE, 2000)?;
        Ok(())
    }

    /// `A8` read of a contiguous byte range: one address per byte,
    /// chunked to [`MAX_READ_PAYLOAD`] addresses/request, and
    /// self-adapting: if the ECU answers with fewer bytes than requested
    /// the chunk size shrinks to that cap and the offset continues from
    /// what was actually returned, never trusting truncated data. This is the PyRRhic window-pull
    /// primitive (`generate_livetune_query` uses `func =
    /// 'read_addresses'`, ssm.py:575). Unlike `A0` (`read_block`), this
    /// service is answered by the CAN-SSM handler and is the only way to
    /// read the RAM-tune window over CAN.
    pub fn read_consecutive(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(len);
        let mut off = 0usize;
        let mut chunk_size = MAX_READ_PAYLOAD;
        while off < len {
            let n = (len - off).min(chunk_size);
            let base = addr + off as u32;
            let addrs: Vec<u32> = (0..n as u32).map(|i| base + i).collect();
            let chunk = self.read_addresses_raw(&addrs)?;
            if chunk.is_empty() {
                return Err(Error::BadResponse(format!(
                    "A8 read at {:#08x} returned no data",
                    base
                )));
            }
            if chunk.len() > n {
                return Err(Error::BadResponse(format!(
                    "A8 read at {:#08x} returned {} > {n} bytes",
                    base,
                    chunk.len()
                )));
            }
            if chunk.len() < n {
                // ECU response-buffer cap discovered mid-request.
                chunk_size = chunk.len();
            }
            out.extend_from_slice(&chunk);
            off += chunk.len();
        }
        Ok(out)
    }

    /// `27 02 <key:4>`, A2TB000N CAN shape confirmed on the bench.
    /// Seed NRC 0x22 triggers one bounded `10 43` session entry and seed retry;
    /// key failures and other seed rejections never trigger a session retry.
    pub fn unlock(&mut self, keymat: [u16; 16]) -> Result<()> {
        let msg = match self.request(&[SERVICE_SECURITY_ACCESS, 0x01], RESP_SECURITY_ACCESS, 2000) {
            Err(Error::Nak {
                service: SERVICE_SECURITY_ACCESS,
                code: 0x22,
            }) => {
                let session = self.request(&[0x10, 0x43], 0x50, 2000)?;
                if session.data.as_slice() != [0x43] {
                    return Err(Error::Security("malformed session-43 response".into()));
                }
                self.request(&[SERVICE_SECURITY_ACCESS, 0x01], RESP_SECURITY_ACCESS, 2000)?
            }
            result => result?,
        };
        if msg.data.len() < 5 || msg.data[0] != 0x01 {
            return Err(Error::Security("malformed seed response".into()));
        }
        let mut seed = [0u8; 4];
        seed.copy_from_slice(&msg.data[1..5]);
        let key = rt_core::security::calculate_key_from_seed(seed, &keymat);
        let req = vec![
            SERVICE_SECURITY_ACCESS,
            0x02,
            key[0],
            key[1],
            key[2],
            key[3],
        ];
        let msg = self.request(&req, RESP_SECURITY_ACCESS, 2000)?;
        if msg.data.first().copied() != Some(0x02) {
            return Err(Error::Security(format!("bad key response: {msg:?}")));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Endpoint {
    Ecu,
    Tcu,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecusim::{EcuSim, RAMTUNE_START};
    use crate::mockphy::MockCanPhy;
    use rt_core::security::KEYMAT_A2TB000N_APP;

    struct ScriptedSecurityPhy {
        steps: std::collections::VecDeque<(Vec<u8>, Vec<u8>)>,
        pending: Option<crate::phy::CanFrame>,
    }

    impl Phy for ScriptedSecurityPhy {
        fn initialize(&mut self) -> Result<()> {
            Ok(())
        }
        fn terminate(&mut self) {}
        fn framing(&self) -> Framing {
            Framing::Reassembled
        }
        fn read(&mut self, _num_msgs: usize, _timeout_ms: u32) -> Vec<crate::phy::CanFrame> {
            self.pending.take().into_iter().collect()
        }
        fn write(&mut self, can_id: u32, payload: &[u8], _timeout_ms: u32) -> Result<()> {
            assert_eq!(can_id, CAN_REQ_PHYSICAL_ECU);
            let (request, response) = self.steps.pop_front().expect("unexpected security request");
            assert!(payload == request, "wrong security request order or shape");
            self.pending = Some(crate::phy::CanFrame {
                id: CAN_RESP_ECU,
                data: response,
            });
            Ok(())
        }
        fn clear_buffers(&mut self) {
            self.pending = None;
        }
    }

    #[test]
    fn unlock_enters_session43_after_seed_conditions_not_correct() {
        let seed = [0x11, 0x22, 0x33, 0x44];
        let key = rt_core::security::calculate_key_from_seed(seed, &KEYMAT_A2TB000N_APP);
        let mut key_request = vec![0x27, 0x02];
        key_request.extend_from_slice(&key);
        let phy = ScriptedSecurityPhy {
            steps: vec![
                (vec![0x27, 0x01], vec![0x7F, 0x27, 0x22]),
                (vec![0x10, 0x43], vec![0x50, 0x43]),
                (vec![0x27, 0x01], vec![0x67, 0x01, 0x11, 0x22, 0x33, 0x44]),
                (key_request, vec![0x67, 0x02]),
            ]
            .into(),
            pending: None,
        };
        let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        c.unlock(KEYMAT_A2TB000N_APP)
            .expect("session43 must precede the seed retry");
    }

    #[test]
    fn unlock_does_not_retry_other_seed_rejections() {
        for code in [0x35, 0x36, 0x37] {
            let phy = ScriptedSecurityPhy {
                steps: vec![(vec![0x27, 0x01], vec![0x7F, 0x27, code])].into(),
                pending: None,
            };
            let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
            assert!(matches!(c.unlock(KEYMAT_A2TB000N_APP),
                Err(Error::Nak { service: 0x27, code: got }) if got == code));
        }
    }

    #[test]
    fn unlock_session_retry_is_bounded_and_validates_ack() {
        for (session_ack, tail, malformed) in [
            (vec![0x50, 0x42], vec![], true),
            (
                vec![0x50, 0x43],
                vec![(vec![0x27, 0x01], vec![0x7F, 0x27, 0x22])],
                false,
            ),
        ] {
            let mut steps = vec![
                (vec![0x27, 0x01], vec![0x7F, 0x27, 0x22]),
                (vec![0x10, 0x43], session_ack),
            ];
            steps.extend(tail);
            let phy = ScriptedSecurityPhy {
                steps: steps.into(),
                pending: None,
            };
            let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
            let err = c.unlock(KEYMAT_A2TB000N_APP).unwrap_err();
            if malformed {
                assert!(matches!(err, Error::Security(_)));
            } else {
                assert!(matches!(
                    err,
                    Error::Nak {
                        service: 0x27,
                        code: 0x22
                    }
                ));
            }
        }
    }

    #[test]
    fn unlock_does_not_enter_session_after_key_nrc22() {
        let key = rt_core::security::calculate_key_from_seed(
            [0x11, 0x22, 0x33, 0x44],
            &KEYMAT_A2TB000N_APP,
        );
        let mut request = vec![0x27, 0x02];
        request.extend_from_slice(&key);
        let phy = ScriptedSecurityPhy {
            steps: vec![
                (vec![0x27, 0x01], vec![0x67, 0x01, 0x11, 0x22, 0x33, 0x44]),
                (request, vec![0x7F, 0x27, 0x22]),
            ]
            .into(),
            pending: None,
        };
        let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        assert!(matches!(
            c.unlock(KEYMAT_A2TB000N_APP),
            Err(Error::Nak {
                service: 0x27,
                code: 0x22
            })
        ));
    }

    fn client() -> SsmCan {
        SsmCan::new(Box::new(MockCanPhy::new(EcuSim::new())), Endpoint::Ecu)
    }

    #[test]
    fn write_ramtune_b7_roundtrip_no_security() {
        // B7 parity with the bench patch: same frame as write_block,
        // NOT security gated, ack F7 <count-1>
        let mut c = client();
        c.write_ramtune(RAMTUNE_START + 8, &[0x11, 0x22, 0x33])
            .unwrap();
        let back = c.read_consecutive(RAMTUNE_START + 8, 3).unwrap();
        assert_eq!(back, vec![0x11, 0x22, 0x33]);
    }

    #[test]
    fn ecu_init_caches_id() {
        let mut c = client();
        c.ecu_init().unwrap();
        assert_eq!(c.ecu_id.as_deref(), Some("52125A5007"));
    }

    #[test]
    fn read_addresses_end_to_end() {
        let mut c = client();
        let data = c.read_addresses(&[0x110, 0x111, 0x112]).unwrap();
        assert_eq!(data.len(), 3);
    }

    #[test]
    fn read_block_echo_validated() {
        let mut c = client();
        let data = c.read_block(0x2000, 32).unwrap();
        assert_eq!(data.len(), 32);
    }

    #[test]
    fn read_consecutive_spans_a8_chunks() {
        // 246-byte window = 82+82+82 A8 requests (MAX_READ_PAYLOAD chunks)
        let mut c = client();
        let data = c.read_consecutive(RAMTUNE_START, 246).unwrap();
        assert_eq!(data.len(), 246);
    }

    #[test]
    fn write_block_naks_then_unlock_then_succeeds() {
        let ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_APP, true);
        let mut c = SsmCan::new(Box::new(MockCanPhy::new(ecu)), Endpoint::Ecu);
        // only the RAM-tune window is writable (ecu_sim.py:275-276)
        let err = c.write_block(RAMTUNE_START, &[1, 2, 3]).unwrap_err();
        assert!(matches!(
            err,
            Error::Nak {
                service: SERVICE_WRITE_BLOCK,
                code: NAK_SECURITY_DENIED
            }
        ));
        c.unlock(KEYMAT_A2TB000N_APP).unwrap();
        c.write_block(RAMTUNE_START, &[1, 2, 3]).unwrap();
        let back = c.read_block(RAMTUNE_START, 3).unwrap();
        assert_eq!(back, vec![1, 2, 3]);
    }

    #[test]
    fn unknown_service_surfaces_nak() {
        // EcuSim NAKs 0x09; request() must turn it into Error::Nak
        let mut c = client();
        let err = c.request(&[0x09, 0x01], 0x49, 500).unwrap_err();
        assert!(matches!(err, Error::Nak { service: 0x09, .. }));
    }

    /// broadcast mailbox frames riding in the same frame batch as the
    /// ISO-TP reply must route to the inbox, never be dropped by the
    /// early return on reply completion
    #[test]
    fn broadcast_frames_route_to_inbox_during_requests() {
        let mut c = SsmCan::new(Box::new(MockCanPhy::new(EcuSim::new())), Endpoint::Ecu);
        c.initialize().unwrap();
        assert!(c.enable_broadcast(&[0x640, 0x641]).unwrap());
        c.ecu_init().unwrap();
        let frames = c.take_broadcasts();
        assert!(frames.iter().any(|f| f.id == 0x640), "{frames:?}");
        assert!(frames.iter().any(|f| f.id == 0x641), "{frames:?}");
    }
}
