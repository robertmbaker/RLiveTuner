//! SAE J1979 Mode 09 on the existing physical engine channel.
use super::*;
use rt_core::snapshot::VehicleInfo;

type Reply<T> = std::result::Result<T, &'static str>;

impl SsmCan {
    pub(crate) fn vehicle_info(&mut self) -> Option<VehicleInfo> {
        if self.resp_id != CAN_RESP_ECU || !self.phy.supports_vehicle_info() {
            return None;
        }
        let end = Instant::now() + Duration::from_millis(1200);
        let info = discover(|pid| {
            let reply = self.mode09(pid, end);
            log::debug!(
                "Mode 09 PID {pid:02X}: {}",
                reply
                    .as_ref()
                    .map_or_else(|reason| *reason, |_| "reply received")
            );
            reply
        });
        log::debug!(
            "Mode 09 VIN: {}, calibration IDs: {}, CVNs: {}",
            info.vin.as_ref().map_or_else(|reason| *reason, |_| "valid"),
            info.calibration_ids.len(),
            info.cvns.len()
        );
        Some(info)
    }

    fn mode09(&mut self, pid: u8, end: Instant) -> Reply<Vec<u8>> {
        let deadline = end.min(Instant::now() + Duration::from_millis(350));
        if deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(100) {
            return Err("timeout");
        }
        self.deframer.reset();
        self.phy.clear_buffers();
        self.phy
            .write(CAN_REQ_PHYSICAL_ECU, &[9, pid], 100)
            .map_err(|_| "transport error")?;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(msg) = self.recv_message(left.as_millis().clamp(1, 100) as u32) else {
                continue;
            };
            match (msg.service, msg.data.as_slice()) {
                (0x49, [p, data @ ..]) if *p == pid => return Ok(data.to_vec()),
                (RESP_NACK, [9, 0x78]) => continue, // pending, never extend deadline
                (RESP_NACK, [9, 0x11 | 0x12 | 0x31]) => return Err("unsupported"),
                (RESP_NACK, [9, ..]) => return Err("ECU rejected request"),
                _ => continue,
            }
        }
        Err("timeout")
    }
}

fn discover(mut ask: impl FnMut(u8) -> Reply<Vec<u8>>) -> VehicleInfo {
    // Only PIDs 1..8 are relevant. If discovery fails try VIN alone.
    let mask = ask(0).ok().filter(|v| v.len() == 4).map(|v| v[0]);
    let vin = if mask.is_some_and(|m| m & 0x40 == 0) {
        Err("unsupported")
    } else {
        ask(2).and_then(|data| parse_vin(&data))
    };
    let mut info = VehicleInfo {
        vin,
        calibration_ids: vec![],
        cvns: vec![],
    };
    let mask = mask.unwrap_or_default();
    if mask & 0x10 != 0 {
        info.calibration_ids = ask(4)
            .and_then(|data| {
                records(&data, 16, |field| {
                    let text = std::str::from_utf8(field)
                        .ok()?
                        .trim_end_matches(['\0', ' ']);
                    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic() || b == b' '))
                        .then(|| text.to_owned())
                })
            })
            .unwrap_or_default();
    }
    if mask & 0x04 != 0 {
        info.cvns = ask(6)
            .and_then(|data| {
                records(&data, 4, |field| {
                    Some(format!(
                        "{:08X}",
                        u32::from_be_bytes(field.try_into().ok()?)
                    ))
                })
            })
            .unwrap_or_default();
    }
    info
}

fn records(
    data: &[u8],
    width: usize,
    parse: impl Fn(&[u8]) -> Option<String>,
) -> Reply<Vec<String>> {
    let (&count, bytes) = data.split_first().ok_or("missing count")?;
    if count == 0 || bytes.len() != count as usize * width {
        return Err("invalid record length");
    }
    bytes
        .chunks_exact(width)
        .map(|field| parse(field).ok_or("invalid record"))
        .collect()
}

fn parse_vin(data: &[u8]) -> Reply<String> {
    let [1, vin @ ..] = data else {
        return Err("invalid VIN count");
    };
    if vin.len() != 17
        || vin == b"00000000000000000"
        || !vin
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P' | b'R'..=b'Z'))
    {
        return Err("invalid VIN");
    }
    String::from_utf8(vin.to_vec()).map_err(|_| "invalid VIN")
}

#[cfg(test)]
mod tests {
    use super::*;
    const VIN: &[u8] = b"\x014S3BL676586000001";

    #[test]
    fn strict_vin() {
        assert_eq!(parse_vin(VIN).unwrap(), "4S3BL676586000001");
        for bad in [
            &VIN[..17],
            &VIN[1..],
            b"\x0100000000000000000",
            b"\x014S3BL676586000001 ",
        ] {
            assert!(parse_vin(bad).is_err());
        }
        for c in b"IOQx -\0\xff" {
            let mut bad = VIN.to_vec();
            bad[5] = *c;
            assert!(parse_vin(&bad).is_err());
        }
        let mut bad = VIN.to_vec();
        bad[0] = 2;
        assert!(parse_vin(&bad).is_err());
    }

    #[test]
    fn capability_fallback_and_record_boundaries() {
        for discovery in [Err("timeout"), Ok(vec![0])] {
            let info = discover(|pid| match pid {
                0 => discovery.clone(),
                2 => Ok(VIN.to_vec()),
                _ => panic!(),
            });
            assert!(info.vin.is_ok());
            assert!(!format!("{info:?}").contains("4S3"));
        }
        let info = discover(|pid| match pid {
            0 => Ok(vec![0x14, 0, 0, 0]),
            4 => Ok(vec![2; 17]),
            6 => Ok(vec![2, 0, 1, 2, 3, 4, 5, 6, 7]),
            _ => panic!(),
        });
        assert_eq!(info.vin, Err("unsupported"));
        assert!(info.calibration_ids.is_empty());
        assert_eq!(info.cvns, ["00010203", "04050607"]);
    }
}
