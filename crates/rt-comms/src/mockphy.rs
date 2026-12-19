// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! In-process mock CAN PHY backed by [`EcuSim`] — the Rust twin of
//! PyRRhic's `MockSSMCanPhy`: requests are answered synchronously and
//! the segmented reply is queued for the next read, so the full stack
//! (deframer -> SSM client -> worker) runs without any hardware.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rt_core::dynamic_push as push;
use rt_core::dynamic_push_v2 as push2;

use rt_core::error::{Error, Result};
use rt_core::isotp::Deframer;

use crate::ecusim::EcuSim;
use crate::phy::{CanFrame, Framing, Phy};

struct MockStage {
    token: u8,
    deadline: Instant,
    received: u8,
    masks: [u8; 16],
}

pub struct MockCanPhy {
    ecu: EcuSim,
    #[cfg(test)]
    short_flash_page: Option<u32>,
    diagnostics: crate::diagnostics::DiagnosticFixture,
    rx: VecDeque<CanFrame>,
    bc_ids: Vec<u32>,
    next_push: Instant,
    push2_stage: Option<MockStage>,
    push2_lease: Option<(push2::Layout, u8, Instant, Instant, Option<u64>)>,
    battery_mv: Option<u32>,
}

impl MockCanPhy {
    pub fn new(ecu: EcuSim) -> Self {
        Self {
            ecu,
            #[cfg(test)]
            short_flash_page: None,
            diagnostics: Default::default(),
            rx: VecDeque::new(),
            bc_ids: Vec::new(),
            next_push: Instant::now(),
            push2_lease: None,
            push2_stage: None,
            battery_mv: None,
        }
    }

    /// Fake an adapter supply reading for gate tests.
    #[cfg(test)]
    pub fn with_battery_mv(mut self, mv: u32) -> Self {
        self.battery_mv = Some(mv);
        self
    }

    pub fn ecu(&self) -> &EcuSim {
        &self.ecu
    }

    pub fn ecu_mut(&mut self) -> &mut EcuSim {
        &mut self.ecu
    }
}

impl Phy for MockCanPhy {
    fn battery_mv(&mut self) -> Option<u32> {
        self.battery_mv
    }

    fn diagnostic_fixture(&mut self) -> Option<&mut crate::diagnostics::DiagnosticFixture> {
        Some(&mut self.diagnostics)
    }

    fn initialize(&mut self) -> Result<()> {
        Ok(())
    }

    fn terminate(&mut self) {
        self.rx.clear();
    }

    fn framing(&self) -> Framing {
        Framing::RawFrames
    }

    fn read(&mut self, num_msgs: usize, _timeout_ms: u32) -> Vec<CanFrame> {
        self.rx.drain(..num_msgs.min(self.rx.len())).collect()
    }

    fn write(&mut self, can_id: u32, payload: &[u8], _timeout_ms: u32) -> Result<()> {
        if payload.is_empty() {
            return Err(Error::BadResponse("empty request".into()));
        }
        if can_id != self.ecu.req_id {
            // mock single-ECU bus: ignore traffic for other endpoints
            return Ok(());
        }
        if let Some(resp) = self.ecu.handle(payload) {
            #[cfg(test)]
            let resp = {
                let mut resp = resp;
                if payload[0] == crate::mock_flash::READ_PAGE
                    && self
                        .short_flash_page
                        .is_some_and(|page| payload[1..] == page.to_be_bytes())
                {
                    resp.pop();
                }
                resp
            };
            for (id, data) in Deframer::segment(resp[0], &resp[1..], self.ecu.resp_id) {
                self.rx.push_back(CanFrame { id, data });
            }
        }
        // a patched ECU also streams broadcast telemetry; the mock
        // emits a batch per transaction (real mailboxes run on their
        // own 100 ms rate timers, independent of polling)
        if !self.bc_ids.is_empty() {
            for (id, data) in self.ecu.bc_frames() {
                if self.bc_ids.contains(&id) {
                    self.rx.push_back(CanFrame { id, data });
                }
            }
        }
        Ok(())
    }

    fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
        self.bc_ids = ids.to_vec();
        Ok(!ids.is_empty())
    }

    fn send_push_v2(&mut self, frame: [u8; 8]) -> Result<()> {
        let [op, token, chunk, reserved, a, b, c, d] = frame;
        if token >= push2::MAX_GENERATIONS || reserved != 0 {
            return Ok(());
        }
        let now = Instant::now();
        self.push2_lease = self.push2_lease.filter(|lease| lease.2 > now);
        self.push2_stage = self.push2_stage.take().filter(|stage| stage.deadline > now);
        let duration = Duration::from_millis(push2::LEASE_MS);
        if let Some(entry) = &mut self.push2_lease {
            if entry.1 == token && frame == push2::control(op, token) {
                if op == push2::RELEASE {
                    self.push2_lease = None;
                } else if op == push2::RENEW {
                    entry.2 = now + duration;
                }
            }
            return Ok(());
        }
        if op == push2::BEGIN && frame == push2::control(op, token) && self.push2_stage.is_none() {
            self.push2_stage = Some(MockStage {
                token,
                deadline: now + duration,
                received: 0,
                masks: [0; 16],
            });
            return Ok(());
        }
        let Some(stage) = &mut self.push2_stage else {
            return Ok(());
        };
        if stage.token != token {
            return Ok(());
        }
        if op == push2::RELEASE && frame == push2::control(op, token) {
            self.push2_stage = None;
        } else if op == push2::CHUNK && chunk < 4 {
            let i = usize::from(chunk) * 4;
            let incoming = [a, b, c, d];
            if stage.received & (1 << chunk) != 0 && stage.masks[i..i + 4] != incoming {
                self.push2_stage = None;
            } else {
                stage.masks[i..i + 4].copy_from_slice(&incoming);
                stage.received |= 1 << chunk;
            }
        } else if op == push2::COMMIT && chunk == 0 {
            let stage = self.push2_stage.take().unwrap();
            let fast = u64::from_le_bytes(stage.masks[..8].try_into().unwrap());
            let slow = u64::from_le_bytes(stage.masks[8..].try_into().unwrap());
            if stage.received == 15
                && let Some(layout) = push2::Layout::new(fast, slow)
                    .filter(|l| !l.is_empty() && l.within_production_catalog())
                && frame == layout.request(token, 5)
            {
                self.push2_lease = Some((layout, token, now + duration, now, None));
            }
        }
        Ok(())
    }

    fn take_raw(&mut self) -> Vec<CanFrame> {
        let now = Instant::now();
        if !self.bc_ids.contains(&push2::DATA_ID) {
            return Vec::new();
        }
        self.push2_lease = self.push2_lease.filter(|lease| lease.2 > now);
        if let Some((layout, token, _, start, previous)) = &mut self.push2_lease {
            let tick = now.duration_since(*start).as_millis() as u64;
            let first = previous.map_or(0, |t| t + 1).max(tick.saturating_sub(49));
            *previous = Some(tick);
            let mut out = Vec::new();
            for t in first..=tick {
                let slot = (t % 10) as u8;
                let cycle = ((t / 10) % 5) as u8;
                if slot >= 8 || (slot >= 4 && cycle == 4) {
                    continue;
                }
                let index = if slot < 4 { slot } else { cycle * 4 + slot };
                let Some(ids) = layout.fragment_ids(index) else {
                    continue;
                };
                let values = ids.map(|id| {
                    if id == 0 {
                        return i16::MIN;
                    }
                    // Mock-only deterministic observations for the reviewed v2-only IDs.
                    // Do not feed them into the v1 selector or claim ECU-model fidelity.
                    if id > 8 {
                        return i16::from(id) * 100;
                    }
                    let frame = self
                        .ecu
                        .push_frame(push::Selection::new(&[id]).unwrap(), *token);
                    let mut value = i16::from_be_bytes([frame[3], frame[4]]);
                    // Convert mock v1 engineering units to the raw v2 units.
                    if id == 2 {
                        value = (f64::from(value) / 0.1333224).round() as i16;
                    }
                    if id == 3 {
                        value = (f64::from(value) * 0.84).round() as i16;
                    }
                    value
                });
                out.push(CanFrame {
                    id: push2::DATA_ID,
                    data: push2::sample(*token, (t / 10) as u8, index, values).to_vec(),
                });
            }
            return out;
        }
        if now < self.next_push {
            return Vec::new();
        }
        self.next_push = now + Duration::from_millis(250);
        vec![
            // Older co-resident firmware may still announce v1; the worker ignores it.
            CanFrame {
                id: push2::DATA_ID,
                data: push::CAPABILITY.to_vec(),
            },
            CanFrame {
                id: push2::DATA_ID,
                data: push2::CAPABILITY.to_vec(),
            },
        ]
    }

    fn clear_buffers(&mut self) {
        self.rx.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::ssm::*;

    #[test]
    fn mock_flash_short_final_page_rejects_entire_read() {
        use crate::mock_flash::{BACKUP_BUDGET, FlashProfile, PAGE_COUNT};
        use crate::ssm_can::{Endpoint, SsmCan};

        let mut phy = MockCanPhy::new(EcuSim::new());
        phy.short_flash_page = Some(PAGE_COUNT - 1);
        let mut client = SsmCan::new(Box::new(phy), Endpoint::Ecu);
        client.ecu_init().unwrap();
        let err = client
            .backup_mock_flash(FlashProfile::MockDenso1MiB, Instant::now() + BACKUP_BUDGET)
            .unwrap_err();
        assert!(matches!(err, Error::BadResponse(_)));
    }

    #[test]
    fn identify_roundtrip_over_frames() {
        let mut phy = MockCanPhy::new(EcuSim::new());
        phy.initialize().unwrap();
        phy.write(CAN_REQ_PHYSICAL_ECU, &[SERVICE_IDENTIFY], 100)
            .unwrap();
        let mut deframer = Deframer::new();
        let mut msg = None;
        for frame in phy.read(64, 0) {
            assert_eq!(frame.id, CAN_RESP_ECU);
            if let Some(m) = deframer.push_can_frame(frame.id, &frame.data) {
                msg = Some(m);
            }
        }
        let msg = msg.expect("identify response reassembled");
        assert_eq!(msg.service, RESP_IDENTIFY);
        assert_eq!(&msg.data[3..8], &[0x52, 0x12, 0x5A, 0x50, 0x07]);
    }

    #[test]
    fn long_read_response_segments_and_reassembles() {
        let mut phy = MockCanPhy::new(EcuSim::new());
        // request 60 addresses -> 61-byte response -> multi-frame
        let mut req = vec![SERVICE_READ_ADDRESSES, 0x00];
        for i in 0..60u32 {
            req.extend(addr3(0x110 + i));
        }
        phy.write(CAN_REQ_PHYSICAL_ECU, &req, 100).unwrap();
        let frames = phy.read(64, 0);
        assert!(
            frames.len() > 8,
            "expected many CAN frames, got {}",
            frames.len()
        );
        let mut deframer = Deframer::new();
        let mut msg = None;
        for f in frames {
            if let Some(m) = deframer.push_can_frame(f.id, &f.data) {
                msg = Some(m);
            }
        }
        let msg = msg.unwrap();
        assert_eq!(msg.service, RESP_READ_ADDRESSES);
        assert_eq!(msg.data.len(), 60);
    }
}
