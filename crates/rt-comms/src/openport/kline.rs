// FastECU protocol adaptation by RLiveTuner contributors, 2026-12-30.
// FastECU-derived portions remain under GNU GPL v3. No warranty.
// See LICENSES/GPL-3.0.txt and THIRD_PARTY.md.

//! OpenPort 2.0 channel 3 (ISO 9141): Subaru SSM over K-Line, and the framing
//! of the K-Line flash kernels.
//!
//! The line carries bytes, not messages. SSM and the kernel each put a header,
//! a length and an 8-bit sum around theirs:
//!
//! ```text
//! SSM     80 <to> <from> <len> <payload> <sum>
//! kernel  BE EF <len:2BE> <payload> <sum>
//! ```
//!
//! Ported from FastECU `flash_ecu_subaru_denso_sh705x_kline.cpp`. Tested
//! against a simulated cable and ECU only.

use super::*;
use crate::phy::KLine;

/// Speed of SSM, which the ECU application speaks.
pub const SSM_BAUD: u32 = 4800;
/// J2534 ISO9141_NO_CHECKSUM: we add and check the sums ourselves.
const NO_CHECKSUM: u32 = 0x200;
const DATA_RATE: u32 = 1;
/// (parameter, value): loopback off, P1_MAX, P3_MIN, P4_MIN, no parity, TINIL.
const CONFIG: [(u32, u32); 6] = [(3, 0), (7, 1), (0x0A, 0), (0x0C, 0), (0x16, 0), (0x14, 25)];

const ECU: u8 = 0x10;
const TESTER: u8 = 0xF0;
/// Identify is `BF` and `FF` on K-Line, `AA` and `EA` over CAN.
const KLINE_IDENTIFY: u8 = 0xBF;
const KLINE_RESP_IDENTIFY: u8 = 0xFF;

#[derive(Default)]
pub(super) struct KLineChannel {
    baud: u32,
}

fn sum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum: u8, b| sum.wrapping_add(*b))
}

/// Take the first whole frame with a good sum. `header` is what every frame
/// starts with, and `size` gives the length up to the sum once the header and
/// the length bytes are there. Noise in front of the frame is dropped.
fn take_frame(
    rx: &mut VecDeque<u8>,
    header: &[u8],
    size: impl Fn(&[u8]) -> Option<usize>,
) -> Option<Vec<u8>> {
    let bytes = rx.make_contiguous();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let head = header.len().min(rest.len());
        if rest[..head] == header[..head] {
            match size(rest).filter(|_| head == header.len()) {
                Some(size) if rest.len() > size => {
                    if sum(&rest[..size]) == rest[size] {
                        let frame = rest[..size].to_vec();
                        rx.drain(..at + size + 1);
                        return Some(frame);
                    }
                }
                _ => break, // the rest has not arrived
            }
        }
        at += 1;
    }
    rx.drain(..at);
    None
}

fn take_ssm(rx: &mut VecDeque<u8>) -> Option<Vec<u8>> {
    let size = |f: &[u8]| Some(4 + usize::from(*f.get(3)?));
    let frame = take_frame(rx, &[0x80, TESTER, ECU], size)?;
    let mut payload = frame[4..].to_vec();
    if payload.first() == Some(&KLINE_RESP_IDENTIFY) {
        payload[0] = rt_core::ssm::RESP_IDENTIFY;
    }
    Some(payload)
}

fn take_kernel(rx: &mut VecDeque<u8>) -> Option<Vec<u8>> {
    let size = |f: &[u8]| Some(4 + usize::from(u16::from_be_bytes([*f.get(2)?, *f.get(3)?])));
    take_frame(rx, &[0xBE, 0xEF], size)
}

fn ssm_frame(payload: &[u8]) -> Result<Vec<u8>> {
    let len = u8::try_from(payload.len())
        .map_err(|_| Error::Config("message too long for K-Line SSM".into()))?;
    let mut frame = vec![0x80, ECU, TESTER, len];
    frame.extend_from_slice(payload);
    if payload == [rt_core::ssm::SERVICE_IDENTIFY] {
        frame[4] = KLINE_IDENTIFY;
    }
    frame.push(sum(&frame));
    Ok(frame)
}

impl<T: OpenportTransport> OpenPortIso15765<T> {
    /// Close the CAN channels and open the K-Line one.
    pub(super) fn open_kline(&mut self) -> Result<()> {
        if self.can_channel_open {
            let _ = self.close_can_channel();
        }
        if self.filter_id.take().is_some() {
            let _ = self.eng_mut()?.close_channel(proto::ISO15765);
        }
        self.partial = None;
        let eng = self.eng_mut()?;
        let open = |eng: &mut AtEngine<T>| eng.open_channel(proto::ISO9141, SSM_BAUD, NO_CHECKSUM);
        match open(eng) {
            Err(AtError::Cable(CableError {
                code: cable_err::CHANNEL_IN_USE,
            })) => {
                eng.close_all();
                open(eng)?;
            }
            other => other?,
        }
        for (param, value) in CONFIG {
            if let Err(e) = eng.set_config(proto::ISO9141, param, value) {
                log::debug!("OpenPort K-Line SET_CONFIG {param}={value} skipped: {e}");
            }
        }
        // NORMAL filter, mask and pattern 0: pass every byte.
        if let Err(e) = eng.start_filter(proto::ISO9141, 1, 0, 4, &[0; 8]) {
            let _ = eng.close_channel(proto::ISO9141);
            return Err(e.into());
        }
        eng.kline_rx.clear();
        self.kline = Some(KLineChannel { baud: SSM_BAUD });
        Ok(())
    }

    pub(super) fn close_kline(&mut self) {
        if self.kline.take().is_some()
            && let Some(eng) = self.eng.as_mut()
        {
            let _ = eng.close_channel(proto::ISO9141);
            eng.kline_rx.clear();
        }
    }

    fn kline_send(&mut self, frame: &[u8], timeout_ms: u32) -> Result<()> {
        let baud = self.kline.as_ref().map_or(SSM_BAUD, |k| k.baud);
        // The cable answers when the last byte is out: 10 bits for each.
        let airtime = frame.len() as u32 * 10_000 / baud;
        self.eng_mut()?
            .transmit(proto::ISO9141, frame, 0, timeout_ms + airtime)
            .map_err(Error::from)
    }

    fn kline_wait(
        &mut self,
        timeout_ms: u32,
        take: impl Fn(&mut VecDeque<u8>) -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        loop {
            let eng = self.eng.as_mut()?;
            eng.pump_rx();
            if let Some(frame) = take(&mut eng.kline_rx) {
                return Some(frame);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match eng.t.wait_input(left) {
                None => std::thread::sleep(Duration::from_millis(2)),
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    log::debug!("OpenPort input wait failed: {e}");
                    return None;
                }
            }
        }
    }

    pub(super) fn kline_read(&mut self, timeout_ms: u32) -> Vec<CanFrame> {
        self.kline_wait(timeout_ms, take_ssm)
            .map(|data| CanFrame {
                id: rt_core::ssm::CAN_RESP_ECU,
                data,
            })
            .into_iter()
            .collect()
    }

    pub(super) fn kline_write(&mut self, payload: &[u8], timeout_ms: u32) -> Result<()> {
        let frame = ssm_frame(payload)?;
        log::debug!("OpenPort K-Line write -> {}", hex_encode(&frame));
        self.kline_send(&frame, timeout_ms)
    }
}

impl<T: OpenportTransport> KLine for OpenPortIso15765<T> {
    fn set_baud(&mut self, baud: u32) -> Result<()> {
        let eng = self.eng_mut()?;
        eng.set_config(proto::ISO9141, DATA_RATE, baud)?;
        eng.kline_rx.clear();
        self.kline = Some(KLineChannel { baud });
        Ok(())
    }

    fn send_kernel(&mut self, sdu: &[u8]) -> Result<()> {
        let mut frame = sdu.to_vec();
        frame.push(sum(sdu));
        self.kline_send(&frame, 1000)
    }

    fn recv_kernel(&mut self, timeout_ms: u32) -> Option<Vec<u8>> {
        self.kline_wait(timeout_ms, take_kernel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_noise_split_arrival_and_bad_sums() {
        let mut good = vec![0x80, TESTER, ECU, 3, 0xE8, 0x80, 0x10];
        good.push(sum(&good));
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        let mut rx: VecDeque<u8> = [&[0x80, 0x00], &bad[..], &good[..5]].concat().into();
        assert_eq!(take_ssm(&mut rx), None);
        rx.extend(&good[5..]);
        rx.extend(&good);
        for _ in 0..2 {
            assert_eq!(take_ssm(&mut rx).unwrap(), [0xE8, 0x80, 0x10]);
        }
        assert_eq!(take_ssm(&mut rx), None);
        assert!(rx.is_empty());

        let mut frame = vec![0xBE, 0xEF, 0, 2, 0x41, b'F'];
        frame.push(sum(&frame));
        for byte in &frame[..6] {
            rx.push_back(*byte);
            assert_eq!(take_kernel(&mut rx), None);
        }
        rx.push_back(frame[6]);
        assert_eq!(take_kernel(&mut rx).unwrap(), frame[..6]);
    }

    #[test]
    fn identify_is_translated_and_other_services_are_not() {
        let id = ssm_frame(&[rt_core::ssm::SERVICE_IDENTIFY]).unwrap();
        assert_eq!(id, [0x80, 0x10, 0xF0, 0x01, 0xBF, 0x40]);
        let read = ssm_frame(&[0xA8, 0, 0, 0, 0x0E]).unwrap();
        assert_eq!(read[..5], [0x80, 0x10, 0xF0, 5, 0xA8]);
        assert!(ssm_frame(&[0; 256]).is_err());
    }
}
