//! Guard the trial on the bus thread. No model, UI redraw, network round
//! trip or fanout queue is on the rollback path.
use super::{WorkerCommand, ramtune::RtOp, run::Worker};
use rt_core::{
    assist::{self, Layout, MAX_GAP_US, Proposal, Sample, Signal::*, TRIAL_US},
    dtype::DType,
    dynamic_push_v2::binding,
    params::ParamSet,
    patch_catalog::{self, Evidence},
    snapshot::SampleFrame,
};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{collections::VecDeque, sync::Arc};
#[cfg(test)]
#[path = "assist_tests.rs"]
mod tests;

/// The UI can revoke a pending approval while the worker is checking
/// firmware. Returning to Confirm never revives a cancelled approval.
#[derive(Default)]
pub struct Control {
    read_only: AtomicBool,
    revision: AtomicU64,
}

impl Control {
    pub fn ticket(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn set_read_only(&self, value: bool) {
        self.read_only.store(value, Ordering::Release);
        if value {
            self.cancel();
        }
    }
    pub fn cancel(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
    fn allowed(&self, ticket: u64) -> bool {
        !self.read_only.load(Ordering::Acquire) && self.ticket() == ticket
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    Monitoring,
    Restored,
    Inactive,
    Kept,
    Blocked,
    Unverified,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Progress {
    pub axis: f64,
    pub rpm: Option<f64>,
    pub samples: usize,
    pub qualifying_s: f64,
    pub baseline_pct: f64,
    pub mean_absolute_trim_pct: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TrialStatus {
    pub phase: Phase,
    #[serde(rename = "proposal_id")]
    pub id: String,
    pub table: String,
    pub message: String,
    pub deadline_us: i64,
    pub ready: bool,
    pub validated: usize,
    pub total: usize,
    pub follow_up: Vec<Progress>,
}

impl TrialStatus {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Monitoring)
    }
    pub fn blocks_commit(&self) -> bool {
        self.busy() || self.phase == Phase::Unverified
    }
}

pub struct Window {
    pub rows: Vec<Sample>,
    pub evidence: assist::SessionEvidence,
    pub simulated: bool,
    pub generation: u64,
    pub epoch: u64,
    pub blocker: Option<String>,
}

#[derive(Default)]
struct FollowUp {
    elapsed: i64,
    count: usize,
    sum_abs: f64,
    improved: usize,
    recent: VecDeque<f64>,
}

struct Trial {
    p: Proposal,
    start: i64,
    ticket: u64,
    generation: u64,
    prev: Option<Sample>,
    observed: Vec<FollowUp>,
    timeouts: u64,
    dropped: u64,
    validated: usize,
    last_update: i64,
}

impl Trial {
    fn check(&mut self, r: &Sample) -> Result<(), &'static str> {
        self.p.guard(r)?;
        if r.t_us <= self.start {
            return Err("No new sample after the RAM push");
        }
        if let Some(prev) = self.prev.as_ref() {
            if !(1..=MAX_GAP_US).contains(&r.t_us.saturating_sub(prev.t_us)) {
                return Err("Gap in live monitoring");
            }
            if assist::steady(prev, r, self.p.sd())
                && let Some(cell) = self.p.cell(r)
                && self.p.cell(prev) == Some(cell)
                && let Some(i) = self
                    .p
                    .review()
                    .cells
                    .iter()
                    .position(|c| (c.x, c.y) == cell)
            {
                let f = &mut self.observed[i];
                // Only time between two qualifying observations of this
                // cell counts. Never earn validation by leaving the bin.
                let error = assist::trim(r).abs();
                let before = self.p.review().cells[i].trim_pct;
                f.elapsed += r.t_us - prev.t_us;
                f.count += 1;
                f.sum_abs += error;
                f.improved += usize::from(error < before);
                f.recent.push_back(error);
                if f.recent.len() > assist::MIN_SAMPLES {
                    f.recent.pop_front();
                }
                if f.recent.len() == assist::MIN_SAMPLES
                    && f.recent.iter().sum::<f64>() / f.recent.len() as f64 > before + 1.
                {
                    return Err("Trim worsened in a trial cell");
                }
            }
        }
        self.prev = Some(r.clone());
        self.validated = self
            .observed
            .iter()
            .zip(&self.p.review().cells)
            .filter(|(f, c)| {
                f.count >= assist::MIN_SAMPLES
                    && f.sum_abs / (f.count as f64) < c.trim_pct
                    && f.improved * 4 >= f.count * 3
                    && f.recent.iter().sum::<f64>() / (f.recent.len() as f64) < c.trim_pct
            })
            .count();
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Assist {
    layout: Option<Layout>,
    generation: u64,
    rows: VecDeque<Sample>,
    evidence: assist::SessionEvidence,
    trial: Option<Trial>,
    uncertain: Option<Proposal>,
}

impl Assist {
    pub fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.rows.clear();
        self.evidence = Default::default();
    }
    pub fn reset_layout(&mut self, cols: &[(String, String)], params: &ParamSet) {
        self.reset();
        self.layout = Some(Layout::selected(cols, |i| {
            params
                .params
                .get(i)
                .is_some_and(|p| p.enabled || p.def.virtual_src)
        }));
    }
    pub fn observe(&mut self, frame: &SampleFrame, active_fault: bool, wideband_fault: bool) {
        let Some(l) = &self.layout else {
            return;
        };
        let mut r = l.sample(frame.t_micros, |i| frame.values.get(i).copied());
        r.active_fault = active_fault;
        r.wideband_fault = wideband_fault;
        while self.rows.len() >= 24_000
            || self
                .rows
                .front()
                .is_some_and(|a| r.t_us - a.t_us > 120_000_000)
        {
            self.rows.pop_front();
        }
        self.evidence.observe(&r);
        self.rows.push_back(r);
    }
}

/// Trial channels must resolve to the reviewed logger bindings, not just
/// familiar names. A CSV, user-defined alias or simulator column is never
/// sufficient to select a write.
fn bindings(layout: &Layout, params: &ParamSet, sd: bool) -> Result<(), String> {
    use DType::*;
    for (signal, id) in [
        (Rpm, 1),
        (Boost, 2),
        (Throttle, 3),
        (Coolant, 4),
        (Iam, 9),
        (Load, 10),
        (Feedback, 15),
        (Learned, 17),
        (Absolute, 20),
        (Short, 28),
        (Long, 29),
        (Front, 30),
        (Ve, 35),
    ] {
        if signal == Ve && !sd {
            continue;
        }
        let ok = layout
            .index(signal)
            .and_then(|i| params.params.get(i))
            .is_some_and(|p| p.enabled && binding(&p.def).is_some_and(|b| b.id == id));
        if !ok {
            return Err(format!(
                "Missing verified Poll binding for {}",
                signal.names()[0]
            ));
        }
    }
    for (signal, addr, ty, gain, offset) in [
        (Mode, 0xffa44d, U8, 1., 6.),
        (AirMode, 0xffb02d, U8, 1., 0.),
        (Blend, 0xffaff4, F32, 1., 0.),
        (MafV, 0x1d, U8, 0.02, 0.),
        (Iat, 0x12, U8, 1., -40.),
    ] {
        if signal == MafV && sd {
            continue;
        }
        let ok = layout
            .index(signal)
            .and_then(|i| params.params.get(i))
            .is_some_and(|p| {
                let d = &p.def;
                p.enabled
                    && !d.virtual_src
                    && d.address == addr
                    && d.dtype == ty
                    && [0., 1., 100., 200.].iter().all(|&raw| {
                        let mut v = d.formula.apply(raw);
                        if signal == Iat && matches!(d.unit.as_str(), "F" | "°F") {
                            v = (v - 32.) / 1.8;
                        }
                        (v - (raw * gain + offset)).abs() < 1e-6
                    })
            });
        if !ok {
            return Err(format!(
                "Missing verified Poll binding for {}",
                signal.names()[0]
            ));
        }
    }
    Ok(())
}

impl Worker {
    fn trial_gate(&self, sd: bool) -> Result<(), String> {
        if !self.running
            || !self.st.connected
            || self.st.ecu_id != "52125A5007"
            || self.replan_pending
        {
            return Err(
                "Connect the supported A2TBAM16 ECU, start logging and collect fresh samples"
                    .into(),
            );
        }
        if self.st.simulated_diagnostics
            || self.st.mock_flash_backup
            || self.io.wideband.is_simulated()
        {
            return Err("Simulated data are analysis only".into());
        }
        if self.push2.selected() {
            return Err(
                "Use Poll for the trial. Sparse Push rows cannot prove simultaneous guard values."
                    .into(),
            );
        }
        if !self.rt.for_connection(&self.st) || !self.rt.directory_verified() {
            return Err("Verify the ECU and RAM window in Editor".into());
        }
        if !patch_catalog::catalog(&self.st, &self.rt)
            .iter()
            .any(|c| c.id == "speed_density" && c.status == Evidence::Verified)
        {
            return Err("The MerpMod airflow hook has not been verified on this connection".into());
        }
        let layout = self.assist.layout.as_ref().ok_or("No channel layout")?;
        if layout.index(Wb).is_some() && self.assist.rows.back().is_none_or(|r| !r.has(Wb)) {
            return Err("Configured wideband has no fresh measured lambda".into());
        }
        bindings(layout, &self.translator.set, sd)
    }

    pub(super) fn tune_window(&self, seconds: u32) -> Window {
        let now = self.io.markers.now_micros();
        let start = now - i64::from(seconds.clamp(1, 120)) * 1_000_000;
        let rows = self
            .assist
            .rows
            .iter()
            .filter(|r| r.t_us >= start)
            .cloned()
            .collect::<Vec<_>>();
        let sd = rows.last().is_some_and(|r| r[AirMode] == 3.);
        let blocker = if self.io.trial.load().blocks_commit() {
            Some("Resolve the current trial before another change".into())
        } else if rows.last().is_none_or(|r| now - r.t_us > MAX_GAP_US) {
            Some("No fresh live samples".into())
        } else {
            self.trial_gate(sd).err()
        };
        Window {
            evidence: self.assist.evidence.clone(),
            rows,
            simulated: self.st.simulated_diagnostics
                || self.st.mock_flash_backup
                || self.io.wideband.is_simulated(),
            epoch: self.st.connection_epoch,
            generation: self.assist.generation,
            blocker,
        }
    }

    pub(super) fn allow_during_trial(&mut self, cmd: &WorkerCommand) -> bool {
        use WorkerCommand::*;
        if matches!(
            cmd,
            Start | TuneWindow { .. } | BeginTrial { .. } | EndTrial { .. } | RamTuneBarrier { .. }
        ) {
            return true;
        }
        if matches!(cmd, Stop | Disconnect | Connect { .. } | Shutdown) {
            self.revert_trial("Logging or connection stopped");
            return true;
        }
        if self.assist.trial.is_some() {
            let err = || {
                rt_core::Error::Config(
                    "Resolve the monitored RAM trial before another bus operation".into(),
                )
            };
            match cmd {
                ConfigureDynamicPushV2 { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                BackupMockFlash { reply, .. }
                | BackupEcuFlash { reply, .. }
                | ReadRamBlock { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                FlashEcuImage { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                ReadFlashSpans { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                RamTuneProbe { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                RamTunePullSnapshot { reply, .. } | RamTuneAdopt { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                ReadActiveDtcs { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                StoredDiagnostic { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                _ => {}
            }
            log::warn!("Tune Assist: command refused during monitored RAM trial");
            return false;
        }
        if self.assist.uncertain.is_some()
            && matches!(
                cmd,
                RamTuneAllocate { on: true, .. }
                    | RamTuneRegister { .. }
                    | RamTuneActivate { on: true, .. }
                    | RamTuneEditCells { .. }
                    | RamTuneForRom { .. }
                    | FlashEcuImage { .. }
            )
        {
            if let FlashEcuImage { reply, .. } = cmd {
                let _ = reply.send(Err(rt_core::Error::Config(
                    "Verify that the monitored RAM trial was undone before writing the flash"
                        .into(),
                )));
            }
            log::warn!("Tune Assist: verify RAM recovery first");
            return false;
        }
        if matches!(
            cmd,
            RamTuneActivate { .. }
                | RamTuneEditCells { .. }
                | RamTuneAllocate { .. }
                | RamTuneAdopt { .. }
                | RamTuneRegister { .. }
                | RamTuneForRom { .. }
                | RamTuneInit
                | RamTuneProbe { .. }
                | RamTunePullSnapshot { .. }
                | ConfigureDynamicPushV2 { .. }
        ) {
            self.assist.reset();
        }
        true
    }

    fn publish_trial(
        &self,
        p: &Proposal,
        phase: Phase,
        message: impl Into<String>,
        start: i64,
        validated: usize,
    ) {
        let total = p.review().cells.len();
        let message = message.into();
        let follow_up = if let Some(t) = &self.assist.trial {
            t.observed
                .iter()
                .zip(&p.review().cells)
                .map(|(f, c)| Progress {
                    axis: c.axis,
                    rpm: c.rpm,
                    samples: f.count,
                    qualifying_s: f.elapsed as f64 / 1e6,
                    baseline_pct: c.trim_pct,
                    mean_absolute_trim_pct: (f.count > 0).then(|| f.sum_abs / f.count as f64),
                })
                .collect()
        } else if self.io.trial.load().id == p.review().id && phase != Phase::Checking {
            self.io.trial.load().follow_up.clone()
        } else {
            vec![]
        };
        let status = TrialStatus {
            phase,
            id: p.review().id.clone(),
            table: p.review().table.clone(),
            message,
            follow_up,
            deadline_us: if phase == Phase::Monitoring {
                start + TRIAL_US
            } else {
                0
            },
            ready: phase == Phase::Monitoring && total > 0 && validated == total,
            validated,
            total,
        };
        let prev = self.io.trial.swap(Arc::new(status.clone()));
        if prev.phase != phase || prev.validated != validated || prev.id != status.id {
            log::info!("Tune Assist {} {phase:?}: {}", status.id, status.message);
            if self.io.trial_tx.try_send(status).is_err() {
                log::warn!("Tune Assist audit queue unavailable");
            }
        }
    }

    fn authorized(&self, ticket: u64) -> bool {
        self.io.trial_control.allowed(ticket) && !self.io.shutdown.load(Ordering::Acquire)
    }

    // Only a subset of the temporary fault bits usually appears in a
    // normal polling plan. Check the full mapped set at both decisions.
    fn verify_active_faults(&mut self, ticket: u64) -> Result<(), String> {
        use std::time::{Duration, Instant};
        let client = self
            .client
            .as_mut()
            .ok_or("No ECU for active fault check")?;
        let codes = super::reads::read_active_dtcs(
            client,
            self.logger.as_ref(),
            &self.st,
            Instant::now() + Duration::from_millis(200),
            || {
                if self.io.shutdown.load(Ordering::Acquire)
                    || !self.io.trial_control.allowed(ticket)
                {
                    return Err(rt_core::Error::Other(
                        "Trial cancelled during active fault scan".into(),
                    ));
                }
                Ok(())
            },
        )
        .map_err(|e| format!("Could not verify active ECU faults: {e}"))?;
        if !codes.is_empty() {
            return Err(format!("Active ECU faults: {}", codes.join(", ")));
        }
        Ok(())
    }

    fn verify_candidate(&mut self, p: &Proposal, ticket: u64) -> Result<(), String> {
        self.trial_gate(p.sd())?;
        let now = self.io.markers.now_micros();
        if p.generation() != self.assist.generation
            || p.review().connection_epoch != self.st.connection_epoch
            || now >= p.review().expires_us
            || p.review().cells.is_empty()
            || !self.authorized(ticket)
        {
            return Err("Approval cancelled, expired or superseded by changes to logging, RAM or the connection. Analyze again.".into());
        }
        let since = p.review().expires_us - assist::APPROVAL_US;
        if self
            .assist
            .rows
            .back()
            .is_none_or(|r| now - r.t_us > MAX_GAP_US)
            || !self.assist.rows.iter().any(|r| r.t_us == since)
        {
            return Err("Live evidence expired".into());
        }
        let mut previous = since;
        for r in self.assist.rows.iter().filter(|r| r.t_us >= since) {
            if r.t_us - previous > MAX_GAP_US {
                return Err("Monitoring gap since review".into());
            }
            p.preflight(r)?;
            previous = r.t_us;
        }
        // Check long flash spans in chunks so a large VE table cannot
        // monopolize the bus and leave a blind interval before the write.
        for (addr, expected) in p.verify_flash() {
            for (i, chunk) in expected.chunks(64).enumerate() {
                if self.io.markers.now_micros() - previous > 100_000 {
                    previous = self.preflight_poll(p, ticket, previous)?;
                }
                let client = self.client.as_mut().ok_or("No ECU")?;
                let actual = client
                    .read_consecutive(addr + 64 * i as u32, chunk.len())
                    .map_err(|e| e.to_string())?;
                if actual != chunk {
                    return Err(format!(
                        "ECU calibration differs from the reviewed image at {addr:#x}"
                    ));
                }
            }
        }
        previous = self.preflight_poll(p, ticket, previous)?;
        self.verify_active_faults(ticket)?;
        previous = self.preflight_poll(p, ticket, previous)?;
        self.pull_trial_ram()?;
        self.trial_table(p, p.original(), true)?;
        self.preflight_poll(p, ticket, previous)?;
        Ok(())
    }

    fn preflight_poll(&mut self, p: &Proposal, ticket: u64, previous: i64) -> Result<i64, String> {
        self.collect();
        self.trial_gate(p.sd())?;
        let now = self.io.markers.now_micros();
        let r = self.assist.rows.back().ok_or("No pre-trial sample")?;
        if p.review().connection_epoch != self.st.connection_epoch
            || self.assist.generation != p.generation()
            || !(1..=MAX_GAP_US).contains(&(r.t_us - previous))
            || now - r.t_us > MAX_GAP_US
            || now >= p.review().expires_us
            || !self.authorized(ticket)
        {
            return Err("Trial cancelled, expired or missing continuous fresh samples during ECU verification".into());
        }
        p.preflight(r)?;
        Ok(r.t_us)
    }

    fn pull_trial_ram(&mut self) -> Result<(), String> {
        if !self.st.connected || self.client.is_none() || self.st.ecu_id != "52125A5007" {
            return Err("Connection lost or ECU changed".into());
        }
        let before = self.rt.pull_seq;
        self.ramtune(RtOp::Init);
        self.publish_ramtune();
        if let Some(msg) = &self.rt.last_error {
            return Err(msg.clone());
        }
        if self.rt.pull_seq <= before
            || !self.rt.directory_verified()
            || !self.rt.for_connection(&self.st)
        {
            return Err("No fresh verified RAM directory".into());
        }
        Ok(())
    }

    fn trial_table(&self, p: &Proposal, expected: &[u8], active: bool) -> Result<(), String> {
        if let Some(msg) = &self.rt.last_error {
            return Err(msg.clone());
        }
        let slot = if active {
            p.slot()
        } else {
            p.slot() & crate::livatune::ADDR_MASK
        };
        if !self.rt.directory_verified()
            || !self.rt.for_connection(&self.st)
            || self.rt.remaining_bytes.is_none()
            || self
                .rt
                .tables
                .iter()
                .any(|t| t.pending() || t.active && t.rom_addr != p.address())
            || !self.rt.tables.iter().any(|t| {
                t.rom_addr == p.address()
                    && t.active == active
                    && t.allocated
                    && t.ram_addr == Some(slot)
                    && t.num_bytes == expected.len()
                    && t.name == p.review().table
                    && t.live.as_deref() == Some(expected)
                    && t.staged.as_deref() == Some(expected)
            })
        {
            return Err(
                "RAM slot, activation or baseline changed. Refresh and review again.".into(),
            );
        }
        Ok(())
    }

    fn replace_trial(
        &mut self,
        p: &Proposal,
        before: &[u8],
        after: &[u8],
        active: bool,
        ticket: Option<u64>,
    ) -> Result<(), String> {
        self.trial_table(p, before, active)?;
        let expected = before.to_vec();
        let updated = after.to_vec();
        let control = self.io.trial_control.clone();
        let markers = self.io.markers.clone();
        let shutdown = self.io.shutdown.clone();
        let latest = self.assist.rows.back().map_or(0, |r| r.t_us);
        let deadline = p.review().expires_us.min(latest + MAX_GAP_US);
        self.ramtune(RtOp::EditCells {
            rom_addr: p.address(),
            edit: Box::new(move |current| {
                if let Some(key) = ticket
                    && (!control.allowed(key)
                        || markers.now_micros() >= deadline
                        || shutdown.load(Ordering::Acquire))
                {
                    return Err(rt_core::Error::Config(
                        "Cancelled or stale before staging".into(),
                    ));
                }
                if current != expected {
                    return Err(rt_core::Error::Config("RAM baseline changed".into()));
                }
                Ok(vec![(0, updated)])
            }),
        });
        self.publish_ramtune();
        self.trial_table(p, after, active)
    }

    pub(super) fn begin_trial(&mut self, p: Proposal, ticket: u64) -> Result<(), String> {
        if self.io.trial.load().blocks_commit() {
            return Err("A trial or RAM recovery is already pending".into());
        }
        self.publish_trial(
            &p,
            Phase::Checking,
            "Checking calibration and active RAM bytes",
            0,
            0,
        );
        if let Err(e) = self.verify_candidate(&p, ticket) {
            self.publish_trial(&p, Phase::Blocked, &e, 0, 0);
            return Err(e);
        }
        let start = self.io.markers.now_micros();
        let result = self.replace_trial(&p, p.original(), p.revised(), true, Some(ticket));
        self.assist.reset();
        if let Err(e) = result {
            self.restore(p, &format!("Trial write failed: {e}"));
            return Err(e);
        }
        self.publish_trial(
            &p,
            Phase::Monitoring,
            "Verified RAM trial. Collect comparable samples or revert.",
            start,
            0,
        );
        self.assist.trial = Some(Trial {
            observed: (0..p.review().cells.len())
                .map(|_| FollowUp::default())
                .collect(),
            p,
            start,
            ticket,
            last_update: start,
            generation: self.assist.generation,
            prev: None,
            validated: 0,
            timeouts: self.st.poll_timeouts,
            dropped: self.st.dropped_samples,
        });
        self.watch_trial();
        if self.assist.trial.is_none() {
            return Err(self.io.trial.load().message.clone());
        }
        Ok(())
    }

    pub(super) fn watch_trial(&mut self) {
        let Some(t) = &mut self.assist.trial else {
            return;
        };
        let now = self.io.markers.now_micros();
        let latest = self.assist.rows.back();
        let reason =
            if !self.st.connected || self.st.connection_epoch != t.p.review().connection_epoch {
                Some("Connection lost")
            } else if !self.io.trial_control.allowed(t.ticket)
                || self.io.shutdown.load(Ordering::Acquire)
            {
                Some("Trial cancelled or policy changed")
            } else if self.assist.generation != t.generation
                || !self.running
                || t.timeouts != self.st.poll_timeouts
                || t.dropped != self.st.dropped_samples
            {
                Some("Polling stopped, timed out or dropped data")
            } else if now - t.start >= TRIAL_US {
                Some("Trial expired without acceptance")
            } else if now - t.prev.as_ref().map_or(t.start, |p| p.t_us) > MAX_GAP_US {
                Some("Stale guard samples")
            } else if let Some(r) = latest
                && t.prev.as_ref().is_none_or(|p| p.t_us != r.t_us)
            {
                t.check(r).err()
            } else {
                None
            };
        if let Some(why) = reason {
            self.revert_trial(why);
        } else if self.io.trial.load().validated != t.validated || now - t.last_update >= 250_000 {
            t.last_update = now;
            let t = self.assist.trial.as_ref().unwrap();
            self.publish_trial(
                &t.p,
                Phase::Monitoring,
                "Follow-up samples checked against the original trims",
                t.start,
                t.validated,
            );
        }
    }

    pub(super) fn revert_trial(&mut self, why: &str) {
        if let Some(t) = self.assist.trial.take() {
            self.restore(t.p, why);
        }
    }

    fn restore(&mut self, p: Proposal, why: &str) {
        self.assist.reset();
        let (phase, message) = match self.restore_verified(&p) {
            Ok(Phase::Restored) => (
                Phase::Restored,
                format!("{why}. Original active RAM bytes verified."),
            ),
            Ok(_) => (
                Phase::Inactive,
                format!(
                    "{why}. Trial table verified inactive. Check the calibration before using RAM again."
                ),
            ),
            Err(err) => (
                Phase::Unverified,
                format!(
                    "{why}. Rollback UNVERIFIED ({err}). Stop testing. Reconnect, refresh RAM in Editor and verify before continuing."
                ),
            ),
        };
        self.publish_trial(&p, phase, message, 0, 0);
        if phase == Phase::Unverified {
            self.assist.uncertain = Some(p);
        }
    }

    /// Read first, even if the cached model already shows the original bytes.
    /// On a new connection allow reconciliation only. No old approval can
    /// write to the new ECU, even when it presents an identical calibration.
    fn restore_verified(&mut self, p: &Proposal) -> Result<Phase, String> {
        if !self.st.connected || self.st.ecu_id != "52125A5007" {
            return Err("Connection lost or changed".into());
        }
        let same = self.st.connection_epoch == p.review().connection_epoch;
        let client = self.client.as_mut().ok_or("Connection unavailable")?;
        if client
            .read_consecutive(assist::CAL_ADDR, assist::CAL_ID.len())
            .map_err(|e| e.to_string())?
            != assist::CAL_ID
        {
            return Err("Calibration ID differs from the trial".into());
        }
        self.pull_trial_ram()?;
        let Some(table) = self
            .rt
            .tables
            .iter()
            .find(|t| t.allocated && t.rom_addr == p.address())
        else {
            return Ok(Phase::Inactive);
        };
        let active = table.active;
        let actual = table
            .live
            .clone()
            .ok_or("Refresh and adopt table definitions in Editor")?;
        self.trial_table(p, &actual, active)?;
        if actual != p.original() {
            if !same {
                return Err("New connection. Manually stop running the trial table from RAM and release it before verifying again".into());
            }
            // The writer verifies deactivation before it changes data.
            // A partial pattern on an active table is not our interrupted
            // write, even if individual bytes look familiar.
            if actual.len() != p.original().len()
                || active && actual != p.revised()
                || actual
                    .iter()
                    .enumerate()
                    .any(|(i, &v)| v != p.original()[i] && v != p.revised()[i])
            {
                return Err(
                    "Unrecognized RAM edits. Inspect the table and resolve it manually".into(),
                );
            }
            self.replace_trial(p, &actual, p.original(), active, None)?;
            self.pull_trial_ram()?;
            self.trial_table(p, p.original(), active)?;
        }
        Ok(if active {
            Phase::Restored
        } else {
            Phase::Inactive
        })
    }

    fn verify_keep(&mut self) -> Result<(), String> {
        let ticket = self.assist.trial.as_ref().ok_or("Trial ended")?.ticket;
        self.verify_active_faults(ticket)?;
        self.collect();
        if self.assist.trial.is_none() {
            return Err("Trial ended during active fault check".into());
        }
        self.pull_trial_ram()?;
        let t = self.assist.trial.as_ref().ok_or("Trial ended")?;
        self.trial_table(&t.p, t.p.revised(), true)?;
        let last = t.prev.as_ref().ok_or("No follow-up samples")?.t_us;
        self.collect();
        self.watch_trial();
        let t = self
            .assist
            .trial
            .as_ref()
            .ok_or("Trial ended during final verification")?;
        if t.prev.as_ref().is_none_or(|r| r.t_us <= last)
            || !self.io.trial.load().ready
            || !self.authorized(t.ticket)
        {
            return Err("No fresh improved observations at acceptance".into());
        }
        Ok(())
    }

    pub(super) fn end_trial(&mut self, id: &str, keep: bool) -> Result<(), String> {
        self.watch_trial();
        let status = self.io.trial.load_full();
        if status.id != id || id.is_empty() {
            return Err("Trial ID does not match".into());
        }
        if keep {
            if !status.ready {
                return Err("Each cell needs improved follow-up trim before acceptance".into());
            }
            if let Err(e) = self.verify_keep() {
                self.revert_trial(&e);
                return Err(e);
            }
            let t = self.assist.trial.take().ok_or("No trial is running")?;
            self.assist.reset();
            self.publish_trial(
                &t.p,
                Phase::Kept,
                "Monitoring ended. Stop logging before Capture RAM & review write.",
                0,
                t.validated,
            );
        } else if let Some(p) = self.assist.uncertain.take() {
            self.restore(p, "Recovery requested");
        } else if self.assist.trial.is_some() {
            self.revert_trial("User requested revert");
        } else if !matches!(
            status.phase,
            Phase::Restored | Phase::Inactive | Phase::Blocked
        ) {
            return Err("No trial is running".into());
        }
        let status = self.io.trial.load();
        if status.phase == Phase::Unverified {
            return Err(status.message.clone());
        }
        Ok(())
    }
}
