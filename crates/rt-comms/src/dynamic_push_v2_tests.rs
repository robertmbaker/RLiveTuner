use super::*;
use crate::worker::{read_log_csv, write_csv};
use rt_core::defs::builtin_param_set;

#[test]
fn v1_idle_and_sample_do_not_supply_v2_candidate_timing_or_generation_rejects() {
    use rt_core::dynamic_push as v1;
    let mut tr = Translator::new(builtin_param_set());
    let now = Instant::now();
    let mut push = DynamicPushV2::default();
    push.receive(&wire::CAPABILITY, false, now, &tr);
    push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
    push.lease = Some(Lease {
        token: 31,
        next_step: 6,
        tx: now,
        commit_sent: Some(now),
    });
    push.status.diagnostics.latest_attempt = Some(DynamicPushV2Attempt {
        generation: 31,
        ..Default::default()
    });
    let sample = [v1::DATA, 7, 1, 9, 0xC4, 0, 0, 0];
    let mut malformed = v1::CAPABILITY;
    malformed[7] ^= 1;
    for frame in [v1::CAPABILITY, sample, malformed] {
        assert!(
            push.receive(&frame, true, now + Duration::from_millis(36), &tr)
                .is_none()
        );
    }
    let attempt = push.status.diagnostics.latest_attempt.as_ref().unwrap();
    assert_eq!(attempt.first_candidate_after_commit_ms, None);
    assert_eq!(attempt.first_candidate, None);
    assert_eq!(attempt.v1_idle_beacons_while_confirming, 1);
    assert_eq!(attempt.v1_sample_shapes_while_confirming, 1);
    assert_eq!(attempt.v2_candidates_while_confirming, 0);
    assert_eq!(attempt.rejects.get("outside_v2_index"), Some(&1));
    assert!(!attempt.rejects.contains_key("generation"));
    assert_eq!(push.status.diagnostics.v1_idle_beacons, 1);
    assert_eq!(push.status.diagnostics.v1_sample_shapes, 1);
    assert_eq!(push.status.diagnostics.unclassified_643, 1);
    assert!(push.status.capable);
    assert_eq!(push.status.frames, 0);
}

#[test]
fn beacon_sets_the_100_hz_limit_and_a_new_limit_drops_the_layout() {
    let mut tr = Translator::new(builtin_param_set());
    let now = Instant::now();
    let mut push = DynamicPushV2::default();
    let wide = wire::CatalogId::default().wide_capability();
    push.receive(&wide, false, now, &tr);
    assert!(push.status.capable);
    assert_eq!(push.status.max_fast, 18);
    push.configure(vec![("RPM".into(), 100), ("CLT".into(), 20)], &mut tr)
        .unwrap();
    // 20 Hz frames follow the six 100 Hz ones.
    assert_eq!(push.layout.fragment_ids(4), None);
    assert!(push.layout.fragment_ids(6).is_some());
    push.receive(&wide, false, now, &tr);
    assert!(push.selected());

    push.receive(&wire::CAPABILITY, false, now, &tr);
    assert!(push.status.capable);
    assert_eq!(push.status.max_fast, 12);
    assert!(!push.selected());
}

#[test]
fn first_valid_sample_confirms_only_before_commit_deadline() {
    let mut tr = Translator::new(builtin_param_set());
    let commit = Instant::now();
    let sample = wire::sample(2, 1, 0, [100, i16::MIN, i16::MIN]);
    let deadline = commit + Duration::from_millis(150);
    for (drain, confirmed) in [
        (deadline - Duration::from_nanos(1), true),
        (deadline, false),
    ] {
        let mut push = DynamicPushV2::default();
        push.receive(&wire::CAPABILITY, false, commit, &tr);
        push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
        push.lease = Some(Lease {
            token: 2,
            next_step: 6,
            tx: commit,
            commit_sent: Some(commit),
        });
        // Same valid bytes, independent attempts on each side of the deadline.
        assert_eq!(push.receive(&sample, true, drain, &tr).is_some(), confirmed);
        assert_eq!(push.status.frames, u64::from(confirmed));
    }
}

#[test]
fn receive_diagnostics_distinguish_idle_and_decoder_rejections() {
    let mut tr = Translator::new(builtin_param_set());
    let now = Instant::now();
    let mut push = DynamicPushV2::default();
    let mut wrong_catalog = wire::CAPABILITY;
    wrong_catalog[7] ^= 1;
    push.receive(&wrong_catalog, false, now, &tr);
    push.receive(&wire::CAPABILITY, false, now, &tr);
    push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
    push.lease = Some(Lease {
        token: 2,
        next_step: 6,
        tx: now,
        commit_sent: Some(now),
    });
    push.status.diagnostics.latest_attempt = Some(DynamicPushV2Attempt {
        generation: 2,
        ..Default::default()
    });
    push.receive(&wire::CAPABILITY, true, now, &tr);
    let valid = wire::sample(2, 1, 0, [100, i16::MIN, i16::MIN]);
    let rejects: [(&str, &[u8]); 4] = [
        ("length", &valid[..7]),
        (
            "generation",
            &wire::sample(3, 1, 0, [100, i16::MIN, i16::MIN]),
        ),
        (
            "fragment",
            &wire::sample(2, 1, 1, [100, i16::MIN, i16::MIN]),
        ),
        ("padding", &wire::sample(2, 1, 0, [100, 0, i16::MIN])),
    ];
    for (_, frame) in rejects {
        assert!(push.receive(frame, true, now, &tr).is_none());
    }
    assert_eq!(push.status.frames, 0);
    assert!(push.receive(&valid, true, now, &tr).is_some());
    assert!(push.receive(&valid, true, now, &tr).is_none());
    let backwards = wire::sample(2, 0, 0, [100, i16::MIN, i16::MIN]);
    assert!(push.receive(&backwards, true, now, &tr).is_none());
    let diag = &push.status.diagnostics;
    assert_eq!(diag.matching_capabilities, 2);
    assert_eq!(diag.mismatched_capabilities, 1);
    assert_eq!(diag.raw_643, 10);
    let attempt = diag.latest_attempt.as_ref().unwrap();
    assert_eq!(attempt.idle_beacons_while_confirming, 1);
    assert_eq!(attempt.v2_candidates_while_confirming, 4);
    let wrong = DynamicPushV2Candidate {
        expected_generation: 2,
        received: wire::SampleMetadata {
            generation: 3,
            fragment_index: 0,
            sequence: 1,
        },
    };
    assert_eq!(attempt.first_candidate, Some(wrong));
    assert_eq!(attempt.first_generation_mismatch, Some(wrong));
    assert_eq!(attempt.first_candidate_after_commit_ms, Some(0));
    assert_eq!(attempt.rejects.len(), 6);
    for reason in rejects
        .map(|(reason, _)| reason)
        .into_iter()
        .chain(["duplicate", "sequence"])
    {
        assert_eq!(attempt.rejects.get(reason), Some(&1));
    }
}

mod a8_transmit_timeout {
    use super::*;
    use crate::ecusim::EcuSim;
    use crate::mockphy::MockCanPhy;
    use crate::openport::{AtError, CableError};
    use crate::phy::{CanFrame, Framing, Phy};
    use crate::worker::{WorkerCommand, WorkerHandle, spawn_worker};
    use rt_core::ssm::{SERVICE_IDENTIFY, SERVICE_READ_ADDRESSES};
    use std::sync::{Arc, Mutex};
    use std::thread;

    // Push already supplies Engine Speed, so only the status bytes are polled.
    const DETAIL: &str = "A8 transmit (3 addresses): OpenPort error 9 (ERR_TIMEOUT)";
    const STATUS_POLL: [u8; 11] = [
        SERVICE_READ_ADDRESSES,
        0,
        0,
        0,
        0x64,
        0,
        0,
        0x9f,
        0,
        0,
        0xa0,
    ];
    const ENGINE_SPEED_POLL: [u8; 17] = [
        SERVICE_READ_ADDRESSES,
        0,
        0,
        0,
        0x0e,
        0,
        0,
        0x0f,
        0,
        0,
        0x64,
        0,
        0,
        0x9f,
        0,
        0,
        0xa0,
    ];

    #[derive(Default)]
    struct Trace {
        identifies_after_failures: Vec<u32>,
        failures: u32,
        successful_polls: u32,
        began_upload: bool,
        stall_started: bool,
        candidate_drained: bool,
        traffic: Vec<(u8, u8, Instant)>,
    }

    struct TimeoutPhy {
        mock: MockCanPhy,
        trace: Arc<Mutex<Trace>>,
        remaining: u32,
        stall_after_commit: bool,
        drop_first_commit: bool,
        queued: Option<(Instant, CanFrame)>,
    }

    impl Phy for TimeoutPhy {
        fn initialize(&mut self) -> Result<()> {
            self.mock.initialize()
        }
        fn terminate(&mut self) {
            self.mock.terminate()
        }
        fn framing(&self) -> Framing {
            self.mock.framing()
        }
        fn clear_buffers(&mut self) {
            self.mock.clear_buffers()
        }
        fn read(&mut self, n: usize, ms: u32) -> Vec<CanFrame> {
            self.mock.read(n, ms)
        }
        fn enable_broadcast(&mut self, ids: &[u32]) -> Result<bool> {
            self.mock.enable_broadcast(ids)
        }
        fn take_raw(&mut self) -> Vec<CanFrame> {
            if let Some((due, _)) = &self.queued {
                // The ECU's first sample arrives independently of host A8.
                // If A8 blocks, the adapter holds it until the worker drains it.
                if Instant::now() < *due {
                    return Vec::new();
                }
                self.trace.lock().unwrap().candidate_drained = true;
                return vec![self.queued.take().unwrap().1];
            }
            self.mock.take_raw()
        }
        fn send_push_v2(&mut self, frame: [u8; 8]) -> Result<()> {
            self.trace
                .lock()
                .unwrap()
                .traffic
                .push((frame[0], frame[1], Instant::now()));
            if frame[0] == wire::BEGIN {
                self.trace.lock().unwrap().began_upload = true;
            }
            if frame[0] == wire::COMMIT && frame[1] == 0 && self.drop_first_commit {
                // Adapter ACKs even though the ECU never consumes this COMMIT.
                return Ok(());
            }
            if frame[0] == wire::COMMIT && self.stall_after_commit {
                self.queued = Some((
                    Instant::now() + Duration::from_millis(15),
                    CanFrame {
                        id: rt_core::dynamic_push::DATA_ID,
                        data: wire::sample(frame[1], 1, 0, [100, i16::MIN, i16::MIN]).to_vec(),
                    },
                ));
            }
            self.mock.send_push_v2(frame)
        }
        fn write(&mut self, id: u32, bytes: &[u8], ms: u32) -> Result<()> {
            let mut trace = self.trace.lock().unwrap();
            if bytes.first() == Some(&SERVICE_IDENTIFY) {
                let failures = trace.failures;
                trace.identifies_after_failures.push(failures);
            } else if bytes == ENGINE_SPEED_POLL || bytes == STATUS_POLL {
                trace
                    .traffic
                    .push((SERVICE_READ_ADDRESSES, 0, Instant::now()));
                if self.stall_after_commit && self.queued.is_some() {
                    trace.stall_started = true;
                    drop(trace);
                    self.stall_after_commit = false;
                    thread::sleep(MAX_SEQUENCE_GAP);
                    return Err(AtError::Cable(CableError { code: 9 }).into());
                }
                if self.remaining != 0 {
                    assert!(
                        trace.began_upload,
                        "inject the timeout after BEGIN, not during connect"
                    );
                    self.remaining -= 1;
                    trace.failures += 1;
                    return Err(AtError::Cable(CableError { code: 9 }).into());
                }
                trace.successful_polls += 1;
            }
            drop(trace);
            self.mock.write(id, bytes, ms)
        }
    }

    fn wait(worker: &WorkerHandle, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "worker did not reach expected state: {:?}",
                worker.status.load()
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn start_staged(
        failures: u32,
        stall_after_commit: bool,
        drop_first_commit: bool,
    ) -> (WorkerHandle, Arc<Mutex<Trace>>, usize) {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut set = builtin_param_set();
        let rpm = set.params.iter().position(|p| p.def.name == "RPM").unwrap();
        set.params[rpm].def.name = "Engine Speed".into();
        set.dtcs.clear();
        set.switches = [0x64, 0x9f, 0xa0]
            .into_iter()
            .map(|address| {
                (
                    rt_core::params::SwitchDef {
                        name: format!("Fixture status {address:#x}"),
                        address,
                        bit: 0,
                    },
                    true,
                )
            })
            .collect();
        let worker = spawn_worker(
            None,
            Translator::new(set),
            "",
            10,
            None,
            None,
            Default::default(),
        );
        worker
            .send(WorkerCommand::Connect {
                phy: Box::new(TimeoutPhy {
                    mock: MockCanPhy::new(EcuSim::new()),
                    trace: trace.clone(),
                    remaining: failures,
                    stall_after_commit,
                    drop_first_commit,
                    queued: None,
                }),
                label: "mock-openport-timeout".into(),
            })
            .unwrap();
        wait(&worker, || worker.status.load().dynamic_push_v2.capable);
        let (reply, rx) = std::sync::mpsc::channel();
        worker
            .send(WorkerCommand::ConfigureDynamicPushV2 {
                channels: vec![("Engine Speed".into(), 100)],
                deadline: Instant::now() + Duration::from_secs(5),
                reply,
            })
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        worker.send(WorkerCommand::Start).unwrap();
        (worker, trace, rpm)
    }

    #[test]
    fn a8_adapter_timeout_keeps_staged_engine_speed_through_activation() {
        let (worker, trace, rpm) = start_staged(1, false, false);
        wait(&worker, || worker.status.load().last_poll_error.is_some());
        let status = worker.status.load_full();
        assert_eq!(status.last_poll_error.as_deref(), Some(DETAIL));
        assert_eq!((status.poll_timeouts, status.write_errors), (1, 0));
        assert!(status.connected);
        assert_eq!(
            status.dynamic_push_v2.selected,
            [("Engine Speed".into(), 100)]
        );
        wait(&worker, || {
            let status = worker.status.load();
            status.dynamic_push_v2.active
                && !status.dynamic_push_v2.fresh.is_empty()
                && trace.lock().unwrap().successful_polls > 0
        });
        assert!(worker.latest.load().values[rpm].is_finite());
        assert_eq!(trace.lock().unwrap().identifies_after_failures, [0]);
    }

    #[test]
    fn a8_adapter_timeout_streak_reidentifies_after_five_failures() {
        let (worker, trace, rpm) = start_staged(5, false, false);
        wait(&worker, || {
            trace.lock().unwrap().identifies_after_failures.len() >= 2
        });
        // Check the wire trace, not a sampled UI status, for the recovery boundary.
        let identifies = trace.lock().unwrap().identifies_after_failures.clone();
        assert_eq!(identifies, [0, 5]);
        wait(&worker, || {
            worker.status.load().connected
                && worker.latest.load().values[rpm].is_finite()
                && trace.lock().unwrap().successful_polls > 0
        });
        let status = worker.status.load_full();
        assert_eq!((status.poll_timeouts, status.write_errors), (5, 0));
        assert_eq!(status.last_poll_error.as_deref(), Some(DETAIL));
        assert!(status.dynamic_push_v2.selected.is_empty());
        assert!(!status.dynamic_push_v2.active);
    }

    #[test]
    fn post_commit_candidate_confirms_before_stalling_a8_can_run() {
        let (worker, trace, _) = start_staged(0, true, false);
        wait(&worker, || {
            let trace = trace.lock().unwrap();
            trace.stall_started || trace.candidate_drained
        });
        assert!(
            !trace.lock().unwrap().stall_started,
            "A8 blocked while waiting for valid COMMIT data"
        );
        wait(&worker, || {
            worker.status.load().dynamic_push_v2.active
                && trace.lock().unwrap().successful_polls > 0
        });
        let status = worker.status.load_full();
        assert!(status.connected);
        assert!(status.last_poll_error.is_none());
        let diag = &status.dynamic_push_v2.diagnostics;
        assert!(diag.last_confirmation_timeout.is_none());
        let attempt = diag.latest_attempt.as_ref().unwrap();
        assert_eq!(attempt.generation, 0);
        assert_eq!(attempt.upload_adapter_acks, 6);
        assert!(attempt.first_candidate_after_commit_ms.unwrap() < 150);
    }

    #[test]
    fn silent_commit_resumes_a8_before_the_next_generation() {
        let (worker, trace, _) = start_staged(0, false, true);
        wait(&worker, || worker.status.load().dynamic_push_v2.active);
        let trace = trace.lock().unwrap();
        let traffic = &trace.traffic;
        let commit = traffic
            .iter()
            .position(|&(op, token, _)| (op, token) == (wire::COMMIT, 0))
            .unwrap();
        let release = traffic
            .iter()
            .position(|&(op, token, _)| (op, token) == (wire::RELEASE, 0))
            .unwrap();
        let retry = traffic
            .iter()
            .position(|&(op, token, _)| (op, token) == (wire::BEGIN, 1))
            .unwrap();
        assert_eq!(traffic[0].0, wire::BEGIN);
        assert!(
            traffic[..release]
                .iter()
                .all(|&(op, _, _)| matches!(op, wire::BEGIN | wire::CHUNK | wire::COMMIT))
        );
        assert!(traffic[release].2 - traffic[commit].2 >= Duration::from_millis(149));
        assert_eq!(traffic[release + 1].0, SERVICE_READ_ADDRESSES);
        assert!(release + 1 < retry);
        let status = worker.status.load();
        let timeout = status
            .dynamic_push_v2
            .diagnostics
            .last_confirmation_timeout
            .as_ref()
            .unwrap();
        assert_eq!((timeout.generation, timeout.upload_adapter_acks), (0, 6));
        assert!(timeout.first_candidate_after_commit_ms.is_none());
    }

    #[test]
    fn unanswered_attempts_wait_longer_each_time_until_restarted() {
        let (mut push, mut client, _) = begin_upload();
        let fail = |push: &mut DynamicPushV2, client: &mut SsmCan| {
            let late = push.upload_started.unwrap().max(Instant::now()) + UPLOAD_TIMEOUT;
            push.drive(client, true, late);
            let wait = push.next_attempt.unwrap() - late;
            push.drive(client, true, push.next_attempt.unwrap());
            wait
        };
        let waits: Vec<_> = (0..8).map(|_| fail(&mut push, &mut client)).collect();
        let secs: Vec<_> = waits.iter().map(Duration::as_secs_f64).collect();
        assert_eq!(secs, [0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0]);
        assert!(!push.streaming());
        push.invalidate(); // Stop, or a new selection
        push.drive(&mut client, true, Instant::now()); // releases the old attempt
        push.drive(&mut client, true, push.next_attempt.unwrap());
        assert_eq!(fail(&mut push, &mut client), RENEW);
    }

    #[test]
    fn stalled_upload_releases_instead_of_sending_another_chunk() {
        let (mut push, mut client, trace) = begin_upload();
        assert!(push.negotiating());
        push.drive(
            &mut client,
            true,
            push.upload_started.unwrap() + Duration::from_millis(150),
        );
        let trace = trace.lock().unwrap();
        assert_eq!(
            trace.traffic.iter().map(|t| t.0).collect::<Vec<_>>(),
            [wire::BEGIN, wire::RELEASE]
        );
        assert!(!push.negotiating());
    }

    #[test]
    fn stopping_is_not_reported_as_a_missing_confirmation() {
        for (stop, steps) in [(true, 5), (true, 2), (false, 5)] {
            let (mut push, mut client, trace) = begin_upload();
            for _ in 0..steps {
                let due = push.lease.unwrap().tx + Duration::from_millis(10);
                push.drive(&mut client, true, due);
            }
            if stop {
                push.invalidate();
            }
            let later = Instant::now() + Duration::from_secs(5);
            push.drive(&mut client, !stop, later);
            assert_eq!(
                trace.lock().unwrap().traffic.last().unwrap().0,
                wire::RELEASE
            );
            assert!(push.lease.is_none());
            // still an error while logging
            assert_eq!(push.status.error.is_none(), stop, "{:?}", push.status.error);
        }
    }

    #[test]
    fn every_upload_step_waits_ten_ms_from_adapter_ack() {
        let (mut push, mut client, trace) = begin_upload();
        for step in 1..=5 {
            let due = push.lease.unwrap().tx + Duration::from_millis(10);
            push.drive(&mut client, true, due - Duration::from_nanos(1));
            assert_eq!(trace.lock().unwrap().traffic.len(), step);
            push.drive(&mut client, true, due);
            assert_eq!(trace.lock().unwrap().traffic.len(), step + 1);
        }
        assert_eq!(
            push.status
                .diagnostics
                .latest_attempt
                .unwrap()
                .upload_adapter_acks,
            6
        );
    }

    fn begin_upload() -> (DynamicPushV2, SsmCan, Arc<Mutex<Trace>>) {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut client = SsmCan::new(
            Box::new(TimeoutPhy {
                mock: MockCanPhy::new(EcuSim::new()),
                trace: trace.clone(),
                remaining: 0,
                stall_after_commit: false,
                drop_first_commit: false,
                queued: None,
            }),
            crate::ssm_can::Endpoint::Ecu,
        );
        let mut tr = Translator::new(builtin_param_set());
        let mut push = DynamicPushV2::default();
        push.receive(&wire::CAPABILITY, false, Instant::now(), &tr);
        push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
        assert!(!push.negotiating());
        push.drive(&mut client, true, Instant::now());
        (push, client, trace)
    }
}

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn engine_speed_only_uses_its_two_a8_bytes_plus_status_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let mut tr = Translator::new(defs.param_set_for_ecu("52125A5007", &builtin_param_set()));
    assert_eq!(tr.set.total_enabled(), 0);
    let before = tr.request_addrs().to_vec();
    let mut push = DynamicPushV2::default();
    push.receive(&wire::CAPABILITY, false, Instant::now(), &tr);
    push.configure(vec![("Engine Speed".into(), 100)], &mut tr)
        .unwrap();
    let mut expected = before.clone();
    expected.extend([0x0e, 0x0f]);
    expected.sort_unstable();
    expected.dedup();
    assert_eq!(tr.request_addrs(), expected);
    eprintln!(
        "{} params, {} v2 eligible; A8 status={before:02x?}, Engine Speed plan={expected:02x?}",
        tr.set.params.len(),
        push.status.available.len()
    );
}

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn sixty_matched_columns_hold_only_their_own_freshness_and_record_sparse_rows_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let mut set = defs.param_set_for_ecu("52125A5007", &builtin_param_set());
    set.params.reverse(); // Actual XML column order is not catalog ID order.
    let all: Vec<_> = set
        .params
        .iter()
        .map(|p| wire::binding_for(wire::CatalogId::A2Tb000n, &p.def))
        .collect();
    let channels: Vec<_> = set
        .params
        .iter()
        .zip(&all)
        .filter_map(|(p, b)| b.map(|b| (p.def.name.clone(), if b.id <= 12 { 100 } else { 20 })))
        .collect();
    assert_eq!(channels.len(), 60);
    let basic = set.names();
    let mut tr = Translator::new(set);
    let start = Instant::now();
    let mut state = DynamicPushV2::default();
    let fast = (1u64 << 12) - 1;
    assert!(
        state
            .receive(&wire::CAPABILITY, false, start, &tr)
            .is_none()
    );
    assert_eq!(state.status.available.len(), 60);
    state.configure(channels, &mut tr).unwrap();
    assert_eq!(
        state.layout,
        Layout::new(fast, ((1u64 << 60) - 1) ^ fast).unwrap()
    );
    assert_eq!(tr.set.names(), basic);
    let names = basic;
    state.lease = Some(Lease {
        token: 2,
        next_step: 6,
        tx: start,
        commit_sent: Some(start),
    });
    let (tx, rx) = crossbeam_channel::unbounded();
    for index in (0..20).filter(|&i| i != 18) {
        let ids = state.layout.fragment_ids(index).unwrap();
        let sample = wire::sample(2, 1, index, ids.map(i16::from));
        let t = start + Duration::from_millis(u64::from(index));
        let v = state.receive(&sample, true, t, &tr).unwrap();
        assert!(state.receive(&sample, true, t, &tr).is_none());
        assert!(
            state
                .receive(&wire::sample(1, 1, index, [1, 2, 3]), true, t, &tr)
                .is_none()
        );
        tx.send(sparse_row(v, i64::from(index) * 1000, names.len()).unwrap())
            .unwrap();
    }
    assert_eq!(
        state.fresh(&tr, start + Duration::from_millis(20)).len(),
        57
    );
    assert!(
        state
            .receive(
                &wire::sample(2, 1, 18, [55, 56, 57]),
                true,
                start + Duration::from_millis(21),
                &tr
            )
            .is_some()
    );
    state.update_status(&tr, start + Duration::from_millis(22));
    assert_eq!(state.status.fresh.len(), 60);
    // Fast observations continue while the slow group goes missing. An explicit
    // unavailable signal clears only that channel without shifting its neighbors.
    for (seq, ms) in [(2, 110), (12, 210), (17, 260)] {
        assert!(
            state
                .receive(
                    &wire::sample(2, seq, 0, [i16::MIN, 2, 3]),
                    true,
                    start + Duration::from_millis(ms),
                    &tr
                )
                .is_some()
        );
    }
    let fresh = state.fresh(&tr, start + Duration::from_millis(272));
    let expected: Vec<_> = (2..=3)
        .map(|id| {
            let (i, b) = state.cols[id - 1].unwrap();
            (i, b.decode(id as i16))
        })
        .collect();
    assert_eq!(fresh, expected);
    let stale = wire::sample(2, 2, 19, [58, 59, 60]);
    assert!(
        state
            .receive(&stale, true, start + Duration::from_millis(411), &tr)
            .is_none()
    );
    assert!(
        state.release
            && state
                .fresh(&tr, start + Duration::from_millis(411))
                .is_empty()
    );
    state.next_token = 3;
    state.reset_after_link_loss();
    assert_eq!(state.next_token, 3);
    assert!(!state.selected() && !state.status.capable && state.lease.is_none());
    drop(tx);
    let path = std::env::temp_dir().join(format!("push-v2-60-{}.csv", std::process::id()));
    assert_eq!(write_csv(rx, &names, &path).unwrap(), 19);
    let log = read_log_csv(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(log.names, names);
    for (col, values) in log.columns.iter().enumerate() {
        let got: Vec<_> = values.iter().copied().filter(|v| v.is_finite()).collect();
        match all[col] {
            Some(b) if !(55..=57).contains(&b.id) => {
                assert_eq!(got.len(), 1, "{}", names[col]);
                assert!(
                    (got[0] - b.decode(i16::from(b.id))).abs() < 0.000_01,
                    "{}: {}",
                    names[col],
                    got[0]
                );
            }
            _ => assert!(got.is_empty(), "{}", names[col]),
        }
    }
}

#[test]
fn sti_beacon_replaces_legacy_selection_without_reusing_lease() {
    let mut tr = Translator::new(builtin_param_set());
    let mut push = DynamicPushV2::default();
    let now = Instant::now();
    push.receive(&wire::CAPABILITY, false, now, &tr);
    push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
    push.lease = Some(Lease {
        token: 4,
        next_step: 6,
        tx: now,
        commit_sent: Some(now),
    });
    let sti = wire::CatalogId::Az1G202G.capability();
    push.receive(&sti, false, now, &tr);
    assert_eq!(push.catalog, wire::CatalogId::Az1G202G);
    assert!(push.status.capable && push.status.selected.is_empty());
    assert!(push.layout.is_empty() && push.lease.is_none() && !push.release);
    push.configure(vec![("RPM".into(), 100)], &mut tr).unwrap();
    push.receive(&sti, false, now, &tr);
    assert_eq!(push.status.selected.len(), 1);
}

#[test]
fn knock_slots_use_top_four_bits_and_require_the_recorder_beacon() {
    let mut set = builtin_param_set();
    let start = set.params.len();
    let mut channels = Vec::new();
    for slot in 0..4 {
        let mut p = set.params[0].clone();
        p.def.name = format!("A2TB Knock Edge Slot {slot}");
        p.def.unit = "count".into();
        p.def.address = 0xffafb0 + slot;
        p.def.dtype = rt_core::dtype::DType::U8;
        p.def.formula = rt_core::dtype::Formula::linear(1.0, 0.0);
        channels.push((p.def.name.clone(), 100));
        set.params.push(p);
    }
    let mut tr = Translator::new(set);
    let mut push = DynamicPushV2::default();
    let now = Instant::now();
    push.receive(&wire::CAPABILITY, false, now, &tr);
    assert!(push.configure(channels.clone(), &mut tr).is_err());
    let beacon = [0xd3, b'R', b'L', 0x82, 0x3e, 0xdd, 0x62, 0xf0];
    push.receive(&beacon, false, now, &tr);
    push.configure(channels, &mut tr).unwrap();
    assert_eq!(push.layout, Layout::new(0xf000000000000000, 0).unwrap());
    assert_eq!(push.layout.request_in(push.catalog, 4, 2)[7], 0xf0);
    push.lease = Some(Lease {
        token: 4,
        next_step: 6,
        tx: now,
        commit_sent: Some(now),
    });
    let a = wire::sample(4, 1, 0, [0, 1, 128]);
    let b = wire::sample(4, 1, 1, [255, i16::MIN, i16::MIN]);
    assert_eq!(
        push.receive(&a, true, now, &tr).unwrap(),
        [(start, 0.0), (start + 1, 1.0), (start + 2, 128.0)]
    );
    assert_eq!(
        push.receive(&b, true, now, &tr).unwrap()[0],
        (start + 3, 255.0)
    );
    push.receive(&wire::CAPABILITY, false, now, &tr);
    assert!(push.status.selected.is_empty() && push.lease.is_none());
}
