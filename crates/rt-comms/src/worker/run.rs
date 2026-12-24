// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! The bus loop: drain commands, keep the link up, poll, publish, pace.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use crossbeam_channel::Receiver;

use rt_core::dynamic_push_v2::DATA_ID as PUSH_DATA_ID;
use rt_core::error::{Error, Result};
use rt_core::gauges::Dashboard;
use rt_core::loggerdef::LoggerDef;
use rt_core::snapshot::{ParamSnapshot, RamTuneSnapshot, SampleFrame, WorkerStatus};
use rt_core::translator::Translator;

use super::link::{
    apply_logger_defs, connection_cal, drop_link, probe_merpmod, record_identity,
    subscribe_push_v2, upgrade_logger_defs_for_ecu,
};
use super::ramtune::{RtOp, empty_ramtune, ramtune_handle, ramtune_invalidate};
use super::{ColumnLayout, SampleSink, WorkerCommand};
use crate::dynamic_push_v2::DynamicPushV2;
use crate::livatune::MerpModLiveTune;
use crate::markers::{MarkerPort, SwitchTracker, active_switches};
use crate::phy::Phy;
use crate::ssm_can::{Endpoint, SsmCan};

/// What the bus thread shares with the handle and the rest of the app.
pub(super) struct WorkerIo {
    pub trial: Arc<ArcSwap<super::assist::TrialStatus>>,
    pub trial_tx: crossbeam_channel::Sender<super::assist::TrialStatus>,
    pub trial_control: Arc<super::assist::Control>,
    pub cmd_rx: Receiver<WorkerCommand>,
    pub log_tx: Option<SampleSink>,
    pub latest: Arc<ArcSwap<ParamSnapshot>>,
    pub status: Arc<ArcSwap<WorkerStatus>>,
    pub ramtune: Arc<ArcSwap<RamTuneSnapshot>>,
    pub shutdown: Arc<AtomicBool>,
    pub columns: Arc<Mutex<ColumnLayout>>,
    pub markers: Arc<MarkerPort>,
    pub gauges: Arc<Mutex<Dashboard>>,
    pub wideband: Arc<crate::wideband::Wideband>,
}

/// Everything the bus thread owns.
pub(super) struct Worker {
    pub assist: super::assist::Assist,
    pub io: WorkerIo,
    /// None until the user connects an adapter (mock is just another
    /// driver); nothing can touch a bus before that
    pub client: Option<SsmCan>,
    pub translator: Translator,
    pub logger: Option<LoggerDef>,
    pub layout: Arc<ColumnLayout>,
    /// the status being built; published once per loop
    pub st: WorkerStatus,
    sample_interval_ms: u64,
    pub running: bool,
    pub replan_pending: bool,
    pub consecutive_timeouts: u32,
    #[cfg(windows)]
    poll_timer: Option<crate::poll_timer::PollTimer>,
    /// set by identify, taken by the next request; see `settle`
    pub last_identify: Option<Instant>,
    pub marker_tracker: SwitchTracker,
    next_marker_test: Instant,
    pub external: crate::wideband::Columns,
    pub last_a8: Option<SampleFrame>,
    next_a8: Instant,
    pub push2: DynamicPushV2,
    pub push_rx: bool,
    // MerpMod RAM live-tune engine (created lazily on first command)
    pub lt: Option<MerpModLiveTune>,
    pub lt_names: BTreeMap<u32, String>,
    pub rt: RamTuneSnapshot,
    // rate estimates
    last_cycle: Option<Instant>,
    hz_ema: f64,
    push_rate_start: Option<(Instant, u64)>,
    pub push2_rate_win: Option<(Instant, u64)>,
}

impl Worker {
    pub fn new(
        phy: Option<Box<dyn Phy>>,
        translator: Translator,
        interface: String,
        sample_interval_ms: u64,
        logger: Option<LoggerDef>,
        analysis: Arc<crate::wideband_analysis::Control>,
        io: WorkerIo,
    ) -> Self {
        let mut client = phy.map(|p| SsmCan::new(p, Endpoint::Ecu));
        if let Some(c) = client.as_mut()
            && let Err(e) = c.initialize()
        {
            log::warn!("startup phy initialize failed: {e}");
        }
        let mut worker = Self {
            assist: Default::default(),
            io,
            client,
            translator,
            logger,
            layout: Arc::default(),
            st: WorkerStatus {
                target_sample_hz: target_hz(sample_interval_ms),
                interface,
                ..WorkerStatus::default()
            },
            sample_interval_ms,
            running: false,
            replan_pending: false,
            consecutive_timeouts: 0,
            #[cfg(windows)]
            poll_timer: None,
            last_identify: None,
            marker_tracker: SwitchTracker::default(),
            next_marker_test: Instant::now(),
            external: crate::wideband::Columns::new(analysis),
            last_a8: None,
            next_a8: Instant::now(),
            push2: DynamicPushV2::default(),
            push_rx: false,
            lt: None,
            lt_names: BTreeMap::new(),
            rt: empty_ramtune(),
            last_cycle: None,
            hz_ema: 0.0,
            push_rate_start: None,
            push2_rate_win: None,
        };
        worker.publish_layout();
        worker.sync_gauge_channels();
        worker
    }

    pub fn run(mut self) {
        'worker: while !self.io.shutdown.load(Ordering::Relaxed) {
            self.watch_trial();
            // ---- commands (drained between cycles; never contended) ----
            while let Ok(cmd) = self.io.cmd_rx.try_recv() {
                if matches!(cmd, WorkerCommand::Shutdown) {
                    self.io.gauges.lock().unwrap().clear();
                    break 'worker;
                }
                self.watch_trial();
                self.command(cmd);
            }
            self.apply_selection();
            #[cfg(windows)]
            self.hold_poll_timer();

            if self.running {
                if !self.collect() {
                    continue;
                }
            } else {
                self.idle();
            }

            self.push2.update_status(&self.translator, Instant::now());
            self.st.dynamic_push_v2 = self.push2.status.clone();
            self.st.poll_addresses = if self.st.connected {
                self.translator.request_addrs().len()
            } else {
                0
            };
            let push_paced = self.update_rates();
            self.publish_and_pace(push_paced);
        }
        self.revert_trial("Worker shutdown");
    }

    // ---- shared with the command handlers ----

    /// Rebuild the column list from the live parameter set and publish it.
    pub fn publish_layout(&mut self) {
        self.layout = Arc::new(
            self.translator
                .set
                .params
                .iter()
                .map(|p| (p.def.name.clone(), p.def.unit.clone()))
                .collect(),
        );
        *self.io.columns.lock().unwrap() = (*self.layout).clone();
        self.assist.reset_layout(&self.layout, &self.translator.set);
    }

    pub fn sync_gauge_channels(&self) {
        let params = &self.translator.set.params;
        let enabled: Vec<_> = params.iter().map(|p| p.enabled).collect();
        let mut gauges = self.io.gauges.lock().unwrap();
        gauges.set_channels(&self.layout, &enabled);
    }

    pub fn publish_ramtune(&self) {
        self.io.ramtune.store(Arc::new(self.rt.clone()));
    }

    /// Discard the RAM-tune model: the ECU's RAM may no longer match it.
    pub fn forget_ramtune(&mut self) {
        self.assist.reset();
        ramtune_invalidate(&mut self.lt, &mut self.lt_names, &mut self.rt, None);
        self.publish_ramtune();
    }

    /// A user's RAM-tune command opens the link if logging has not done so
    /// yet. False if the ECU did not answer, with the reason in `rt`.
    pub fn link_for_ramtune(&mut self) -> bool {
        if !self.st.connected
            && let Some(mut client) = self.client.take()
        {
            ramtune_invalidate(&mut self.lt, &mut self.lt_names, &mut self.rt, None);
            let identified = self.identify(&mut client);
            self.client = Some(client);
            if let Err(e) = identified {
                self.rt.last_error = Some(format!("connect: {e}"));
                self.st.denso_backup = None;
                return false;
            }
        }
        true
    }

    pub fn ramtune(&mut self, op: RtOp) {
        if !matches!(op, RtOp::Probe) && !self.link_for_ramtune() {
            return;
        }
        ramtune_handle(
            &mut self.client,
            &mut self.st,
            &mut self.lt,
            &mut self.lt_names,
            &mut self.rt,
            op,
        );
    }

    /// Identify the ECU on an open adapter and bring the link up.
    pub fn identify(&mut self, client: &mut SsmCan) -> Result<()> {
        client.ecu_init()?;
        self.consecutive_timeouts = 0;
        self.link_up(client);
        self.last_a8 = None;
        self.st.state = if self.running { "LOGGING" } else { "ATTACHED" };
        Ok(())
    }

    /// `client` just answered identify: adopt that ECU's definitions,
    /// capabilities and columns.
    fn link_up(&mut self, client: &mut SsmCan) {
        self.st.connected = true;
        self.last_identify = Some(Instant::now());
        record_identity(&mut self.st, client);
        let ecu = self.st.ecu_id.clone();
        let cal = connection_cal(client, &ecu);
        self.st.vehicle_info = client.vehicle_info();
        upgrade_logger_defs_for_ecu(&mut self.logger, &ecu, cal.as_deref());
        apply_logger_defs(
            &self.logger,
            &ecu,
            &mut self.translator,
            &self.io.columns,
            &mut self.st,
        );
        self.io
            .markers
            .switches
            .store(Arc::new(active_switches(self.logger.as_ref(), &ecu)));
        self.push_rx = subscribe_push_v2(client);
        self.st.connection_epoch += 1;
        probe_merpmod(client, &mut self.st, cal.as_deref());
        self.external
            .sync(&self.io.wideband, &mut self.translator, &self.st);
        self.publish_layout();
        self.sync_gauge_channels();
    }

    // ---- one loop iteration ----

    fn apply_selection(&mut self) {
        if self
            .external
            .sync(&self.io.wideband, &mut self.translator, &self.st)
        {
            self.publish_layout();
            self.io.latest.store(Arc::new(ParamSnapshot::default()));
            self.last_a8 = None;
            self.replan_pending = true;
        }
        // Publish exact logging selection even when stopped. Replan before
        // decoding again so neither gauges nor logging use the previous plan.
        if self.replan_pending {
            self.revert_trial("Logger or wideband selection changed");
            self.assist.reset_layout(&self.layout, &self.translator.set);
            self.external.reset();
            self.translator.replan();
            self.sync_gauge_channels();
            self.replan_pending = false;
        }
    }

    /// Keep the higher timer resolution only while a real, unpaced
    /// link is actively collecting. Dropping the guard releases it.
    #[cfg(windows)]
    fn hold_poll_timer(&mut self) {
        if self.running && self.client.as_ref().is_some_and(|c| !c.paced()) {
            self.poll_timer
                .get_or_insert_with(crate::poll_timer::PollTimer::request);
        } else {
            self.poll_timer = None;
        }
    }

    /// One logging cycle. False if the ECU could not be identified, which
    /// skips the rest of this iteration.
    pub(super) fn collect(&mut self) -> bool {
        // Held outside `self` for the cycle so the steps below can use both.
        let Some(mut client) = self.client.take() else {
            // Start pressed but no adapter attached: stay idle, the
            // Connect button (not Start) is what opens a bus
            self.st.state = "NO_ADAPTER";
            drop_link(&mut self.st);
            return true;
        };
        // connect on demand, self-heal after lost comms
        let linked = self.st.connected || self.reconnect(&mut client);
        if linked {
            settle(&mut self.last_identify, &client);
            self.poll(&mut client);
            if self.st.connected && self.push_rx {
                self.receive_push(&mut client);
            }
            if !self.st.connected {
                self.link_lost();
            }
        }
        self.client = Some(client);
        self.watch_trial();
        linked
    }

    fn reconnect(&mut self, client: &mut SsmCan) -> bool {
        // Identify can block for seconds, and a failure skips the rest of the
        // loop: report the attempt now, so that Stop is offered.
        self.st.state = "RETRY_CONNECT";
        self.sync_running();
        self.io.status.store(Arc::new(self.st.clone()));
        if let Err(e) = self.identify(client) {
            log::warn!("ecu_init failed: {e}");
            thread::sleep(Duration::from_millis(500));
            return false;
        }
        true
    }

    fn poll(&mut self, client: &mut SsmCan) {
        let was_negotiating = self.push2.negotiating();
        self.push2.drive(client, true, Instant::now());
        let negotiating = self.push2.negotiating();
        let now = Instant::now();
        if was_negotiating && !negotiating {
            // An aborted attempt must give ordinary polling a turn before retry.
            self.next_a8 = now;
        }
        // No ordinary parameters or status bytes requested: stay on
        // the raw receive path instead of issuing an address-less A8.
        // Otherwise defer A8 only during this upload/confirmation attempt;
        // a blocking ISO-TP transaction can hide an already queued sample.
        let marker =
            self.marker_tracker
                .resolve(&self.io.markers, &self.st.ecu_id, self.st.connected);
        self.translator
            .set_auxiliary_address(marker.as_ref().map(|s| s.address()));
        // Poll is the fallback, so it only asks for what Push is not sending.
        let delivered = self.push2.fresh(&self.translator, now);
        self.translator
            .set_delivered(delivered.into_iter().map(|(i, _)| i).collect());
        let addrs = self.translator.request_addrs();
        if negotiating || addrs.is_empty() || (self.push2.streaming() && now < self.next_a8) {
            return;
        }
        self.next_a8 = now + Duration::from_millis(self.sample_interval_ms.max(10));
        let mut count = 0;
        let mut phase = "transmit";
        let read = self
            .translator
            .requests()
            .try_fold(Vec::new(), |mut data, request| {
                count = request.len();
                phase = "transmit";
                data.extend(client.read_addresses_with_phase(request, &mut phase)?);
                Ok(data)
            });
        match read {
            Ok(data) => {
                self.consecutive_timeouts = 0;
                let observed_at = Instant::now();
                let t_micros = self.micros(observed_at);
                if let Some(marker) = marker {
                    let raw = addrs
                        .binary_search(&marker.address())
                        .ok()
                        .and_then(|i| data.get(i).copied());
                    self.marker_tracker
                        .observe(&self.io.markers, &marker, raw, t_micros);
                }
                self.accept_poll(&data, observed_at, t_micros);
            }
            Err(e) => {
                let detail = format!("A8 {phase} ({count} addresses): {e}");
                if matches!(e, Error::Timeout | Error::OpenPortTimeout) {
                    self.poll_timed_out(detail);
                } else {
                    self.marker_tracker.reset(&self.io.markers);
                    self.st.write_errors += 1;
                    log::warn!("{detail}");
                    self.st.last_poll_error = Some(detail);
                    drop_link(&mut self.st);
                }
            }
        }
    }

    fn poll_timed_out(&mut self, detail: String) {
        self.assist.reset();
        self.invalidate_gauge_poll();
        self.marker_tracker.reset(&self.io.markers);
        self.st.poll_timeouts += 1;
        if self.consecutive_timeouts == 0 {
            log::debug!("{detail}");
        }
        self.consecutive_timeouts += 1;
        // PyRRhic behavior: if the bus goes quiet, re-identify
        // (the ECU may have reset or the cable been replugged)
        if self.consecutive_timeouts >= 5 {
            log::warn!(
                "{detail}; {} consecutive timeouts, re-identifying",
                self.consecutive_timeouts
            );
            drop_link(&mut self.st);
            self.consecutive_timeouts = 0;
        }
        self.st.last_poll_error = Some(detail);
    }

    /// Decode and publish one polled row.
    fn accept_poll(&mut self, data: &[u8], observed_at: Instant, t_micros: i64) {
        let Some(outcome) = self.translator.decode(data, t_micros) else {
            self.assist.reset();
            self.invalidate_gauge_poll();
            return;
        };
        for (id, active) in &outcome.dtc_events {
            log::info!("DTC {} {}", id, if *active { "ACTIVE" } else { "clear" });
        }
        let mut frame = outcome.frame;
        self.external
            .merge(&self.io.wideband, observed_at, &mut frame, &self.io.gauges);
        self.last_a8 = Some(frame.clone());
        let mut display = frame.clone();
        // Poll rows carry only observations from this poll. Push
        // columns fall back individually if their data expires.
        let fresh = if self.push2.selected() {
            self.push2.fresh(&self.translator, observed_at)
        } else {
            Vec::new()
        };
        // A held Push value is useful for the numeric dashboard, but
        // is not a fresh observation or evidence for debounce.
        let mut gauges = self.io.gauges.lock().unwrap();
        gauges.observe_frame(observed_at, |i| {
            // Includes a Push value that expired while this poll was running.
            let held = self.external.contains(i)
                || self.translator.is_delivered(i)
                || fresh.iter().any(|&(col, _)| col == i);
            frame.values.get(i).copied().filter(|_| !held)
        });
        drop(gauges);
        for (i, v) in fresh {
            frame.values[i] = f64::NAN;
            display.values[i] = v;
        }
        self.publish_sample(frame, &display);
    }

    /// Publish the Push v2 samples that arrived since the last cycle.
    fn receive_push(&mut self, client: &mut SsmCan) {
        for f in client
            .take_broadcasts()
            .into_iter()
            .filter(|f| f.id == PUSH_DATA_ID)
        {
            let now = Instant::now();
            let Some(updates) = self.push2.receive(&f.data, true, now, &self.translator) else {
                continue;
            };
            self.io.gauges.lock().unwrap().observe_frame(now, |i| {
                updates
                    .iter()
                    .find(|&&(col, _)| col == i)
                    .map(|&(_, value)| value)
            });
            let micros = self.micros(now);
            let columns = self.layout.len();
            let Some(mut frame) = crate::dynamic_push_v2::sparse_row(updates, micros, columns)
            else {
                continue;
            };
            let mut display = SampleFrame {
                t_micros: micros,
                values: self.last_a8.as_ref().map_or_else(
                    || vec![f64::NAN; columns].into_boxed_slice(),
                    |last| last.values.clone(),
                ),
            };
            for (i, v) in self.push2.fresh(&self.translator, now) {
                display.values[i] = v;
            }
            for (i, v) in updates {
                if i != usize::MAX {
                    display.values[i] = v;
                }
            }
            self.external
                .merge(&self.io.wideband, now, &mut frame, &self.io.gauges);
            self.external.copy_to_display(&frame, &mut display);
            self.publish_sample(frame, &display);
        }
    }

    /// Invalidate before the logger can re-identify the same cal ID.
    /// That ID does not tell us whether RAM survived the disconnect.
    fn link_lost(&mut self) {
        self.io.gauges.lock().unwrap().clear();
        self.marker_tracker.reset(&self.io.markers);
        self.io.markers.switches.store(Arc::default());
        self.st.security_unlocked = false;
        self.push2.reset_after_link_loss();
        self.push_rx = false;
        self.last_a8 = None;
        self.forget_ramtune();
    }

    /// Not logging: keep Push v2 negotiated and serve the marker switch.
    fn idle(&mut self) {
        if self.st.write_unfinished {
            return; // only our flash kernel listens
        }
        if self.st.connected
            && self.push_rx
            && let Some(client) = self.client.as_mut()
        {
            let now = Instant::now();
            self.push2.drive(client, false, now);
            for f in client
                .take_broadcasts()
                .into_iter()
                .filter(|f| f.id == PUSH_DATA_ID)
            {
                self.push2.receive(&f.data, false, now, &self.translator);
            }
        }
        // Stationary test (or marker-only REC) reads just the defined byte without starting logging.
        self.translator.set_auxiliary_address(None);
        if Instant::now() < self.next_marker_test {
            return;
        }
        self.next_marker_test = Instant::now() + Duration::from_millis(50);
        if let Some(marker) =
            self.marker_tracker
                .resolve(&self.io.markers, &self.st.ecu_id, self.st.connected)
            && let Some(client) = self.client.as_mut()
        {
            let raw = client
                .read_addresses_raw(&[marker.address()])
                .ok()
                .filter(|data| data.len() == 1)
                .map(|data| data[0]);
            let at = self.io.markers.now_micros();
            self.marker_tracker
                .observe(&self.io.markers, &marker, raw, at);
        }
    }

    /// Microseconds since the worker started.
    fn micros(&self, at: Instant) -> i64 {
        at.duration_since(self.io.markers.epoch).as_micros() as i64
    }

    /// `display` is what the dashboard shows; only `frame` is logged.
    fn publish_sample(&mut self, frame: SampleFrame, display: &SampleFrame) {
        let snapshot = ParamSnapshot::from_frame(
            display,
            &self.translator.set,
            &self.translator.extra_status(),
        );
        let wb_fault = self
            .external
            .assist_wideband_fault(&self.io.wideband, &frame);
        self.assist
            .observe(&frame, !snapshot.dtc_active.is_empty(), wb_fault);
        self.io.latest.store(Arc::new(snapshot));
        if let Some(tx) = &self.io.log_tx {
            let (full, closed) = tx.send(frame, &self.layout);
            self.st.dropped_samples += u64::from(full);
            if full {
                self.assist.reset();
            }
            if closed {
                self.io.log_tx = None;
            }
        }
        self.st.total_samples += 1;
    }

    fn invalidate_gauge_poll(&self) {
        let now = Instant::now();
        let fresh = self.push2.fresh(&self.translator, now);
        self.io.gauges.lock().unwrap().observe_frame(now, |i| {
            (!fresh.iter().any(|&(col, _)| col == i)).then_some(f64::NAN)
        });
    }

    // ---- status + pacing ----

    /// Update the measured rates. True when the loop must keep draining Push
    /// traffic instead of following the poll rate.
    fn update_rates(&mut self) -> bool {
        // the rate EMA tracks poll cycles only while running: idle
        // iterations (and the command-woken first cycle after Start)
        // are not poll cycles and would skew the estimate
        let no_poll = self.st.connected && self.translator.request_addrs().is_empty();
        if self.running && (self.push2.selected() || no_poll) {
            let now = Instant::now();
            let (start, count) = *self
                .push_rate_start
                .get_or_insert((now, self.st.total_samples));
            let dt = now.duration_since(start);
            if dt >= Duration::from_millis(250) {
                self.st.actual_sample_hz =
                    (self.st.total_samples - count) as f64 / dt.as_secs_f64();
                self.push_rate_start = Some((now, self.st.total_samples));
            }
        } else if self.running {
            self.push_rate_start = None;
            if let Some(prev) = self.last_cycle {
                let cycle_us = prev.elapsed().as_micros() as f64;
                if cycle_us > 0.0 {
                    let inst = 1_000_000.0 / cycle_us;
                    self.hz_ema = if self.hz_ema == 0.0 {
                        inst
                    } else {
                        self.hz_ema * 0.9 + inst * 0.1
                    };
                    self.st.actual_sample_hz = self.hz_ema;
                }
            }
        }
        // dynamic push v2: the real push stream is 0x643 sample frames;
        // rate = validly decoded frames over the same window pattern.
        if self.running && self.st.connected && self.push2.status.active {
            let now = Instant::now();
            let total = self.push2.status.frames;
            match self.push2_rate_win {
                Some((start, count)) if total >= count => {
                    let dt = now.duration_since(start);
                    if dt >= Duration::from_millis(250) {
                        self.st.push_hz = (total - count) as f64 / dt.as_secs_f64();
                        self.push2_rate_win = Some((now, total));
                    }
                }
                _ => self.push2_rate_win = Some((now, total)),
            }
        } else {
            self.push2_rate_win = None;
            self.st.push_hz = 0.0;
        }
        self.running && (self.push2.streaming() || self.push2.negotiating() || no_poll)
    }

    /// Carry a Start or Stop into the status.
    fn sync_running(&mut self) {
        if self.running != self.st.running {
            self.st.running = self.running;
            self.hz_ema = 0.0; // seed the rate estimate fresh on transition
            if self.running {
                // Connect leaves the link up, so nothing else reports the start.
                if self.st.connected {
                    self.st.state = "LOGGING";
                }
            } else {
                self.push_rate_start = None;
                self.st.state = "STOPPED";
                self.st.actual_sample_hz = 0.0;
            }
        }
    }

    fn publish_and_pace(&mut self, push_paced: bool) {
        let cycle_end = Instant::now();
        self.last_cycle = Some(cycle_end);
        self.sync_running();
        // an unpaced PHY (the real OpenPort) is adapter-bound: every
        // cycle already costs a full blocking ISO-TP transaction, so
        // any sleep here would cap the link below what the hardware
        // can do. target_sample_hz=0 tells the UI to show the
        // measured rate as the whole story.
        let free_run =
            self.running && !push_paced && self.client.as_ref().is_some_and(|c| !c.paced());
        self.st.target_sample_hz = if free_run {
            0
        } else {
            target_hz(self.sample_interval_ms)
        };
        self.io.status.store(Arc::new(self.st.clone()));
        self.publish_ramtune();

        // pace to the target rate; wake promptly on new commands.
        // free_run skips the sleep while logging (the transactions
        // themselves pace the loop) but an idle/stopped loop still
        // paces, so we never busy-spin waiting for a command.
        if free_run {
            return;
        }
        let interval = if push_paced {
            2
        } else {
            self.sample_interval_ms
        };
        let due = cycle_end + Duration::from_millis(interval);
        while Instant::now() < due {
            // never consume here — the drain at the top of the main
            // loop owns command handling
            if self.io.shutdown.load(Ordering::Relaxed) || !self.io.cmd_rx.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn target_hz(sample_interval_ms: u64) -> u32 {
    (1000 / sample_interval_ms.max(1)) as u32
}

/// The first request can time out if sent immediately after identify at the
/// faster Windows cadence. Settle once per identification, not between samples.
pub(super) fn settle(last_identify: &mut Option<Instant>, client: &SsmCan) {
    if let Some(identified_at) = last_identify.take()
        && cfg!(windows)
        && !client.paced()
    {
        thread::sleep(Duration::from_millis(100).saturating_sub(identified_at.elapsed()));
    }
}
