// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! ISO-TP (ISO 15765-2) segmentation and reassembly, matching what the
//! wild actually puts on the wire (all three shapes observed by PyRRhic's
//! CanToIsoTpPacketTranslator):
//!
//! 1. single-frame *with* PCI, zero-padded to 8: `03 A8 00 .. 00`
//! 2. raw frames with 4-byte CAN ID prefix and PCI present but frames
//!    delivered un-reassembled (mock PHYs; CF seq wraps mod 16)
//! 3. driver-reassembled payloads, PCI stripped already
//!
//! Service bytes >= 0x40 (positive) and 0x7F (NAK) never collide with
//! an SF length nibble for the SSM services used here.

/// A deframed ISO-TP message: service byte + data (PyRRhic's
/// IsoTpPacket shape).
#[derive(Debug, Clone, PartialEq)]
pub struct IsoTpPacket {
    pub service: u8,
    pub data: Vec<u8>,
}

impl IsoTpPacket {
    pub fn bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(1 + self.data.len());
        v.push(self.service);
        v.extend_from_slice(&self.data);
        v
    }
}

/// Strip the PCI from a *single* CAN frame payload (SF-with-PCI shape).
/// Returns None if it is not a complete single frame.
pub fn deframe_single(payload: &[u8]) -> Option<IsoTpPacket> {
    let pci = *payload.first()?;
    if pci >> 4 != 0 {
        return None; // FF/CF/FC — handled by the stream deframer
    }
    let len = (pci & 0xF) as usize; // SF length lives in the low nibble
    if len == 0 {
        return None;
    }
    if payload.len() < 1 + len {
        return None;
    }
    let svc = payload[1];
    Some(IsoTpPacket {
        service: svc,
        data: payload[2..1 + len].to_vec(),
    })
}

/// Stream deframer consuming raw CAN frames that still carry their PCI
/// (mock-PHY shape: payload = [id:4BE][PCI][service][data]).
#[derive(Default)]
pub struct Deframer {
    // (service, data-so-far, total msg len, next expected CF seq)
    buffer: Option<(u8, Vec<u8>, usize, u8)>,
}

impl Deframer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop any in-progress reassembly (new request boundary).
    pub fn reset(&mut self) {
        self.buffer = None;
    }

    /// Feed one raw CAN frame (4-byte BE id prefix + PCI'd payload);
    /// returns a complete message when reassembly finishes.
    pub fn push_raw_frame(&mut self, payload: &[u8]) -> Option<IsoTpPacket> {
        if payload.len() < 6 {
            return None; // [id:4][pci][service] minimum
        }
        let pci_byte = payload[4];
        let body = &payload[5..];
        match pci_byte >> 4 {
            0 => {
                // single frame: len counts service+data
                let len = (pci_byte & 0xF) as usize;
                if len == 0 {
                    return None;
                }
                let n = len.min(body.len());
                let svc = body[0];
                Some(IsoTpPacket {
                    service: svc,
                    data: body[1..n].to_vec(),
                })
            }
            1 => {
                // first frame: 12-bit total length across pci low nibble + body[0]
                let total = (((pci_byte & 0xF) as usize) << 8) | body[0] as usize;
                let svc = body[1];
                let data = body[2..].to_vec();
                self.buffer = Some((svc, data, total, 1));
                self.check_complete()
            }
            2 => {
                // consecutive frame: seq in low nibble, wraps mod 16
                let seq = pci_byte & 0xF;
                let done = {
                    let buf = self.buffer.as_mut()?;
                    if seq != buf.3 {
                        self.buffer = None;
                        return None;
                    }
                    buf.1.extend_from_slice(body);
                    buf.3 = (buf.3 + 1) & 0xF;
                    buf.1.len() + 1 >= buf.2
                };
                if done { self.take_complete() } else { None }
            }
            _ => None, // flow control etc. handled at the PHY layer
        }
    }

    fn check_complete(&mut self) -> Option<IsoTpPacket> {
        let done = self
            .buffer
            .as_ref()
            .map(|b| b.1.len() + 1 >= b.2)
            .unwrap_or(false);
        if done { self.take_complete() } else { None }
    }

    fn take_complete(&mut self) -> Option<IsoTpPacket> {
        let (service, mut data, total, _) = self.buffer.take()?;
        // CFs are zero/CC-padded past the message end: trim to total
        // (total counts service + data; `data` excludes the service byte)
        data.truncate(total.saturating_sub(1));
        Some(IsoTpPacket { service, data })
    }

    /// Normalize a PHY-provided message (already-reassembled, PCI-stripped
    /// payload with leading service byte — the real Openport/DLL path):
    /// returns the packet untouched; None only when empty.
    pub fn normalize_reassembled(payload: &[u8]) -> Option<IsoTpPacket> {
        let (&svc, data) = payload.split_first()?;
        Some(IsoTpPacket {
            service: svc,
            data: data.to_vec(),
        })
    }

    /// Reassemble one raw CAN frame given as (id, payload) — the shape
    /// `Phy::read` delivers for raw-frame PHYs.
    pub fn push_can_frame(&mut self, id: u32, payload: &[u8]) -> Option<IsoTpPacket> {
        let mut buf = Vec::with_capacity(4 + payload.len());
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(payload);
        self.push_raw_frame(&buf)
    }

    /// Segment a message (service + data) into PCI'd 8-byte CAN frames,
    /// as the mock ECU side and Denso itself do it.
    pub fn segment(service: u8, data: &[u8], can_id: u32) -> Vec<(u32, Vec<u8>)> {
        let msg_len = 1 + data.len();
        if msg_len <= 7 {
            let mut frame = vec![0x00 | msg_len as u8, service];
            frame.extend_from_slice(data);
            frame.resize(8, 0); // zero pad, as Denso does
            return vec![(can_id, frame)];
        }
        let mut frames = Vec::new();
        // first frame: 2 PCI bytes + service + first data bytes
        let first_room = 6.min(1 + data.len()); // bytes of message after PCI
        let take = (first_room - 1).min(data.len());
        let mut frame = vec![
            0x10 | ((msg_len >> 8) as u8 & 0xF),
            (msg_len & 0xFF) as u8,
            service,
        ];
        frame.extend_from_slice(&data[..take]);
        frames.push((can_id, frame));
        let mut off = take;
        let mut seq = 1u8;
        while off < data.len() {
            let end = (off + 7).min(data.len());
            let mut frame = vec![0x20 | (seq & 0xF)];
            frame.extend_from_slice(&data[off..end]);
            frame.resize(8, 0xCC); // CF padding, like Denso
            frames.push((can_id, frame));
            off = end;
            seq = (seq + 1) & 0xF;
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_frame_with_pci() {
        // '67 01 13 37 C0 DE' style: 6-byte SF, zero-padded
        let p = deframe_single(&[0x06, 0x67, 0x01, 0x13, 0x37, 0xC0, 0xDE, 0x00]).unwrap();
        assert_eq!(p.service, 0x67);
        assert_eq!(p.data, vec![0x01, 0x13, 0x37, 0xC0, 0xDE]);
    }

    #[test]
    fn nak_single_frame() {
        let p = deframe_single(&[0x03, 0x7F, 0xA0, 0x31, 0, 0, 0, 0]).unwrap();
        assert_eq!(p.service, 0x7F);
        assert_eq!(p.data, vec![0xA0, 0x31]);
    }

    #[test]
    fn raw_frame_stream_roundtrip() {
        // 45+ byte identify response segmented by `segment`, fed back
        // through push_raw_frame with a 4-byte CAN id prefix
        let service = 0x6A;
        let data: Vec<u8> = (0..59).map(|i| (i * 7) as u8).collect();
        let frames = Deframer::segment(service, &data, 0x7E8);
        assert!(frames.len() >= 9, "expect multiframe: got {}", frames.len());

        let mut d = Deframer::default();
        let mut got = None;
        for (id, pci_payload) in &frames {
            let mut raw = id.to_be_bytes().to_vec();
            raw.extend_from_slice(pci_payload);
            if let Some(pkt) = d.push_raw_frame(&raw) {
                got = Some(pkt);
            }
        }
        let got = got.expect("reassembled");
        assert_eq!(got.service, service);
        assert_eq!(got.data, data);
    }

    #[test]
    fn cf_seq_wraps_mod_16() {
        // >15 CFs => 112+ bytes; verify seq wraps and reassembly still works
        let data: Vec<u8> = (0..130).map(|i| (i % 251) as u8).collect();
        let frames = Deframer::segment(0x28, &data, 0x7E8);
        let mut d = Deframer::default();
        let mut got = None;
        for (id, pci_payload) in &frames {
            let mut raw = id.to_be_bytes().to_vec();
            raw.extend_from_slice(pci_payload);
            if let Some(pkt) = d.push_raw_frame(&raw) {
                got = Some(pkt);
            }
        }
        let got = got.expect("reassembled across seq wrap");
        assert_eq!(got.data, data);
    }

    #[test]
    fn out_of_order_cf_aborts() {
        let mut d = Deframer::default();
        d.push_raw_frame(&[0, 0, 7, 0xE8, 0x10, 0x0C, 0x6A, 1]);
        // CF with seq 5 instead of expected 1
        assert!(
            d.push_raw_frame(&[0, 0, 7, 0xE8, 0x25, 2, 3, 4, 5, 6, 7, 8])
                .is_none()
        );
        assert!(d.buffer.is_none(), "buffer cleared on seq mismatch");
    }

    #[test]
    fn normalize_reassembled_path() {
        let p = Deframer::normalize_reassembled(&[0x28, 1, 2, 3]).unwrap();
        assert_eq!(p.service, 0x28);
        assert_eq!(p.data, vec![1, 2, 3]);
        assert!(Deframer::normalize_reassembled(&[]).is_none());
    }
}
