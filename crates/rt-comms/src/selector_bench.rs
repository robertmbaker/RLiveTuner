// Test-only implementation; shares the production OpenPort AT parser.
use rt_core::dynamic_push::{CAPABILITY as V1_IDLE, DATA_ID, REQUEST_ID};
use rt_core::dynamic_push_v2::{self as v2, SharedDataKind as Kind};

const GEN: u8 = 31;
const GAP: Duration = Duration::from_millis(10);
const B2_GAP: Duration = Duration::from_millis(20);
const WINDOW: Duration = Duration::from_millis(150);
const BASELINE: Duration = Duration::from_millis(500);
const TAIL: Duration = Duration::from_millis(100);
const DIAG_BASELINE: Duration = Duration::from_secs(1);
const DIAG_TAIL: Duration = Duration::from_secs(3);
const LIMIT: usize = 2048;
type ProbeResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Baseline,
    Upload,
    Confirm,
    Tail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trial {
    Selector,
    Diagnostic,
    DiagnosticB2Gap20,
    DiagnosticB3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiagPage {
    setup: u8,
    rx: u8,
    accepted: bool,
    id: u16,
    dlc: u8,
    op: u8,
    stage: u8,
    flags: u8,
}

#[derive(Default)]
struct Trace {
    rx: Vec<(Phase, Instant, OpenportMsg)>,
    tx: Vec<([u8; 8], Instant, Instant, bool)>,
    dropped: usize,
    contested: bool,
    diag_before: Option<DiagPage>,
    b3_before: Option<B3Page>,
    b2_incomplete_at_write: bool,
}

include!("selector_b3.rs");

fn classify(m: &OpenportMsg) -> Option<Kind> {
    (m.proto == proto::CAN && m.can_id == DATA_ID && m.rx_status == 0)
        .then(|| v2::classify_shared_data(&m.data))
}

fn diag_page(m: &OpenportMsg) -> Option<DiagPage> {
    if m.proto != proto::CAN || m.can_id != DATA_ID || m.rx_status != 0 {
        return None;
    }
    let [0xD4, counts, hi, lo, op, stage, 0xB1, flags] = *m.data else {
        return None;
    };
    let packed = u16::from_be_bytes([hi, lo]);
    Some(DiagPage {
        setup: counts >> 4,
        rx: counts & 15,
        accepted: packed & 0x8000 != 0,
        id: (packed >> 4) & 0x7ff,
        dlc: lo & 15,
        op,
        stage,
        flags,
    })
}

fn precommit_sample(m: &OpenportMsg) -> bool {
    diag_page(m).is_none() && matches!(classify(m), Some(Kind::V1Sample | Kind::V2Candidate(_)))
}

fn layout() -> v2::Layout {
    v2::Layout::new(1, 0).unwrap()
} // only catalog ID 1, at 100 Hz

impl Trace {
    fn is_local_selector_copy(&self, m: &OpenportMsg, now: Instant) -> bool {
        m.proto == proto::CAN
            && m.can_id == REQUEST_ID
            && m.rx_status == 0
            && self.tx.last().is_some_and(|(data, sent, ack, ok)| {
                *ok && m.data == *data
                    && now
                        .checked_duration_since(*ack)
                        .is_some_and(|age| age < Duration::from_millis(3))
                    && !self
                        .rx
                        .iter()
                        .rev()
                        .take_while(|(_, t, _)| *t >= *sent)
                        .any(|(_, _, r)| r.can_id == REQUEST_ID && r.rx_status == 0)
            })
    }

    fn pages(&self, phase: Phase) -> impl Iterator<Item = DiagPage> + '_ {
        self.rx.iter().filter_map(
            move |(p, _, m)| {
                if *p == phase { diag_page(m) } else { None }
            },
        )
    }

    fn diagnostic_baseline(&self) -> ProbeResult<DiagPage> {
        let mut pages = self.pages(Phase::Baseline);
        let first = pages
            .next()
            .ok_or("no D4...B1 baseline page; sent nothing")?;
        if first.setup == 15
            || first.rx != 0
            || first.stage != 0
            || first.flags != 0
            || first.accepted
            || first.id != 0
            || first.dlc != 0
            || first.op != 0
            || pages.any(|page| page != first)
        {
            return Err("diagnostic baseline dirty, unstable or saturated; sent nothing".into());
        }
        Ok(first)
    }

    fn diagnostic_delta(&self, first: DiagPage) -> ProbeResult<String> {
        if self.contested || self.dropped != 0 {
            return Err("contested or incomplete diagnostic trace".into());
        }
        let mut last = first;
        let mut count = 0;
        for page in self.pages(Phase::Tail) {
            // UMSR (bit 3) is a live snapshot, not sticky like the other flags.
            if page.setup < last.setup
                || page.rx < last.rx
                || last.stage & !page.stage != 0
                || last.flags & !page.flags & !8 != 0
            {
                return Err("diagnostic counter or sticky flag regressed; possible reset".into());
            }
            count += 1;
            last = page;
        }
        if count == 0 {
            return Err("no D4...B1 post-RELEASE page; RX is unknown".into());
        }
        let delta = |before, after| {
            if after == 15 {
                format!(">={}", after - before)
            } else {
                format!("+{}", after - before)
            }
        };
        Ok(format!(
            "DIAG_DELTA setup={} rx={} stage_added={:02X} flags_added={:02X} post_gate_accepted={} post_id={:03X} post_dlc={} post_opcode={:02X}",
            delta(first.setup, last.setup),
            delta(first.rx, last.rx),
            last.stage & !first.stage,
            last.flags & !first.flags,
            last.accepted,
            last.id,
            last.dlc,
            last.op
        ))
    }

    fn listen<T: OpenportTransport>(
        &mut self,
        eng: &mut AtEngine<T>,
        phase: Phase,
        until: Instant,
    ) -> ProbeResult<()> {
        loop {
            eng.pump_rx();
            let now = Instant::now();
            for m in eng.rx.drain(..) {
                // This cable also reports an immediate normal-status copy
                // with loopback off. Permit only one exact copy of the last
                // successful local command at the immediate post-ACK drain.
                let selector = m.can_id == REQUEST_ID && m.rx_status == 0;
                let local_copy = self.is_local_selector_copy(&m, now);
                self.contested |=
                    (selector && !local_copy) || (phase < Phase::Confirm && precommit_sample(&m));
                if self.rx.len() < LIMIT {
                    self.rx.push((phase, now, m));
                } else {
                    self.dropped += 1;
                }
            }
            if self.contested {
                return Err(
                    "foreign selector or pre-COMMIT sample; aborting without RELEASE".into(),
                );
            }
            if self.dropped != 0 || eng.selector_capture_dropped != 0 {
                return Err("capture overflow; incomplete trace".into());
            }
            let left = until.saturating_duration_since(now);
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(1)));
        }
    }

    fn send<T: OpenportTransport>(
        &mut self,
        eng: &mut AtEngine<T>,
        frame: [u8; 8],
        deadline: Option<Instant>,
    ) -> ProbeResult<()> {
        let mut body = [0; 12];
        body[..4].copy_from_slice(&REQUEST_ID.to_be_bytes());
        body[4..].copy_from_slice(&frame);
        let start = Instant::now();
        let res = match deadline {
            Some(deadline) => {
                b2_upload_transmit(eng, &body, deadline, &mut self.b2_incomplete_at_write)
            }
            None => eng
                .transmit(proto::CAN, &body, 0, 100)
                .map_err(|e| e.to_string().into()),
        };
        self.tx.push((frame, start, Instant::now(), res.is_ok()));
        res
    }

    fn print(&self, start: Instant, dropped: u64) {
        let mut counts = std::collections::BTreeMap::new();
        let mut decoder = v2::Receiver::default();
        let sent_commit = self
            .tx
            .iter()
            .find(|tx| tx.0[0] == v2::COMMIT)
            .map(|tx| tx.1);
        for (f, sent, done, ok) in &self.tx {
            println!(
                "HOST_TX host_us={} id=642 dlc=8 data={} adapter_ok={ok} adapter_return_us={}",
                (*sent - start).as_micros(),
                hex_encode(f),
                (*done - start).as_micros()
            );
        }
        for (phase, host, m) in &self.rx {
            let mut meta = String::new();
            let label = match classify(m) {
                _ if let Some(page) = diag_page(m) => {
                    meta = format!(
                        " setup={} rx={} gate_accepted={} last_id={:03X} last_dlc={} last_opcode={:02X} stage={:02X} flags={:02X}",
                        page.setup,
                        page.rx,
                        page.accepted,
                        page.id,
                        page.dlc,
                        page.op,
                        page.stage,
                        page.flags
                    );
                    "diagnostic_b1"
                }
                _ if let Some(page) = b3_page(m) => {
                    meta = format!(" {page:?}");
                    "diagnostic_b3"
                }
                Some(Kind::V1Idle) => "v1_idle",
                Some(Kind::V1Sample) => "v1_sample_shape",
                Some(Kind::V2Idle {
                    catalog_matches: true,
                }) => "v2_idle_match",
                Some(Kind::V2Idle {
                    catalog_matches: false,
                }) => "v2_idle_mismatch",
                Some(Kind::V2Candidate(h)) => {
                    meta = format!(
                        " expected_gen={GEN} got_gen={} index={} seq={}",
                        h.generation, h.fragment_index, h.sequence
                    );
                    if *phase == Phase::Confirm
                        && let Some(commit) = sent_commit
                    {
                        if *host - commit < WINDOW {
                            match decoder.receive_result(layout(), GEN, &m.data) {
                                Ok(_) => "v2_valid_within_host_window",
                                Err(e) => e.label(),
                            }
                        } else {
                            "v2_candidate_outside_host_window"
                        }
                    } else {
                        "v2_candidate_shape"
                    }
                }
                Some(Kind::InvalidLength) => "invalid_length",
                Some(Kind::OutsideV2Index) => "outside_v2_index",
                None if m.rx_status & 0x10 != 0 => "adapter_tx_indication",
                None if m.rx_status & 0x20 != 0 => "adapter_tx_echo",
                None if m.rx_status == 0 => "bus_rx_selector",
                None => "other_adapter_status",
            };
            *counts.entry((*phase, label)).or_insert(0) += 1;
            println!(
                "{phase:?} {label} drain_us={} adapter_us={} id={:03X} status={:02X} dlc={} data={}{meta}",
                (*host - start).as_micros(),
                m.timestamp_us,
                m.can_id,
                m.rx_status,
                m.data.len(),
                hex_encode(&m.data)
            );
        }
        let release_ack = self
            .tx
            .iter()
            .find(|tx| tx.0[0] == v2::RELEASE)
            .map(|tx| tx.3);
        println!(
            "SUMMARY expected_gen={GEN} host_tx={} upload_adapter_acks={} release_adapter_ack={release_ack:?} dropped={} contested={} {counts:?}",
            self.tx.len(),
            self.tx
                .iter()
                .filter(|tx| tx.0[0] != v2::RELEASE && tx.3)
                .count(),
            self.dropped as u64 + dropped,
            self.contested
        );
        if let Some(before) = self.diag_before {
            match (dropped, self.diagnostic_delta(before)) {
                (0, Ok(delta)) => println!("{delta}"),
                (0, Err(e)) => println!("DIAG_DELTA unavailable: {e}"),
                _ => println!("DIAG_DELTA unavailable: adapter capture overflow"),
            }
        }
        if let Some(before) = self.b3_before {
            match (dropped, self.b3_delta(before)) {
                (0, Ok(delta)) => println!("{delta}"),
                (0, Err(e)) => println!("B3_DELTA unavailable: {e}"),
                _ => println!("B3_DELTA unavailable: adapter capture overflow"),
            }
        }
    }
}

fn attach<T: OpenportTransport>(eng: &mut AtEngine<T>, filters: &mut Vec<u32>) -> ProbeResult<()> {
    for id in [REQUEST_ID, DATA_ID] {
        let filter = [u32::MAX.to_be_bytes(), id.to_be_bytes()].concat();
        filters.push(
            eng.start_filter(proto::CAN, 1, 0, 4, &filter)
                .map_err(|e| e.to_string())?,
        );
    }
    // On the physical OpenPort a looped-back local selector can have
    // RX status 0. Disable loopback so contention checks remain fail-closed
    // and do not mistake our own command for another controller.
    eng.set_config(proto::CAN, 3, 0)
        .map_err(|e| e.to_string())?;
    eng.pump_rx();
    eng.rx.clear();
    eng.selector_capture = true;
    Ok(())
}

// Reuse the AT parser but not the normal transmit's fixed 800 ms host wait.
// All six steps share one deadline, including the last adapter reply. This
// cannot retract an accepted USB write or preempt an OS call already in flight.
fn b2_upload_transmit<T: OpenportTransport>(
    eng: &mut AtEngine<T>,
    body: &[u8; 12],
    deadline: Instant,
    incomplete_at_write: &mut bool,
) -> ProbeResult<()> {
    let expired = "150 ms upload limit; no retry";
    let budget_us = deadline
        .saturating_duration_since(Instant::now())
        .as_micros()
        .min(transmit_budget_us(100) as u128);
    if budget_us == 0 {
        return Err(expired.into());
    }
    eng.seq += 1;
    let seq = eng.seq;
    let mut packet = format!("att5 12 0 {budget_us} {seq}\r\n").into_bytes();
    packet.extend_from_slice(body);
    let mut pending = packet.as_slice();
    // A partial AT packet may leave the cable waiting for binary payload.
    // Do not feed it a RELEASE or retry in that state.
    while !pending.is_empty() {
        if Instant::now() >= deadline {
            return Err(expired.into());
        }
        *incomplete_at_write = true;
        let n = eng.t.write_bytes(pending)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write zero").into());
        }
        pending = &pending[n..];
    }
    *incomplete_at_write = false;
    let suffix = format!(" {seq}");
    let success = format!("aro{suffix}");
    while Instant::now() < deadline {
        if eng.parse_buffered() {
            if Instant::now() >= deadline {
                break;
            }
            if let Some(reply) = eng.last_reply.take().filter(|r| r.ends_with(&suffix)) {
                return if reply == success {
                    Ok(())
                } else {
                    Err(format!("OpenPort ATT reply: {reply}").into())
                };
            }
            continue;
        }
        let chunk = eng.t.read_avail(4096)?;
        if chunk.is_empty() {
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(1)),
            );
        } else {
            eng.buf.extend(chunk);
        }
    }
    Err(expired.into())
}

fn attempt_trial<T: OpenportTransport>(
    eng: &mut AtEngine<T>,
    trace: &mut Trace,
    baseline: Duration,
    trial: Trial,
) -> ProbeResult<()> {
    trace.listen(eng, Phase::Baseline, Instant::now() + baseline)?;
    let idle = |matches| {
        trace.rx.iter().any(|(_, _, m)| {
            classify(m)
                == Some(Kind::V2Idle {
                    catalog_matches: matches,
                })
        })
    };
    if !idle(true) || idle(false) {
        return Err("no unambiguous matching v2 idle beacon; sent nothing".into());
    }
    let b2_gap20 = trial == Trial::DiagnosticB2Gap20;
    if b2_gap20 && trace.rx.iter().any(|(_, _, m)| b3_page(m).is_some()) {
        return Err("B3 marker present; B2 timing comparison sent nothing".into());
    }
    if trial == Trial::Diagnostic || b2_gap20 {
        trace.diag_before = Some(trace.diagnostic_baseline()?);
    }
    if trial == Trial::DiagnosticB3 {
        trace.b3_before = Some(trace.b3_baseline()?);
    }
    let deadline = Instant::now() + WINDOW;
    let gap = if b2_gap20 { B2_GAP } else { GAP };
    let upload = (|| -> ProbeResult<()> {
        for step in 0..6 {
            if let Some(last) = trace.tx.last() {
                let due = last.2 + gap;
                trace.listen(
                    eng,
                    Phase::Upload,
                    if b2_gap20 { due.min(deadline) } else { due },
                )?;
            }
            if Instant::now() >= deadline {
                return Err("150 ms upload limit; no retry".into());
            }
            trace.send(
                eng,
                layout().request(GEN, step),
                b2_gap20.then_some(deadline),
            )?;
        }
        trace.listen(eng, Phase::Confirm, trace.tx.last().unwrap().1 + WINDOW)
    })();

    // A failed adapter return does not rule out staging. Release only once,
    // for our token, and skip it if the bus showed another selector/lease.
    let cleanup = if let Some(last) = trace.tx.last() {
        let phase = if last.0[0] == v2::COMMIT {
            Phase::Confirm
        } else {
            Phase::Upload
        };
        let due = last.2 + gap;
        let drain = trace.listen(eng, phase, due);
        if trace.contested || (b2_gap20 && (drain.is_err() || trace.b2_incomplete_at_write)) {
            drain
        } else {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let release = trace.send(eng, v2::control(v2::RELEASE, GEN), None);
            let tail = if trial != Trial::Selector {
                DIAG_TAIL
            } else {
                TAIL
            };
            let tail = trace.listen(eng, Phase::Tail, Instant::now() + tail);
            release.and(tail).and(drain)
        }
    } else {
        Ok(())
    };
    if let Err(e) = &cleanup {
        eprintln!("cleanup/trace: {e}");
    }
    upload.and(cleanup)?;
    if let Some(before) = trace.diag_before {
        trace.diagnostic_delta(before)?;
    }
    if let Some(before) = trace.b3_before {
        trace.b3_delta(before)?;
    }
    Ok(())
}

#[test]
#[ignore = "receive-only capture on isolated bench and exclusive OpenPort"]
fn live_receive_only_fixed_and_push() -> ProbeResult<()> {
    let port = std::env::var(OPENPORT_PORT_ENV)?;
    let mut eng = AtEngine::new(SerialTransport::open(&port)?);
    let version = eng.identify().ok_or("OpenPort did not identify")?;
    println!("{port} OpenPort {version}; receive only, no CAN transmit requests");
    eng.open_channel(proto::CAN, 500_000, 0).map_err(|e| e.to_string())?;
    let mut filters = Vec::new();
    let result = (|| -> ProbeResult<()> {
        for id in [0x640u32, 0x641, DATA_ID] {
            let filter = [u32::MAX.to_be_bytes(), id.to_be_bytes()].concat();
            filters.push(eng.start_filter(proto::CAN, 1, 0, 4, &filter).map_err(|e| e.to_string())?);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut counts = std::collections::BTreeMap::new();
        let mut push_payloads = std::collections::BTreeMap::new();
        while Instant::now() < deadline {
            eng.pump_rx();
            for r in eng.rx.drain(..).filter(|r| r.proto == proto::CAN && r.rx_status == 0) {
                *counts.entry(r.can_id).or_insert(0u32) += 1;
                if r.can_id == DATA_ID && push_payloads.len() < 64 {
                    *push_payloads.entry(hex_encode(&r.data)).or_insert(0u32) += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for id in [0x640u32, 0x641, DATA_ID] {
            println!("CAN {id:03X}: {} RX frames", counts.get(&id).copied().unwrap_or(0));
        }
        println!("0x643 payload counts: {push_payloads:?}");
        Ok(())
    })();
    for id in filters {
        if let Err(e) = eng.stop_filter(proto::CAN, id) {
            eprintln!("filter teardown: {e}");
        }
    }
    let close = eng.close_channel(proto::CAN);
    result?;
    close.map_err(|e| e.to_string())?;
    Ok(())
}

#[test]
#[ignore = "authorized isolated engine-off bench and exclusive OpenPort only"]
fn live_engine_speed_gen31() -> ProbeResult<()> {
    if std::env::var("RLIVETUNER_SELECTOR_PROBE").as_deref().ok() != Some("isolated-authorized") {
        return Err(
            "refusing hardware: requires RLIVETUNER_SELECTOR_PROBE=isolated-authorized".into(),
        );
    }
    run_live(Trial::Selector, BASELINE)
}

#[test]
#[ignore = "authorized isolated engine-off bench, diagnostic ROM and exclusive OpenPort only"]
fn live_engine_speed_gen31_diagnostic_b1() -> ProbeResult<()> {
    if std::env::var("RLIVETUNER_SELECTOR_DIAGNOSTIC")
        .as_deref()
        .ok()
        != Some("isolated-authorized")
    {
        return Err(
            "refusing hardware: requires RLIVETUNER_SELECTOR_DIAGNOSTIC=isolated-authorized".into(),
        );
    }
    run_live(Trial::Diagnostic, DIAG_BASELINE)
}

#[test]
#[ignore = "separately authorized isolated engine-off bench, confirmed B2, exclusive OpenPort only"]
fn live_engine_speed_gen31_diagnostic_b2_20ms() -> ProbeResult<()> {
    if std::env::var("RLIVETUNER_SELECTOR_DIAGNOSTIC_B2_20MS")
        .as_deref()
        .ok()
        != Some("isolated-authorized")
    {
        return Err("refusing hardware: requires RLIVETUNER_SELECTOR_DIAGNOSTIC_B2_20MS=isolated-authorized".into());
    }
    println!(
        "B2 20 ms ACK-relative comparison; D4…B1 is shared by B1/B2, not B2 image identification"
    );
    run_live(Trial::DiagnosticB2Gap20, DIAG_BASELINE)
}

fn run_live(trial: Trial, baseline: Duration) -> ProbeResult<()> {
    let ports = find_interfaces();
    let [(_, port)] = ports.as_slice() else {
        return Err("exactly one OpenPort must resolve".into());
    };
    let mut eng = AtEngine::new(SerialTransport::open(port)?);
    let version = eng.identify().ok_or("OpenPort did not identify")?;
    println!("{port} OpenPort {version}; no ECU ID request, verify A2TB bench identity physically");
    // No reset, force close, or retry if busy.
    eng.open_channel(proto::CAN, 500_000, 0)
        .map_err(|e| e.to_string())?;
    let mut filters = Vec::new();
    let mut trace = Trace::default();
    let start = Instant::now();
    let result = attach(&mut eng, &mut filters)
        .and_then(|()| attempt_trial(&mut eng, &mut trace, baseline, trial));
    if trace.b2_incomplete_at_write {
        trace.print(start, eng.selector_capture_dropped);
        return Err("incomplete OpenPort AT write; no further AT commands sent".into());
    }
    let mut teardown = Ok(());
    for fid in filters {
        teardown = teardown.and(eng.stop_filter(proto::CAN, fid));
    }
    let closed = eng.close_channel(proto::CAN);
    trace.print(start, eng.selector_capture_dropped);
    if let Err(e) = teardown.as_ref().and(closed.as_ref()) {
        eprintln!("OpenPort teardown: {e}");
    }
    result?;
    teardown.map_err(|e| e.to_string())?;
    closed.map_err(|e| e.to_string().into())
}

#[test]
fn selector_records_keep_rx_and_tx_provenance() {
    let mut eng = AtEngine::new(FakeCable::new());
    eng.selector_capture = true;
    let mut stream = rx_record(5, 0x10, 20, REQUEST_ID, &[]);
    stream.extend(rx_record(5, 0x20, 21, REQUEST_ID, &[0xD6]));
    stream.extend(rx_record(5, 0, 22, DATA_ID, &V1_IDLE));
    stream.extend(rx_record(5, 0, 23, 0x640, &[0; 8]));
    stream.extend(rx_record(6, 0, 24, DATA_ID, &[0; 8]));
    eng.transport_mut().out.extend_from_slice(&stream);
    eng.pump_rx();
    assert_eq!(
        eng.rx
            .iter()
            .map(|r| (r.rx_status, r.timestamp_us, r.can_id))
            .collect::<Vec<_>>(),
        [
            (0x10, 20, REQUEST_ID),
            (0x20, 21, REQUEST_ID),
            (0, 22, DATA_ID)
        ]
    );
    assert!(classify(&eng.rx[0]).is_none());
    assert_eq!(classify(&eng.rx[2]), Some(Kind::V1Idle));
}

#[test]
fn selector_bench_sends_exactly_six_controls_then_own_release() {
    let mut eng = AtEngine::new(FakeCable::new());
    eng.transport_mut().bus_partner = true;
    eng.open_channel(proto::CAN, 500_000, 0).unwrap();
    attach(&mut eng, &mut Vec::new()).unwrap();
    eng.transport_mut()
        .push_record(5, 0, 5, DATA_ID, &v2::CAPABILITY);
    eng.transport_mut().push_record(5, 0, 10, DATA_ID, &V1_IDLE);
    let mut trace = Trace::default();
    attempt_trial(&mut eng, &mut trace, Duration::ZERO, Trial::Selector).unwrap();
    let sent = eng
        .transport_mut()
        .commands
        .iter()
        .filter(|(line, _)| line.starts_with("att"))
        .map(|(line, body)| {
            assert!(line.starts_with("att5 12 0 "), "{line}");
            let body = body.as_deref().unwrap();
            assert_eq!(body[..4], REQUEST_ID.to_be_bytes());
            body[4..].try_into().unwrap()
        })
        .collect::<Vec<[u8; 8]>>();
    assert_eq!(
        sent,
        [
            [0xD6, 31, 0, 0, 0x5F, 0xAB, 0x1B, 0xD5],
            [0xD7, 31, 0, 0, 1, 0, 0, 0],
            [0xD7, 31, 1, 0, 0, 0, 0, 0],
            [0xD7, 31, 2, 0, 0, 0, 0, 0],
            [0xD7, 31, 3, 0, 0, 0, 0, 0],
            [0xD8, 31, 0, 0, 0x42, 0xD3, 0xDA, 0xC4],
            [0xDA, 31, 0, 0, 0x5F, 0xAB, 0x1B, 0xD5],
        ]
    );
    assert!(trace.tx.windows(2).all(|tx| tx[1].1 - tx[0].2 >= GAP));
    // This run deliberately disables local loopback. Adapter command results
    // are not proof of independent on-wire reception.
    assert_eq!(trace.rx.iter().filter(|r| r.2.rx_status == 0x10).count(), 0);
}

#[test]
fn selector_bench_refuses_to_interfere_with_a_competing_selector() {
    let mut eng = AtEngine::new(FakeCable::new());
    eng.selector_capture = true;
    eng.transport_mut()
        .push_record(5, 0, 5, DATA_ID, &v2::CAPABILITY);
    eng.transport_mut()
        .push_record(5, 0, 10, REQUEST_ID, &layout().request(4, 0));
    let mut trace = Trace::default();
    assert!(attempt_trial(&mut eng, &mut trace, Duration::ZERO, Trial::Selector).is_err());
    assert!(trace.contested);
    assert!(trace.tx.is_empty());
}

struct B2Cable {
    cable: FakeCable,
    withhold_commit_ack: bool,
    begin_ack_due: Option<Instant>,
}

impl OpenportTransport for B2Cable {
    fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
        let before = self.cable.commands.len();
        let out_before = self.cable.out.len();
        let n = self.cable.write_bytes(data)?;
        if self.cable.commands.len() > before
            && let Some((_, Some(body))) = self.cable.commands.last()
            && body.len() == 12
            && body[..4] == REQUEST_ID.to_be_bytes()
        {
            match body[4] {
                v2::BEGIN => self.begin_ack_due = Some(Instant::now() + Duration::from_millis(8)),
                v2::COMMIT if self.withhold_commit_ack => self.cable.out.truncate(out_before),
                v2::COMMIT => self.cable.push_record(
                    5,
                    0,
                    30,
                    DATA_ID,
                    &v2::sample(GEN, 0, 0, [1, i16::MIN, i16::MIN]),
                ),
                v2::RELEASE => self.cable.push_record(5, 0, 40, DATA_ID, &DIAG_POST),
                _ => {}
            }
        }
        Ok(n)
    }

    fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
        if self.begin_ack_due.is_some_and(|due| Instant::now() < due) {
            return Ok(Vec::new());
        }
        self.cable.read_avail(max)
    }
}

fn b2_test_engine(withhold_commit_ack: bool) -> AtEngine<B2Cable> {
    let mut eng = AtEngine::new(B2Cable {
        cable: FakeCable::new(),
        withhold_commit_ack,
        begin_ack_due: None,
    });
    eng.transport_mut().cable.bus_partner = true;
    eng.open_channel(proto::CAN, 500_000, 0).unwrap();
    attach(&mut eng, &mut Vec::new()).unwrap();
    for frame in [v2::CAPABILITY, DIAG_PRE] {
        eng.transport_mut()
            .cable
            .push_record(5, 0, 10, DATA_ID, &frame);
    }
    eng
}

#[test]
fn selector_b2_20ms_is_ack_relative_with_the_same_controls() {
    let mut eng = b2_test_engine(false);
    let mut trace = Trace::default();
    let result = attempt_trial(
        &mut eng,
        &mut trace,
        Duration::ZERO,
        Trial::DiagnosticB2Gap20,
    );
    assert_eq!(trace.tx.len(), 7);
    for (step, tx) in trace.tx[..6].iter().enumerate() {
        assert_eq!(tx.0, layout().request(GEN, step as u8));
        assert!(tx.3);
    }
    let first = trace.tx[0].1;
    let commit = trace.tx[5];
    let release = trace.tx[6];
    assert!(trace.tx[0].2 - first >= Duration::from_millis(8));
    assert!(
        trace.tx[..6]
            .windows(2)
            .all(|w| w[1].1 - w[0].2 >= Duration::from_millis(20))
    );
    assert!(commit.2 - first < WINDOW);
    assert_eq!(release.0, v2::control(v2::RELEASE, GEN));
    assert!(release.1 - commit.1 >= WINDOW);
    assert!(release.3);
    assert!(release.2.elapsed() >= DIAG_TAIL);
    assert!(
        trace
            .rx
            .iter()
            .any(|(phase, at, m)| *phase == Phase::Confirm
                && *at < commit.1 + WINDOW
                && matches!(classify(m), Some(Kind::V2Candidate(_))))
    );
    assert_eq!(trace.pages(Phase::Tail).count(), 1);
    result.unwrap();
    let wire = eng
        .transport_mut()
        .cable
        .commands
        .iter()
        .filter(|(c, _)| c.starts_with("att"))
        .collect::<Vec<_>>();
    assert_eq!(wire.len(), trace.tx.len());
    for ((cmd, payload), (frame, _, _, _)) in wire.into_iter().zip(&trace.tx) {
        assert!(cmd.starts_with("att5 12 0 "), "{cmd}");
        let payload = payload.as_deref().unwrap();
        assert_eq!(payload[..4], REQUEST_ID.to_be_bytes());
        assert_eq!(&payload[4..], frame);
    }
    println!(
        "offline ACK→TX gaps us={:?}; BEGIN start→COMMIT ACK us={}",
        trace.tx[..6]
            .windows(2)
            .map(|w| (w[1].1 - w[0].2).as_micros())
            .collect::<Vec<_>>(),
        (commit.2 - first).as_micros()
    );
}

#[test]
fn selector_b2_20ms_upload_deadline_includes_the_commit_reply() {
    let mut eng = b2_test_engine(true);
    let mut trace = Trace::default();
    let err = attempt_trial(
        &mut eng,
        &mut trace,
        Duration::ZERO,
        Trial::DiagnosticB2Gap20,
    )
    .unwrap_err();
    let first = trace.tx[0].1;
    let commit = trace.tx[5];
    assert_eq!(commit.0[0], v2::COMMIT);
    assert!(!commit.3);
    // Allow scheduler wake-up jitter, but not a new full ATT timeout.
    assert!(commit.2 - first < WINDOW + Duration::from_millis(25));
    assert!(err.to_string().contains("150 ms upload limit"), "{err}");
    assert_eq!(trace.tx.len(), 7);
    assert_eq!(trace.tx[6].0, v2::control(v2::RELEASE, GEN));
    println!(
        "offline withheld COMMIT ACK: stopped at {} us from BEGIN; one RELEASE",
        (commit.2 - first).as_micros()
    );
}

#[test]
fn selector_b2_20ms_expired_deadline_never_writes_an_att() {
    let mut eng = b2_test_engine(false);
    let mut incomplete = false;
    let err = b2_upload_transmit(&mut eng, &[0; 12], Instant::now(), &mut incomplete).unwrap_err();
    assert!(err.to_string().contains("150 ms upload limit"));
    assert!(!incomplete);
    assert!(
        eng.transport_mut()
            .cable
            .commands
            .iter()
            .all(|(c, _)| !c.starts_with("att"))
    );
}

#[test]
fn selector_b2_20ms_local_copy_must_be_exact_unique_and_immediate() {
    let sent = Instant::now();
    let ack = sent + Duration::from_millis(8);
    let mut trace = Trace::default();
    let frame = layout().request(GEN, 0);
    trace.tx.push((frame, sent, ack, true));
    let mut m = diag_record(&frame);
    m.can_id = REQUEST_ID;
    assert!(trace.is_local_selector_copy(&m, ack));
    assert!(!trace.is_local_selector_copy(&m, sent));
    assert!(!trace.is_local_selector_copy(&m, ack + Duration::from_millis(3)));
    m.data[7] ^= 1;
    assert!(!trace.is_local_selector_copy(&m, ack));
    m.data[7] ^= 1;
    m.rx_status = 0x20;
    assert!(!trace.is_local_selector_copy(&m, ack));
    m.rx_status = 0;
    trace.tx[0].3 = false;
    assert!(!trace.is_local_selector_copy(&m, ack));
    trace.tx[0].3 = true;
    trace
        .rx
        .push((Phase::Upload, ack, diag_record(&v2::CAPABILITY)));
    assert!(trace.is_local_selector_copy(&m, ack));
    let mut first_copy = diag_record(&frame);
    first_copy.can_id = REQUEST_ID;
    trace.rx.push((Phase::Upload, ack, first_copy));
    assert!(!trace.is_local_selector_copy(&m, ack));
}

const DIAG_PRE: [u8; 8] = [0xD4, 0x10, 0, 0, 0, 0, 0xB1, 0];
const DIAG_POST: [u8; 8] = [0xD4, 0x17, 0xE4, 0x28, 0xDA, 0x5F, 0xB1, 0x50];

fn diag_record(data: &[u8]) -> OpenportMsg {
    OpenportMsg {
        proto: proto::CAN,
        rx_status: 0,
        timestamp_us: 0,
        can_id: DATA_ID,
        data: data.to_vec(),
    }
}

#[test]
fn selector_diagnostic_decodes_only_exact_normal_rx_pages() {
    let mut m = diag_record(&DIAG_POST);
    let page = diag_page(&m).expect("exact diagnostic marker");
    assert_eq!(
        (
            page.setup,
            page.rx,
            page.accepted,
            page.id,
            page.dlc,
            page.op,
            page.stage,
            page.flags
        ),
        (1, 7, true, 0x642, 8, 0xDA, 0x5F, 0x50)
    );
    assert!(!precommit_sample(&m));
    assert!(precommit_sample(&diag_record(&v2::sample(
        GEN, 0, 0, [0; 3]
    ))));
    m.rx_status = 0x20;
    assert!(diag_page(&m).is_none());
    m.rx_status = 0;
    m.can_id = REQUEST_ID;
    assert!(diag_page(&m).is_none());
    m.can_id = DATA_ID;
    m.proto = proto::ISO15765;
    assert!(diag_page(&m).is_none());
    m.proto = proto::CAN;
    m.data[6] = 0xB0;
    assert!(diag_page(&m).is_none());
    m.data = DIAG_POST[..7].to_vec();
    assert!(diag_page(&m).is_none());
}

#[test]
fn selector_diagnostic_gate_rejects_missing_dirty_or_mismatched_baseline_before_tx() {
    let mut wrong_catalog = v2::CAPABILITY;
    wrong_catalog[7] ^= 1;
    let mut dirty_flags = DIAG_PRE;
    dirty_flags[7] = 8;
    let mut saturated = DIAG_PRE;
    saturated[1] = 0xF0;
    for frames in [
        vec![v2::CAPABILITY],
        vec![DIAG_PRE],
        vec![wrong_catalog, DIAG_PRE],
        vec![v2::CAPABILITY, DIAG_POST, DIAG_PRE],
        vec![v2::CAPABILITY, DIAG_PRE, dirty_flags],
        vec![v2::CAPABILITY, saturated],
    ] {
        for trial in [Trial::Diagnostic, Trial::DiagnosticB2Gap20] {
            let mut eng = AtEngine::new(FakeCable::new());
            eng.selector_capture = true;
            for f in &frames {
                eng.transport_mut().push_record(5, 0, 5, DATA_ID, f);
            }
            let mut trace = Trace::default();
            assert!(attempt_trial(&mut eng, &mut trace, Duration::ZERO, trial).is_err());
            assert!(trace.tx.is_empty());
            assert!(!trace.contested);
            assert!(
                eng.transport_mut()
                    .commands
                    .iter()
                    .all(|(c, _)| !c.starts_with("att"))
            );
        }
    }
}

#[test]
fn selector_b2_20ms_refuses_b3_even_if_a_b1_page_was_seen() {
    let mut eng = b2_test_engine(false);
    eng.transport_mut()
        .cable
        .push_record(5, 0, 15, DATA_ID, &[0xd5, 0xb3, 0x10, 0, 0, 0, 0, 0]);
    let mut trace = Trace::default();
    assert!(
        attempt_trial(
            &mut eng,
            &mut trace,
            Duration::ZERO,
            Trial::DiagnosticB2Gap20
        )
        .is_err()
    );
    assert!(trace.tx.is_empty());
    assert!(
        eng.transport_mut()
            .cable
            .commands
            .iter()
            .all(|(c, _)| !c.starts_with("att"))
    );
}

#[test]
fn selector_diagnostic_reports_only_tail_delta_and_rejects_missing_tail() {
    let now = Instant::now();
    let mut trace = Trace::default();
    trace
        .rx
        .push((Phase::Baseline, now, diag_record(&v2::CAPABILITY)));
    trace
        .rx
        .push((Phase::Baseline, now, diag_record(&DIAG_PRE)));
    trace
        .rx
        .push((Phase::Confirm, now, diag_record(&DIAG_POST)));
    let pre = trace.diagnostic_baseline().unwrap();
    assert!(trace.diagnostic_delta(pre).is_err());
    trace.rx.push((
        Phase::Tail,
        now + Duration::from_millis(250),
        diag_record(&DIAG_POST),
    ));
    assert_eq!(
        trace.diagnostic_delta(pre).unwrap(),
        "DIAG_DELTA setup=+0 rx=+7 stage_added=5F flags_added=50 post_gate_accepted=true post_id=642 post_dlc=8 post_opcode=DA"
    );
    let mut saturated = DIAG_POST;
    saturated[1] = 0x1F;
    trace.rx.push((Phase::Tail, now, diag_record(&saturated)));
    assert!(trace.diagnostic_delta(pre).unwrap().contains("rx=>=15"));
    saturated[1] = 0x0F;
    trace.rx.push((Phase::Tail, now, diag_record(&saturated)));
    assert!(trace.diagnostic_delta(pre).is_err());
}

#[test]
fn selector_diagnostic_keeps_listening_for_a_late_post_release_page() {
    struct LatePageCable {
        cable: FakeCable,
        due: Option<Instant>,
        sent: bool,
    }
    impl OpenportTransport for LatePageCable {
        fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
            let n = self.cable.write_bytes(data)?;
            if data.len() == 12
                && data[..4] == REQUEST_ID.to_be_bytes()
                && data[4..] == v2::control(v2::RELEASE, GEN)
            {
                self.due = Some(Instant::now() + Duration::from_millis(650));
            }
            Ok(n)
        }
        fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
            if !self.sent && self.due.is_some_and(|due| Instant::now() >= due) {
                self.cable.push_record(5, 0, 650_000, DATA_ID, &DIAG_POST);
                self.sent = true;
            }
            self.cable.read_avail(max)
        }
    }
    let mut eng = AtEngine::new(LatePageCable {
        cable: FakeCable::new(),
        due: None,
        sent: false,
    });
    eng.transport_mut().cable.bus_partner = true;
    eng.open_channel(proto::CAN, 500_000, 0).unwrap();
    attach(&mut eng, &mut Vec::new()).unwrap();
    eng.transport_mut()
        .cable
        .push_record(5, 0, 10, DATA_ID, &v2::CAPABILITY);
    eng.transport_mut()
        .cable
        .push_record(5, 0, 20, DATA_ID, &DIAG_PRE);
    let mut trace = Trace::default();
    let start = Instant::now();
    attempt_trial(&mut eng, &mut trace, Duration::ZERO, Trial::Diagnostic).unwrap();
    assert!(Instant::now() >= trace.tx.last().unwrap().2 + Duration::from_secs(3));
    assert_eq!(trace.tx.len(), 7);
    assert_eq!(trace.tx.last().unwrap().0[0], v2::RELEASE);
    assert_eq!(
        trace.pages(Phase::Tail).collect::<Vec<_>>(),
        [diag_page(&diag_record(&DIAG_POST)).unwrap()]
    );
    trace.print(start, eng.selector_capture_dropped);
}
