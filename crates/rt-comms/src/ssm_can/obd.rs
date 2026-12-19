//! Engine endpoint only: SAE J1979 diagnostics and a distinct Subaru SSM memory clear.
use super::*;
use crate::diagnostics::{ObdFrame, Operation, Report};

const CLEAR_SETTLE: Duration = Duration::from_secs(1);
const READBACK_RETRY: Duration = Duration::from_millis(250);
const READBACK_ATTEMPTS: usize = 3;

impl SsmCan {
    pub(crate) fn obd_candidate(&self) -> bool {
        self.resp_id == CAN_RESP_ECU
            && self.ecu_id.as_deref() == Some("52125A5007")
            && self.phy.as_ref().type_id()
                == std::any::TypeId::of::<crate::openport::OpenPortIso15765>()
    }
    pub(crate) fn obd(&mut self, op: Operation, deadline: Instant) -> Result<Report> {
        if !self.obd_candidate() {
            return Err(Error::Other("unsupported diagnostic target".into()));
        }
        run(op, |q| {
            let request_budget = Duration::from_millis(1400);
            let left = deadline.saturating_duration_since(Instant::now());
            if q == [4] && left < request_budget * 2 + CLEAR_SETTLE {
                return Err(Error::Other(
                    "insufficient time for clear and verification; clear not sent".into(),
                ));
            }
            if left < request_budget {
                return Err(Error::Other("diagnostic deadline reached".into()));
            }
            Ok(self.request(q, q[0] + 0x40, 600)?.data)
        })
    }
}

fn code(a: u8, b: u8) -> String {
    format!(
        "{}{:02X}{b:02X}",
        b"PCBU"[(a >> 6) as usize] as char,
        a & 63
    )
}
fn codes(data: &[u8]) -> Result<Vec<String>> {
    let Some((&count, bytes)) = data.split_first() else {
        return Err(Error::BadResponse("missing OBD code count".into()));
    };
    let (pairs, odd) = bytes.as_chunks();
    if !odd.is_empty() || pairs.len() != usize::from(count) || pairs.contains(&[0, 0]) {
        return Err(Error::BadResponse("invalid OBD code list".into()));
    }
    Ok(pairs.iter().map(|&[a, b]| code(a, b)).collect())
}

fn run(op: Operation, mut ask: impl FnMut(&[u8]) -> Result<Vec<u8>>) -> Result<Report> {
    match op {
        Operation::ReadStoredDtcs => Ok(Report::ObdCodes(codes(&ask(&[3])?)?)),
        Operation::ReadFreezeFrames => {
            let mut field = |pid: u8, len: usize| -> Result<Vec<u8>> {
                let data = ask(&[2, pid, 0])?;
                if data.len() != len + 2 || !data.starts_with(&[pid, 0]) {
                    return Err(Error::BadResponse(format!(
                        "wrong frame or length for PID {pid:02X}"
                    )));
                }
                Ok(data[2..].to_vec())
            };
            let trigger = field(2, 2)?;
            if trigger == [0, 0] {
                return Ok(Report::ObdFrames(vec![]));
            }
            let rpm = field(12, 2)?;
            let coolant_c = i16::from(field(5, 1)?[0]) - 40;
            let vehicle_speed_kph = field(13, 1)?[0];
            if trigger != field(2, 2)? {
                return Err(Error::BadResponse(
                    "freeze frame changed during read".into(),
                ));
            }
            Ok(Report::ObdFrames(vec![ObdFrame {
                code: code(trigger[0], trigger[1]),
                rpm: f32::from(u16::from_be_bytes([rpm[0], rpm[1]])) / 4.0,
                coolant_c,
                vehicle_speed_kph,
            }]))
        }
        Operation::ClearDtcs | Operation::ClearEcmMemory => {
            if ask(&[1, 12])? != [12, 0, 0] || ask(&[1, 13])? != [13, 0] {
                return Err(Error::Other(
                    "clear refused: need verified zero RPM and speed".into(),
                ));
            }
            if matches!(op, Operation::ClearEcmMemory) {
                // RomRaider ISO15765 SSMProtocol.constructEcuResetRequest.
                // One fixed request only. No alternate writes or OBD fallback.
                let echo = ask(&[SERVICE_WRITE_ADDRESSES, 0, 0, 0x60, 0x40]).map_err(|e| {
                    Error::Other(format!(
                        "SSM memory clear not confirmed: {e}; check ECU state"
                    ))
                })?;
                if echo != [0x40] {
                    return Err(Error::BadResponse(
                        "Unexpected SSM memory clear echo; outcome unknown".into(),
                    ));
                }
                log::info!(
                    "SSM ECM memory clear acknowledged; learning not independently verified"
                );
                return Ok(Report::MemoryClearAcknowledged);
            }
            let ack = ask(&[4]).map_err(|e| {
                Error::Other(format!(
                    "clear outcome unknown: {e}; re-read before retrying"
                ))
            })?;
            if !ack.is_empty() {
                return Err(Error::BadResponse(
                    "unexpected clear acknowledgment; outcome unknown".into(),
                ));
            }
            // Keep the bus worker idle while the ECU settles. Never repeat $04.
            log::info!("OBD clear acknowledged; settling for {CLEAR_SETTLE:?}");
            std::thread::sleep(CLEAR_SETTLE);
            let mut attempt = 1;
            loop {
                log::info!("OBD clear readback attempt {attempt}/{READBACK_ATTEMPTS}");
                match ask(&[3]).and_then(|v| codes(&v)) {
                    Ok(remaining) => {
                        log::info!(
                            "OBD clear readback: {} stored codes remaining",
                            remaining.len()
                        );
                        return Ok(Report::ObdClear { remaining });
                    }
                    Err(Error::Timeout) if attempt < READBACK_ATTEMPTS => {
                        log::warn!(
                            "OBD clear readback timed out; retrying read in {READBACK_RETRY:?}"
                        );
                        attempt += 1;
                        std::thread::sleep(READBACK_RETRY);
                    }
                    Err(e) => {
                        log::warn!("OBD clear readback failed on attempt {attempt}: {e}");
                        return Err(Error::Other(format!(
                            "clear acknowledged but readback failed: {e}; scan again to verify"
                        )));
                    }
                }
            }
        }
        Operation::ClearAdaptations => Err(Error::Other(
            "unsupported: no verified selective adaptation reset".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Operation::*;
    #[test]
    fn general_reset_checks_stationary_and_requires_exact_echo() {
        for reply in [vec![], vec![0], vec![0x40, 0], vec![0x40]] {
            let mut requests = Vec::new();
            let result = run(ClearEcmMemory, |q| {
                requests.push(q.to_vec());
                Ok(match q {
                    [1, 12] => vec![12, 0, 0],
                    [1, 13] => vec![13, 0],
                    [0xb8, 0, 0, 0x60, 0x40] => reply.clone(),
                    _ => panic!(),
                })
            });
            assert_eq!(requests.len(), 3);
            assert_eq!(
                matches!(result, Ok(Report::MemoryClearAcknowledged)),
                reply == [0x40]
            );
        }
        assert!(
            run(ClearEcmMemory, |q| {
                assert_eq!(q, [1, 12]);
                Ok(vec![12, 1, 0])
            })
            .is_err()
        );
    }

    #[test]
    fn counted_codes_and_invalid_lengths() {
        assert_eq!(codes(&[2, 3, 1, 0xc1, 0xab]).unwrap(), ["P0301", "U01AB"]);
        assert!(codes(&[0]).unwrap().is_empty());
        for a in [&[][..], &[1, 0, 0], &[2, 3, 1], &[0, 1, 2]] {
            assert!(codes(a).is_err());
        }
    }
    #[test]
    fn snapshot_requires_matching_frame_and_stable_trigger() {
        let mut rows = vec![
            vec![2, 0, 3, 1],
            vec![12, 0, 35, 0],
            vec![5, 0, 130],
            vec![13, 0, 54],
            vec![2, 0, 3, 1],
        ];
        let Report::ObdFrames(f) = run(ReadFreezeFrames, |_| Ok(rows.remove(0))).unwrap() else {
            panic!()
        };
        assert_eq!(
            (f[0].code.as_str(), f[0].rpm, f[0].coolant_c),
            ("P0301", 2240.0, 90)
        );
        assert!(run(ReadFreezeFrames, |_| Ok(vec![2, 1, 3, 1])).is_err());
        let mut n = 0;
        assert!(
            run(ReadFreezeFrames, |q| {
                n += 1;
                Ok(match q[1] {
                    2 => vec![2, 0, 3, n],
                    12 => vec![12, 0, 0, 0],
                    p => vec![p, 0, 0],
                })
            })
            .is_err()
        );
    }
    #[test]
    fn clear_does_not_assume_success() {
        for speed in [0, 1] {
            let mut clears = 0;
            let result = run(ClearDtcs, |q| {
                Ok(match q {
                    [1, 12] => vec![12, 0, 0],
                    [1, 13] => vec![13, speed],
                    [4] => {
                        clears += 1;
                        vec![]
                    }
                    [3] => vec![1, 3, 1],
                    _ => panic!(),
                })
            });
            if speed == 0 {
                assert!(matches!(result,Ok(Report::ObdClear{remaining}) if remaining==["P0301"]));
                assert_eq!(clears, 1);
            } else {
                assert!(result.is_err());
                assert_eq!(clears, 0);
            }
        }
    }
    #[test]
    fn clear_settles_and_retries_only_readback_timeouts() {
        for (timeouts, expected_reads) in [(2, 3), (3, 3), (0, 1)] {
            let mut cleared = None;
            let mut reads = 0;
            let result = run(ClearDtcs, |q| match q {
                [1, 12] => Ok(vec![12, 0, 0]),
                [1, 13] => Ok(vec![13, 0]),
                [4] => {
                    assert!(cleared.replace(Instant::now()).is_none(), "repeated clear");
                    Ok(vec![])
                }
                [3] => {
                    assert!(cleared.unwrap().elapsed() >= Duration::from_secs(1));
                    reads += 1;
                    if reads <= timeouts {
                        Err(Error::Timeout)
                    } else if timeouts == 0 {
                        Ok(vec![1])
                    }
                    // malformed, never retry
                    else {
                        Ok(vec![0])
                    }
                }
                _ => panic!(),
            });
            assert_eq!(reads, expected_reads);
            if timeouts == 2 {
                assert!(
                    matches!(result, Ok(Report::ObdClear { remaining }) if remaining.is_empty())
                );
            } else {
                assert!(result.unwrap_err().to_string().contains("readback failed"));
            }
        }
    }

    #[test]
    fn clear_requires_standstill_ack_and_readback() {
        let mut sent = vec![];
        let res = run(ClearDtcs, |q| {
            sent.push(q.to_vec());
            Ok(match q {
                [1, 12] => vec![12, 0, 0],
                [1, 13] => vec![13, 0],
                [4] => vec![],
                [3] => vec![0],
                _ => panic!(),
            })
        });
        assert!(res.is_ok());
        assert_eq!(sent, [vec![1, 12,], vec![1, 13], vec![4], vec![3]]);
        assert!(
            run(ClearDtcs, |q| {
                assert_eq!(q, [1, 12]);
                Ok(vec![12, 0, 1])
            })
            .is_err()
        );
        assert!(run(ClearAdaptations, |_| panic!()).is_err());
    }
}
