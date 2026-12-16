// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! SSM service/request constants and packet builders — port of PyRRhic
//! `comms/protocol/ssm.py` request builders for the CAN path (K-Line
//! checksum helpers included; CAN framing itself is in rt-comms).

pub const SERVICE_IDENTIFY: u8 = 0xAA;
pub const SERVICE_READ_ADDRESSES: u8 = 0xA8;
pub const SERVICE_READ_BLOCK: u8 = 0xA0;
pub const SERVICE_READ_MEMORY: u8 = 0xA4;
pub const SERVICE_WRITE_BLOCK: u8 = 0xB0;
pub const SERVICE_WRITE_ADDRESSES: u8 = 0xB8;
/// MerpMod-patched RAM-tune writer (bench A2TB000N, `_RamtuneWriteSvc`
/// hooked at 0x93C24): the OEM B0/B8 block-write services are never
/// answered by this ECU's CAN-SSM app layer (same silence as A0), so the
/// patch hooks service 0xB7 with the *identical* B0 frame
/// (`[addr3][count-1][data..]`) as a drop-in writer for the RAM window.
/// Gated to the RAM hole only; ack is `F7 <count-1>` (no addr echo);
/// NAK 0x13 malformed, 0x22 window-violation/verify-fail. No security gate.
pub const SERVICE_WRITE_RAMTUNE: u8 = 0xB7;
pub const SERVICE_CLEAR_MEMORY: u8 = 0x8D;
pub const SERVICE_START_DIAG_SESSION: u8 = 0x80;
pub const SERVICE_STOP_DIAG_SESSION: u8 = 0x81;
pub const SERVICE_SECURITY_ACCESS: u8 = 0x27;

pub const CAN_REQ_PHYSICAL_ECU: u32 = 0x7E0;
pub const CAN_RESP_ECU: u32 = 0x7E8;
pub const CAN_RESP_TCU: u32 = 0x7E9;

// SSM positive responses echo the request service with bit 6 set:
// resp == request | 0x40 (Subaru convention: A8->E8, AA->EA, A0->E0,
// B0->F0, B8->F8, 27->67). Confirmed against ROM-side behavior and
// the Python ECU emulator.
pub const RESP_IDENTIFY: u8 = SERVICE_IDENTIFY | 0x40;
pub const RESP_READ_ADDRESSES: u8 = SERVICE_READ_ADDRESSES | 0x40;
pub const RESP_READ_BLOCK: u8 = SERVICE_READ_BLOCK | 0x40;
pub const RESP_READ_MEMORY: u8 = SERVICE_READ_MEMORY | 0x40;
pub const RESP_WRITE_BLOCK: u8 = SERVICE_WRITE_BLOCK | 0x40;
pub const RESP_WRITE_ADDRESSES: u8 = SERVICE_WRITE_ADDRESSES | 0x40;
pub const RESP_WRITE_RAMTUNE: u8 = SERVICE_WRITE_RAMTUNE | 0x40;
pub const RESP_SECURITY_ACCESS: u8 = SERVICE_SECURITY_ACCESS | 0x40;
pub const RESP_NACK: u8 = 0x7F;

/// NAK code for unsupported service / invalid format (ecu_sim.py:294).
pub const NAK_GENERIC: u8 = 0x31;
/// NAK code for unsupported sub-function (ecu_sim.py:410).
pub const NAK_SUBFUNC: u8 = 0x12;
/// B7 writer NAKs from the patch (`_RamtuneWriteSvc`): frame malformed.
pub const NAK_MALFORMED: u8 = 0x13;
/// B7 writer NAKs from the patch: target outside RAM window, or
/// read-back verify mismatch.
pub const NAK_WINDOW: u8 = 0x22;

/// Write-NAK codes that mean "security access needed again".
pub const NAK_SECURITY_DENIED: u8 = 0x33;
pub const NAK_INVALID_KEY: u8 = 0x35;

pub fn is_write_ack(service: u8) -> bool {
    service == RESP_WRITE_ADDRESSES || service == RESP_WRITE_BLOCK
}

/// 24-bit RAM/ROM address as the 3 wire bytes SSM uses.
pub fn addr3(addr: u32) -> [u8; 3] {
    [(addr >> 16) as u8, (addr >> 8) as u8, addr as u8]
}

/// Decode 3-byte address chunks (A8 request lists, response echoes).
pub fn parse_address_list(body: &[u8]) -> Vec<u32> {
    body.chunks_exact(3)
        .map(|c| ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | c[2] as u32)
        .collect()
}

/// `A0` request after the service byte: `[0x00, addr3, len-1]`.
pub fn parse_read_block_request(body: &[u8]) -> (u32, usize, bool) {
    let b = if body.first().copied() == Some(0x00) {
        &body[1..]
    } else {
        body
    };
    if b.len() < 4 {
        return (0, 0, false);
    }
    let addr = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
    (addr, b[3] as usize + 1, true)
}

/// `B0` request after the service byte: `[addr3, len-1, data...]`.
pub fn parse_write_block_request(body: &[u8]) -> (u32, &[u8], bool) {
    if body.len() < 5 {
        return (0, &[], false);
    }
    let addr = ((body[0] as u32) << 16) | ((body[1] as u32) << 8) | body[2] as u32;
    let len = body[3] as usize + 1;
    let data = &body[4..];
    if data.len() != len {
        return (addr, data, false);
    }
    (addr, data, true)
}

/// `B8` request after the service byte: `[addr3, data...]`.
pub fn parse_write_addresses_request(body: &[u8]) -> (u32, &[u8], bool) {
    if body.len() < 4 {
        return (0, &[], false);
    }
    let addr = ((body[0] as u32) << 16) | ((body[1] as u32) << 8) | body[2] as u32;
    (addr, &body[3..], true)
}

/// Generic "service not supported / invalid format" NAK (code 0x31,
/// ecu_sim.py:294).
pub fn nak_message(service: u8) -> Vec<u8> {
    vec![RESP_NACK, service, NAK_GENERIC]
}

/// NAK with an explicit code (security-denied 0x33, invalid-key 0x35...).
pub fn secure_nak_message(service: u8, code: u8) -> Vec<u8> {
    vec![RESP_NACK, service, code]
}

/// K-Line packet checksum: sum of every byte after the length byte.
pub fn kline_checksum(payload: &[u8]) -> u8 {
    payload.iter().fold(0u8, |s, b| s.wrapping_add(*b))
}

pub fn kline_header(dest: u8, payload: &[u8]) -> Vec<u8> {
    // '80 <dest> F0 <len> <payload> <sum>'
    let mut v = Vec::with_capacity(5 + payload.len());
    v.extend_from_slice(&[0x80, dest, 0xF0, payload.len() as u8]);
    v.extend_from_slice(payload);
    v.push(kline_checksum(payload));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kline_packet_shape() {
        // 0x21 01 02 03 04 05 06 + sum
        let payload = vec![0x21, 1, 2, 3, 4, 5, 6];
        let pkt = kline_header(0xF0, &payload);
        assert_eq!(&pkt[..4], &[0x80, 0xF0, 0xF0, 0x07]);
        let sum = payload.iter().fold(0u8, |s, b| s.wrapping_add(*b));
        assert_eq!(*pkt.last().unwrap(), sum);
    }

    #[test]
    fn write_acks_not_confused_with_pci() {
        // service >= 0x40 keeps the high nibble set: PCI-ambiguity guard
        assert!(is_write_ack(RESP_WRITE_ADDRESSES));
        assert!(is_write_ack(RESP_WRITE_BLOCK));
        assert!(!is_write_ack(RESP_READ_ADDRESSES));
    }
}
