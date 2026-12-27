//! Exercise the actual A8 poll / B7 write / verify path over the in-process
//! PHY. All flash and signal values are synthetic.
use super::*;
use crate::{ecusim::EcuSim, markers::MarkerPort, mockphy::MockCanPhy, worker::run::WorkerIo};
use arc_swap::ArcSwap;
use rt_core as core_lib;
use rt_core::{
    assist::Stage,
    dtype::Formula,
    params::{ParamDef, ParamRuntime},
    translator::Translator,
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
#[path = "../../../rt-core/tests/data/assist_fixture.rs"]
mod fixture;

struct Rig {
    w: Worker,
    signals: Arc<Mutex<HashMap<u32, u8>>>,
    p: Proposal,
}

impl Rig {
    fn new(sd: bool) -> Self {
        let (doc, rd) = fixture::calibration(sd);
        let mut ecu = EcuSim::new();
        let mut signals = HashMap::new();
        let mut set = ParamSet::default();
        use DType::*;
        let mut add = |signal: assist::Signal, addr, unit: &str, dtype, gain, offset, v: f64| {
            let def = ParamDef {
                name: signal.names()[0].into(),
                address: addr,
                dtype,
                unit: unit.into(),
                formula: Formula::linear(gain, offset),
                virtual_src: false,
            };
            set.params.push(ParamRuntime::new(def, true));
            let bytes = match dtype {
                U8 => vec![v as u8],
                U16 => (v as u16).to_be_bytes().to_vec(),
                F32 => (v as f32).to_be_bytes().to_vec(),
                _ => unreachable!(),
            };
            signals.extend((addr..).zip(bytes));
        };
        add(Rpm, 14, "rpm", U16, 0.25, 0., 8000.);
        add(Coolant, 8, "F", U8, 1.8, -40., 125.);
        add(Iat, 0x12, "F", U8, 1.8, -40., 72.);
        add(MafV, 0x1d, "V", U8, 0.02, 0., 100.);
        add(Mode, 0xffa44d, "status", U8, 1., 6., 2.);
        add(
            AirMode,
            0xffb02d,
            "rawdata",
            U8,
            1.,
            0.,
            if sd { 3. } else { 1. },
        );
        add(Blend, 0xffaff4, "rawdata", F32, 1., 0., 0.);
        add(Ve, 0xffb030, "VE", F32, 1., 0., 0.75);
        add(Throttle, 0xff6b14, "%", F32, 1. / 0.84, 0., 10.);
        add(Load, 0xff6c40, "g/rev", F32, 1., 0., 0.65);
        add(Iam, 0xff2f54, "multiplier", F32, 1., 0., 1.);
        add(Feedback, 0xff8014, "degrees", F32, 1., 0., 0.);
        add(Learned, 0xff8098, "degrees", F32, 1., 0., 0.);
        add(Short, 0xff764c, "%", F32, 100., -100., 1.04);
        add(Long, 0xff703c, "%", U16, 0.04882812, -50., 1024.);
        add(Front, 0xff6d78, "estimated AFR", F32, 14.7, 0., 1.);
        add(
            Absolute,
            0xff6a74,
            "psi absolute",
            F32,
            0.01933677,
            0.,
            500.,
        );
        add(Boost, 0xff6a78, "psi relative", F32, 0.01933677, 0., -260.);
        signals.insert(0x8e, 0);
        let signals = Arc::new(Mutex::new(signals));
        ecu.test_signals = Some(signals.clone());
        for (addr, len) in [
            (assist::CAL_ADDR, assist::CAL_ID.len()),
            (0xe540c, 1),
            (0xe9e8c, 1),
            (0xd2528, 432),
            (0xe543c, 192),
            (0xe54fc, 1152),
        ] {
            ecu.set_fixture_bytes(addr, doc.get(addr, len).unwrap());
        }
        for (addr, word) in [
            (0x83b4, 0xef100u32),
            // mov.l r1; mov.l @r1,r1; jsr @r1; nop
            (0xef100, 0xd1076112),
            (0xef104, 0x410b0009),
            // three RAM addresses, the next call, rts
            (0xef108, 0xd206d207),
            (0xef10c, 0xd207d107),
            (0xef110, 0x410b0009),
            (0xef114, 0x000b0009),
            (0xef120, 0xefa70),
            (0xef124, 0xffffafb4),
            (0xef128, 0xffff6a74),
            (0xef12c, 0xffff6e48),
            (0xef130, 0xea4cc),
            (0xefa70, 0x20ac),
        ] {
            ecu.set_fixture_bytes(addr, &word.to_be_bytes());
        }
        let mut markers = MarkerPort::new();
        markers.epoch -= Duration::from_secs(10);
        let io = WorkerIo {
            trial: Arc::new(ArcSwap::default()),
            trial_control: Arc::default(),
            trial_tx: crossbeam_channel::bounded(16).0,
            cmd_rx: crossbeam_channel::bounded(1).1,
            log_tx: None,
            latest: Arc::new(ArcSwap::default()),
            status: Arc::new(ArcSwap::default()),
            ramtune: Arc::new(ArcSwap::default()),
            shutdown: Arc::default(),
            columns: Arc::default(),
            markers: Arc::new(markers),
            gauges: Arc::default(),
            wideband: Arc::default(),
        };
        let logger=rt_core::loggerdef::LoggerDef::load_from_bytes("test",br#"
            <logger_definitions><protocol id="SSM">
            <ecuparams><ecuparam id="E31" name="IAM (4-byte)*">
                <ecu id="52125A5007"><address length="4">0xFF2F54</address></ecu>
            </ecuparam></ecuparams>
            <dtcodes><dtcode id="D1" name="P0335 CRANKSHAFT SENSOR" tmpaddr="0x8E" memaddr="0xAE" bit="0"/></dtcodes>
            </protocol></logger_definitions>
        "#).unwrap();
        let mut w = Worker::new(
            Some(Box::new(MockCanPhy::new(ecu))),
            Translator::new(set),
            "synthetic A2TB".into(),
            33,
            Some(logger),
            Arc::default(),
            io,
        );
        let client = w.client.as_mut().unwrap();
        client.ecu_init().unwrap();
        w.st.ecu_id = client.ecu_id.clone().unwrap();
        w.st.connected = true;
        w.st.connection_epoch = 7;
        let hook = rt_core::rom_hooks::Hook {
            address: 0x83b4,
            stock: 0x20ac,
        };
        let hooks = rt_core::rom_hooks::RomHooks {
            ecu_id: 0xd3440,
            hooks: [("Speed Density Maf Subroutine Hook".into(), hook)].into(),
        };
        w.st.merpmod = patch_catalog::MerpModProbe::read(&w.st, Some(&hooks), |a| {
            client.read_addresses(a).ok()
        });
        w.running = true;
        let def = &rd.tables[if sd { 0 } else { 2 }];
        let rom_addr = def.addr.unwrap();
        let rom_bytes = doc
            .get(rom_addr, def.sizex * def.sizey * def.st.size())
            .unwrap()
            .to_vec();
        for op in [
            RtOp::Init,
            RtOp::Register {
                name: def.name.clone(),
                rom_addr,
                rom_bytes,
            },
            RtOp::Allocate { rom_addr, on: true },
            RtOp::Activate { rom_addr, on: true },
        ] {
            w.ramtune(op);
            assert_eq!(w.rt.last_error, None);
        }
        assert!(w.collect());
        let actual = w.io.latest.load_full();
        // Seed the clocked history from a real decoded transaction without
        // sleeping for the full observation interval on every test run.
        w.assist.reset();
        for i in (0..31).rev() {
            w.assist.observe(
                &SampleFrame {
                    t_micros: actual.t_micros - 100_000 * i,
                    values: actual.values.clone().into_boxed_slice(),
                },
                false,
                false,
            );
        }
        let window = w.tune_window(1);
        assert_eq!(window.blocker, None);
        let p = window
            .evidence
            .propose(
                &window.rows,
                Stage::by_key(if sd { "sd" } else { "maf" }).unwrap(),
                &doc,
                &rd,
                &w.rt,
                window.generation,
            )
            .unwrap();
        // Three seconds of hits are retained even for a one-second report.
        assert!(window.rows.len() <= 11);
        assert_eq!(p.review().cells[0].samples, 30);
        Self { w, p, signals }
    }

    fn begin(&mut self) {
        let key = self.w.io.trial_control.ticket();
        self.w.begin_trial(self.p.clone(), key).unwrap();
        assert_eq!(self.phase(), Phase::Monitoring);
        assert_eq!(self.read(), self.p.revised());
    }

    fn phase(&self) -> Phase {
        self.w.io.trial.load().phase
    }

    fn read(&mut self) -> Vec<u8> {
        self.w
            .client
            .as_mut()
            .unwrap()
            .read_consecutive(
                self.p.slot() & crate::livatune::ADDR_MASK,
                self.p.original().len(),
            )
            .unwrap()
    }

    fn inject(&self, address: u32, raw: f32) {
        self.signals
            .lock()
            .unwrap()
            .extend((address..).zip(raw.to_be_bytes()));
    }

    fn advance(&mut self, ms: u64) {
        Arc::get_mut(&mut self.w.io.markers).unwrap().epoch -= Duration::from_millis(ms);
    }

    fn end(&mut self, keep: bool) -> Result<(), String> {
        self.w.end_trial(&self.p.review().id, keep)
    }
}

#[test]
fn live_knock_reverts_maf_and_ve_with_readback_and_audit() {
    for sd in [false, true] {
        let mut r = Rig::new(sd);
        let (tx, events) = crossbeam_channel::bounded(8);
        r.w.io.trial_tx = tx;
        r.begin();
        r.inject(0xff8014, -1.4);
        assert!(r.w.collect());
        assert_eq!(r.phase(), Phase::Restored);
        assert_eq!(r.read(), r.p.original());
        assert!(r.w.io.trial.load().message.contains("feedback knock"));
        assert_eq!(
            events.try_iter().map(|e| e.phase).collect::<Vec<_>>(),
            [Phase::Checking, Phase::Monitoring, Phase::Restored]
        );
        assert!(!r.w.io.trial.load().blocks_commit());
        assert!(r.w.begin_trial(r.p.clone(), 0).is_err());
    }
}

#[test]
fn only_verified_repeat_improvement_can_be_kept_in_ram() {
    let mut r = Rig::new(false);
    r.begin();
    assert!(r.end(true).is_err());
    r.inject(0xff764c, 1.02);
    for _ in 0..22 {
        r.advance(30);
        r.w.collect();
    }
    assert!(r.w.io.trial.load().ready);
    r.end(true).unwrap();
    assert_eq!(r.phase(), Phase::Kept);
    assert_eq!(r.read(), r.p.revised());
    assert!(r.end(false).is_err());
    assert!(r.w.assist.rows.is_empty());
}

#[test]
fn faults_outside_the_poll_selection_block_start_and_keep() {
    let mut r = Rig::new(false);
    r.signals.lock().unwrap().insert(0x8e, 1);
    assert!(
        r.w.begin_trial(r.p.clone(), 0)
            .unwrap_err()
            .contains("P0335")
    );
    assert_eq!(r.read(), r.p.original());
    r.signals.lock().unwrap().insert(0x8e, 0);
    r.begin();
    r.inject(0xff764c, 1.02);
    for _ in 0..22 {
        r.advance(100);
        r.w.collect();
    }
    assert!(r.w.io.trial.load().ready);
    r.signals.lock().unwrap().insert(0x8e, 1);
    assert!(r.end(true).unwrap_err().contains("P0335"));
    assert_eq!(r.phase(), Phase::Restored);
    assert_eq!(r.read(), r.p.original());
}

#[test]
fn leaving_a_cell_does_not_manufacture_validation_hits() {
    let mut r = Rig::new(false);
    r.begin();
    r.inject(0xff764c, 1.02);
    for _ in 0..12 {
        r.advance(10);
        r.w.collect();
    }
    r.signals.lock().unwrap().insert(0x1d, 110);
    for _ in 0..24 {
        r.advance(100);
        r.w.collect();
    }
    assert!(!r.w.io.trial.load().ready);
    assert!(r.end(true).is_err());
    r.end(false).unwrap();
    assert_eq!(r.read(), r.p.original());
}

#[test]
fn cancel_timeout_shutdown_and_staleness_restore_without_ui() {
    for cause in 0..7 {
        let mut r = Rig::new(false);
        r.begin();
        match cause {
            0 => r.w.io.trial_control.set_read_only(true),
            1 => r.advance(30_001),
            2 => r.advance(251),
            3 => r.w.io.shutdown.store(true, Ordering::Release),
            4 => r.w.st.poll_timeouts += 1,
            5 => r.w.st.dropped_samples += 1,
            _ => r.w.command(WorkerCommand::Stop),
        }
        r.w.watch_trial();
        assert_eq!(r.phase(), Phase::Restored, "{cause}");
        assert_eq!(r.read(), r.p.original());
    }
}

#[test]
fn preflight_rechecks_approval_bindings_epoch_and_current_packet() {
    for cause in 0..9 {
        let mut r = Rig::new(false);
        let key = r.w.io.trial_control.ticket();
        match cause {
            0 => r.w.io.trial_control.cancel(),
            1 => r.w.st.connection_epoch += 1,
            2 => r.w.assist.reset(),
            3 => r.inject(0xff8098, -0.7),
            4 => r.w.translator.set.params[0].def.address = 0x123,
            5 => r.w.st.simulated_diagnostics = true,
            6 => r.advance(30_001),
            7 => r.inject(0xff764c, 0.98),
            _ => r.w.st.merpmod = Default::default(),
        }
        assert!(r.w.begin_trial(r.p.clone(), key).is_err(), "{cause}");
        assert_eq!(r.phase(), Phase::Blocked);
        assert_eq!(r.read(), r.p.original());
    }
}

#[test]
fn foreign_changes_block_push_and_are_never_blindly_reverted() {
    for after in [true, false] {
        let mut r = Rig::new(false);
        if after {
            r.begin();
        }
        let address = r.p.slot() & crate::livatune::ADDR_MASK;
        r.w.client
            .as_mut()
            .unwrap()
            .write_ramtune(address, &[0x7c])
            .unwrap();
        if after {
            assert!(r.end(false).is_err());
            assert_eq!(r.phase(), Phase::Unverified);
            assert!(r.w.io.trial.load().blocks_commit());
        } else {
            assert!(r.w.begin_trial(r.p.clone(), 0).is_err());
            assert_eq!(r.phase(), Phase::Blocked);
        }
        assert_eq!(r.read()[0], 0x7c);
    }
}

#[test]
fn a_partial_active_edit_is_unverified_even_if_each_byte_looks_familiar() {
    let mut r = Rig::new(false);
    r.begin();
    let i =
        r.p.original()
            .iter()
            .zip(r.p.revised())
            .position(|(a, b)| a != b)
            .unwrap();
    let address = (r.p.slot() & crate::livatune::ADDR_MASK) + i as u32;
    r.w.client
        .as_mut()
        .unwrap()
        .write_ramtune(address, &r.p.original()[i..=i])
        .unwrap();
    let mixed = r.read();
    assert_ne!(mixed, r.p.original());
    assert!(r.end(false).is_err());
    assert_eq!(r.phase(), Phase::Unverified);
    assert_eq!(r.read(), mixed);
}

#[test]
fn recovery_requires_new_read_and_never_writes_across_connections() {
    let mut r = Rig::new(false);
    r.begin();
    r.w.st.connected = false;
    r.w.watch_trial();
    assert_eq!(r.phase(), Phase::Unverified);
    assert!(r.end(false).is_err());
    r.w.st.connected = true;
    r.w.st.connection_epoch += 1;
    assert!(r.end(false).is_err());
    assert_eq!(r.read(), r.p.revised());
    // A deliberate manual return to the flash table and removal of the
    // old trial slot can be reconciled even on a later connection.
    for op in [
        RtOp::Activate {
            rom_addr: r.p.address(),
            on: false,
        },
        RtOp::Allocate {
            rom_addr: r.p.address(),
            on: false,
        },
    ] {
        r.w.ramtune(op);
        assert_eq!(r.w.rt.last_error, None);
    }
    r.end(false).unwrap();
    assert_eq!(r.phase(), Phase::Inactive);
    assert!(!r.w.io.trial.load().blocks_commit());
}

#[test]
fn a_flash_write_refused_after_an_uncertain_trial_gets_an_answer() {
    use crate::ssm_can::denso_backup::BackupProfile;
    let mut r = Rig::new(false);
    r.w.assist.uncertain = Some(r.p.clone());
    let (reply, rx) = std::sync::mpsc::channel();
    r.w.command(WorkerCommand::FlashEcuImage {
        profile: BackupProfile::Sh7058DensoCan1MiB,
        expected_ecu_id: "52125A5007".into(),
        connection_epoch: 1,
        image: Vec::new(),
        dry_run: false,
        allow_low_voltage: false,
        progress: Default::default(),
        deadline: Instant::now(),
        reply,
    });
    let error = rx.recv().unwrap().unwrap_err().to_string();
    assert!(error.contains("RAM trial"), "{error}");
}

#[test]
fn worsening_trim_or_wrong_mode_rolls_back_and_busy_commands_cannot_write() {
    let mut r = Rig::new(true);
    r.begin();
    assert!(!r.w.allow_during_trial(&WorkerCommand::RamTuneActivate {
        rom_addr: r.p.address(),
        on: false
    }));
    let (reply, rx) = std::sync::mpsc::channel();
    r.w.command(WorkerCommand::RamTunePullSnapshot { rom: None, reply });
    assert!(rx.recv().unwrap().is_err());
    r.inject(0xff764c, 1.07);
    for _ in 0..22 {
        r.advance(50);
        r.w.collect();
    }
    assert_eq!(r.phase(), Phase::Restored);
    assert_eq!(r.read(), r.p.original());
    let mut r = Rig::new(false);
    r.begin();
    r.signals.lock().unwrap().insert(0xffa44d, 4);
    r.w.collect();
    assert_eq!(r.phase(), Phase::Restored);
}

#[test]
fn an_unfinished_flash_write_allows_only_a_retry_or_a_restore() {
    use crate::ssm_can::denso_backup::BackupProfile;
    let mut r = Rig::new(true);
    r.w.running = false;
    r.w.st.write_unfinished = true;
    let backup = |w: &mut Worker| {
        let (reply, rx) = std::sync::mpsc::channel();
        w.command(WorkerCommand::BackupEcuFlash {
            profile: BackupProfile::Sh7058DensoCan1MiB,
            expected_ecu_id: w.st.ecu_id.clone(),
            connection_epoch: w.st.connection_epoch,
            progress: Default::default(),
            deadline: Instant::now() + Duration::from_secs(1),
            reply,
        });
        rx.recv().unwrap().unwrap_err().to_string()
    };
    r.w.command(WorkerCommand::Start);
    assert!(!r.w.running);
    assert!(backup(&mut r.w).contains("did not finish"));
    assert!(r.w.st.write_unfinished && r.w.st.connected);
    // The ECU application answers after this refused write, so nothing is
    // left to repair. Whoever got the reply finds that already published.
    r.w.io.status.store(Arc::new(r.w.st.clone()));
    let (reply, rx) = std::sync::mpsc::channel();
    r.w.command(WorkerCommand::FlashEcuImage {
        profile: BackupProfile::Sh7058DensoCan1MiB,
        expected_ecu_id: "another".into(),
        connection_epoch: r.w.st.connection_epoch,
        image: vec![],
        dry_run: false,
        allow_low_voltage: false,
        progress: Default::default(),
        deadline: Instant::now() + Duration::from_secs(1),
        reply,
    });
    assert!(rx.recv().unwrap().is_err());
    assert!(!r.w.io.status.load().write_unfinished);
    r.w.st.write_unfinished = true;
    // The backup that can repair it stays on record.
    let record = rt_core::snapshot::BackupRecord {
        connection_epoch: 1,
        sha256: "good".into(),
        size: 1,
        unix_ms: 1,
    };
    let (reply, rx) = std::sync::mpsc::channel();
    r.w.command(WorkerCommand::RecordBackup { record, reply });
    rx.recv().unwrap();
    assert!(backup(&mut r.w).contains("did not finish"));
    let kept = r.w.io.status.load().denso_last_backup.clone();
    assert_eq!(kept.unwrap().sha256, "good");
    // A new connection starts over.
    r.w.command(WorkerCommand::Disconnect);
    assert!(!r.w.st.write_unfinished);
    r.w.command(WorkerCommand::Start);
    assert!(r.w.running);
}
