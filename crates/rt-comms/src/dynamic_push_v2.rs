use std::time::{Duration, Instant};

use rt_core::dynamic_push_v2::{self as wire, Binding, Layout, Receiver};
use rt_core::error::{Error, Result};
use rt_core::snapshot::{DynamicPushV2Attempt, DynamicPushV2Candidate, DynamicPushV2Status};
use rt_core::translator::Translator;

use crate::ssm_can::SsmCan;

const STALE: Duration = Duration::from_millis(250);
const RENEW: Duration = Duration::from_millis(500);
/// Longest wait between start attempts. Each one pauses polling for about
/// 200 ms and uses up one of the connection's 64 generations.
const MAX_RETRY: Duration = Duration::from_secs(30);
const MAX_SEQUENCE_GAP: Duration = Duration::from_millis(150);
const UPLOAD_TIMEOUT: Duration = Duration::from_millis(150);
// Margin over the modeled 5 ms service period of the one-deep RX mailbox.
// Actual ECU service timing is unmeasured; adapter ACK is not ECU consumption.
const CONTROL_GAP: Duration = Duration::from_millis(10);

#[derive(Clone, Copy)]
struct Lease {
    token: u8,
    next_step: u8,
    tx: Instant,
    commit_sent: Option<Instant>,
}

pub(crate) struct DynamicPushV2 {
    pub status: DynamicPushV2Status,
    /// Catalog of the ECU that last beaconed; control frames echo its key.
    catalog: wire::CatalogId,
    layout: Layout,
    cols: [Option<(usize, Binding)>; wire::MAX_IDS],
    held: [Option<(Instant, f64)>; wire::MAX_IDS],
    decoder: Receiver,
    next_token: u8,
    lease: Option<Lease>,
    release: bool,
    next_attempt: Option<Instant>,
    /// start attempts in a row that the ECU did not answer
    failures: u32,
    last_valid: Option<Instant>,
    upload_started: Option<Instant>,
}

impl Default for DynamicPushV2 {
    fn default() -> Self {
        Self {
            status: DynamicPushV2Status::default(),
            catalog: wire::CatalogId::default(),
            layout: Layout::default(),
            cols: [None; wire::MAX_IDS],
            held: [None; wire::MAX_IDS],
            decoder: Receiver::default(),
            next_token: 0,
            lease: None,
            release: false,
            next_attempt: None,
            failures: 0,
            last_valid: None,
            upload_started: None,
        }
    }
}

impl DynamicPushV2 {
    pub fn selected(&self) -> bool {
        !self.layout.is_empty()
    }

    /// True while the ECU is sending data for this layout.
    pub fn streaming(&self) -> bool {
        self.last_valid.is_some()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn reset_after_link_loss(&mut self) {
        let next_token = self.next_token;
        let diagnostics = std::mem::take(&mut self.status.diagnostics);
        self.reset();
        self.next_token = next_token; // automatic re-identify can reuse the same PHY
        self.status.diagnostics = diagnostics;
    }

    pub fn configure(&mut self, channels: Vec<(String, u8)>, tr: &mut Translator) -> Result<()> {
        if channels == self.status.selected {
            return Ok(());
        }
        let (mut fast, mut slow) = (0, 0);
        let mut cols = [None; wire::MAX_IDS];
        for (name, rate) in &channels {
            let col = tr
                .column_of(name)
                .filter(|&i| tr.set.params[i].def.name == *name)
                .ok_or_else(|| Error::Config(format!("unknown logger parameter: {name}")))?;
            let bind =
                wire::binding_for(self.catalog, &tr.set.params[col].def).ok_or_else(|| {
                    Error::Config(format!("{name} is Poll/Derived, not in this catalog"))
                })?;
            let i = usize::from(bind.id - 1);
            if cols[i].replace((col, bind)).is_some() {
                return Err(Error::Config("duplicate push v2 signal".into()));
            }
            match rate {
                100 => fast |= 1 << i,
                20 => slow |= 1 << i,
                _ => return Err(Error::Config("push v2 rate must be 100 or 20 Hz".into())),
            }
        }
        let max_fast = self.status.max_fast;
        self.layout = Layout::with_max_fast(fast, slow, max_fast).ok_or_else(|| {
            Error::Config(format!(
                "this ECU's Push limits are {max_fast} at 100 Hz and {} at 20 Hz",
                wire::MAX_SLOW
            ))
        })?;
        self.cols = cols;
        self.status.selected = channels;
        for (i, _) in self.cols.into_iter().flatten() {
            tr.set.params[i].enabled = true;
        }
        tr.replan();
        self.invalidate();
        Ok(())
    }

    pub fn invalidate(&mut self) {
        self.release = self.lease.is_some();
        // Ended on purpose: the coming RELEASE is not a failed attempt.
        if let Some(lease) = &mut self.lease {
            lease.commit_sent = None;
        }
        self.upload_started = None;
        self.held.fill(None);
        self.decoder = Receiver::default();
        self.last_valid = None;
        self.failures = 0;
        self.status.active = false;
        self.status.fresh.clear();
        self.status.error = None;
    }

    fn record_error(&mut self, detail: String) {
        if self.status.error.as_deref() != Some(&detail) {
            log::warn!("dynamic push v2: {detail}");
        }
        self.status.error = Some(detail);
    }

    pub fn drive(&mut self, client: &mut SsmCan, running: bool, now: Instant) {
        let desired = running && self.status.capable && self.selected();
        if let Some(mut lease) = self.lease {
            let no_confirmation = self.last_valid.is_none()
                && lease
                    .commit_sent
                    .is_some_and(|t| now.duration_since(t) >= MAX_SEQUENCE_GAP);
            let upload_timeout = lease.commit_sent.is_none()
                && self
                    .upload_started
                    .is_some_and(|t| now.duration_since(t) >= UPLOAD_TIMEOUT);
            if !desired || self.release || no_confirmation || upload_timeout {
                let result =
                    client.send_push_v2(wire::control_in(self.catalog, wire::RELEASE, lease.token));
                if no_confirmation {
                    self.status.diagnostics.last_confirmation_timeout =
                        self.status.diagnostics.latest_attempt.clone();
                    self.record_error(format!(
                        "COMMIT confirmation: no valid data within {} ms",
                        MAX_SEQUENCE_GAP.as_millis()
                    ));
                } else if upload_timeout {
                    self.record_error(format!(
                        "upload: COMMIT not sent within {} ms",
                        UPLOAD_TIMEOUT.as_millis()
                    ));
                }
                if let Err(e) = result {
                    let detail = match self.status.error.as_deref() {
                        Some(cause) => format!("{cause}; RELEASE transmit: {e}"),
                        None => format!("RELEASE transmit: {e}"),
                    };
                    self.record_error(detail);
                }
                self.lease = None;
                self.release = false;
                let retry_delay = if no_confirmation || upload_timeout {
                    let wait = RENEW * (1 << self.failures.min(6));
                    self.failures += 1;
                    wait.min(MAX_RETRY)
                } else {
                    CONTROL_GAP
                };
                self.next_attempt = Some(Instant::now().max(now) + retry_delay);
                return;
            }
            if lease.next_step < 6 {
                // One wire command at a time; do not assume a 1 ms firmware task.
                if now.duration_since(lease.tx) < CONTROL_GAP {
                    return;
                }
                let step = lease.next_step;
                let dispatched = Instant::now();
                if step == 5 {
                    lease.commit_sent = Some(dispatched);
                }
                let result =
                    client.send_push_v2(self.layout.request_in(self.catalog, lease.token, step));
                lease.tx = Instant::now(); // pace from adapter acknowledgement, not dispatch
                self.note_upload_result(result.is_ok(), step, dispatched, lease.tx);
                lease.next_step += 1;
                self.lease = Some(lease);
                if let Err(e) = result {
                    let phase = if step == 5 {
                        "COMMIT".into()
                    } else {
                        format!("CHUNK {}", step - 1)
                    };
                    self.record_error(format!("{phase} transmit: {e}"));
                    self.release = true;
                }
            } else if self.last_valid.is_some() && now.duration_since(lease.tx) >= RENEW {
                if let Err(e) =
                    client.send_push_v2(wire::control_in(self.catalog, wire::RENEW, lease.token))
                {
                    self.record_error(format!("RENEW transmit: {e}"));
                }
                lease.tx = Instant::now();
                self.lease = Some(lease);
            }
            return;
        }
        if !desired || self.next_attempt.is_some_and(|t| now < t) {
            return;
        }
        if self.next_token == wire::MAX_GENERATIONS {
            self.status.error =
                Some("push generation space exhausted; reconnect before restarting push".into());
            return;
        }
        let token = self.next_token;
        self.next_token += 1;
        self.status.diagnostics.latest_attempt = Some(DynamicPushV2Attempt {
            generation: token,
            ..Default::default()
        });
        let dispatched = Instant::now();
        self.upload_started = Some(dispatched);
        let result = client.send_push_v2(self.layout.request_in(self.catalog, token, 0));
        let completed = Instant::now();
        self.note_upload_result(result.is_ok(), 0, dispatched, completed);
        self.lease = Some(Lease {
            token,
            next_step: 1,
            tx: completed,
            commit_sent: None,
        });
        self.release = result.is_err();
        if let Err(e) = result {
            self.record_error(format!("BEGIN transmit: {e}"));
        }
    }

    fn note_upload_result(&mut self, ok: bool, step: u8, sent: Instant, done: Instant) {
        if let Some(attempt) = &mut self.status.diagnostics.latest_attempt {
            attempt.upload_elapsed_ms = done
                .duration_since(self.upload_started.unwrap_or(sent))
                .as_millis() as u64;
            attempt.upload_adapter_acks += u8::from(ok);
            if step == 5 && ok {
                attempt.commit_adapter_ack_ms = Some(done.duration_since(sent).as_millis() as u64);
            }
        }
    }

    /// Give raw receive and staged controls priority while this attempt is in flight,
    /// including a pending RELEASE after a transmit error. The worker calls `drive`
    /// before deciding whether to start A8.
    pub fn negotiating(&self) -> bool {
        self.last_valid.is_none() && self.lease.is_some()
    }

    fn confirmation_pending(&self) -> bool {
        !self.release && self.negotiating() && self.lease.is_some_and(|l| l.commit_sent.is_some())
    }

    fn note_reject(&mut self, reason: &'static str) {
        if let Some(attempt) = &mut self.status.diagnostics.latest_attempt {
            *attempt.rejects.entry(reason).or_default() += 1;
        }
    }

    // A different ECU must never receive a release for the previous lease.
    // Preserve ordinary Poll channels and the generation counter.
    fn drop_catalog_selection(&mut self) {
        self.lease = None;
        self.layout = Layout::default();
        self.cols.fill(None);
        self.status.selected.clear();
        self.invalidate();
    }

    /// The ECU announces Push v2 and is not sending: adopt its channels, or
    /// drop the selection if its catalog is not ours.
    fn idle_beacon(&mut self, catalog_matches: bool, tr: &Translator) {
        let was_capable = self.status.capable;
        self.status.catalog_mismatch = !catalog_matches;
        self.status.capable = catalog_matches;
        if !catalog_matches {
            self.status.diagnostics.mismatched_capabilities += 1;
            self.status.available.clear();
            self.drop_catalog_selection();
            return;
        }
        self.status.diagnostics.matching_capabilities += 1;
        if self.confirmation_pending()
            && let Some(attempt) = &mut self.status.diagnostics.latest_attempt
        {
            attempt.idle_beacons_while_confirming += 1;
        }
        if !was_capable {
            self.status.available = tr
                .set
                .params
                .iter()
                .filter_map(|p| {
                    wire::binding_for(self.catalog, &p.def)
                        .map(|bind| (p.def.name.clone(), bind.id))
                })
                .collect();
        }
        // An idle beacon after confirmation means the ECU reset or
        // expired. Renew with a new token; do not admit stale frames.
        if self.last_valid.is_some() {
            self.invalidate();
        }
    }

    /// Count a frame of the older Push v1 firmware.
    fn note_v1_frame(&mut self, idle: bool, running: bool) {
        let confirming = running && self.confirmation_pending();
        let diag = &mut self.status.diagnostics;
        if idle {
            diag.v1_idle_beacons += 1;
        } else {
            diag.v1_sample_shapes += 1;
        }
        if confirming && let Some(attempt) = &mut diag.latest_attempt {
            if idle {
                attempt.v1_idle_beacons_while_confirming += 1;
            } else {
                attempt.v1_sample_shapes_while_confirming += 1;
            }
        }
    }

    /// Record a frame shaped like a v2 sample. False when it came too late to
    /// confirm the upload.
    fn note_candidate(
        &mut self,
        lease: Lease,
        received: wire::SampleMetadata,
        frame: &[u8],
        now: Instant,
    ) -> bool {
        let glimpse = DynamicPushV2Candidate {
            expected_generation: lease.token,
            received,
        };
        if let Some(attempt) = &mut self.status.diagnostics.latest_attempt
            && received.generation != lease.token
        {
            attempt.first_generation_mismatch.get_or_insert(glimpse);
        }
        if self.last_valid.is_some() {
            return true;
        }
        let Some(sent) = lease.commit_sent else {
            return false;
        };
        let elapsed = now.duration_since(sent);
        if let Some(attempt) = &mut self.status.diagnostics.latest_attempt {
            attempt.v2_candidates_while_confirming += 1;
            attempt.first_candidate.get_or_insert(glimpse);
            attempt
                .first_candidate_after_commit_ms
                .get_or_insert(elapsed.as_millis() as u64);
        }
        if elapsed < MAX_SEQUENCE_GAP {
            return true;
        }
        // Classify a late candidate without letting it arm the real decoder.
        let reason = Receiver::default()
            .receive_result(self.layout, lease.token, frame)
            .err()
            .map_or("confirmation_deadline", wire::SampleReject::label);
        self.note_reject(reason);
        false
    }

    /// Take in one 0x643 frame. Returns the columns a valid sample updates.
    pub fn receive(
        &mut self,
        frame: &[u8],
        running: bool,
        now: Instant,
        tr: &Translator,
    ) -> Option<[(usize, f64); 3]> {
        self.status.diagnostics.raw_643 += 1;
        use wire::SharedDataKind::*;
        let kind = wire::classify_shared_data(frame);
        match kind {
            V2Idle { catalog, max_fast } => {
                let first_match = !self.status.capable || catalog != Some(self.catalog);
                if catalog.is_none() && !self.status.catalog_mismatch {
                    log::warn!("Unrecognized Push v2 beacon {frame:02X?}");
                }
                // The beacon names the ECU's catalog; adopt it before any
                // control frame goes out, and flag unknown keys as mismatch.
                if let Some(c) = catalog.filter(|c| *c != self.catalog) {
                    self.status.capable = false;
                    self.drop_catalog_selection();
                    self.catalog = c;
                }
                if self.status.max_fast != max_fast {
                    self.status.max_fast = max_fast;
                    self.drop_catalog_selection();
                }
                self.idle_beacon(catalog.is_some(), tr);
                if first_match && let Some(id) = catalog {
                    log::info!(
                        "Push v2 catalog {id:?} ({:08X}), {} matching logger channels, {max_fast} at 100 Hz",
                        u32::from_be_bytes(id.key()),
                        self.status.available.len()
                    );
                }
                return None;
            }
            V1Idle | V1Sample => {
                self.note_v1_frame(kind == V1Idle, running);
                return None;
            }
            V2Candidate(_) => self.status.diagnostics.v2_candidate_shapes += 1,
            InvalidLength | OutsideV2Index => self.status.diagnostics.unclassified_643 += 1,
        }
        if !running || !self.status.capable || self.release {
            return None;
        }
        if self.sequence_timed_out(now) {
            self.note_reject("sequence_gap");
            self.invalidate();
            return None;
        }
        let lease = self.lease.filter(|lease| lease.next_step == 6)?;
        let V2Candidate(received) = kind else {
            self.note_reject(if kind == InvalidLength {
                "length"
            } else {
                "outside_v2_index"
            });
            return None;
        };
        if !self.note_candidate(lease, received, frame, now) {
            return None;
        }
        let data = match self.decoder.receive_result(self.layout, lease.token, frame) {
            Ok(data) => data,
            Err(reason) => {
                self.note_reject(reason.label());
                return None;
            }
        };
        self.last_valid = Some(now);
        self.failures = 0;
        self.status.frames += 1;
        self.status.error = None;
        let mut updates = [(usize::MAX, f64::NAN); 3];
        for (row, (id, raw)) in updates.iter_mut().zip(data.into_iter().flatten()) {
            let i = usize::from(id - 1);
            let (col, bind) = self.cols[i].expect("fragment in current layout");
            let value = bind.decode(raw);
            self.held[i] = value.is_finite().then_some((now, value));
            if tr.set.params[col].enabled {
                *row = (col, value);
            }
        }
        Some(updates)
    }

    fn sequence_timed_out(&self, now: Instant) -> bool {
        self.last_valid
            .is_some_and(|t| now.duration_since(t) >= MAX_SEQUENCE_GAP)
    }

    pub fn update_status(&mut self, tr: &Translator, now: Instant) {
        if self.sequence_timed_out(now) {
            self.invalidate();
        }
        self.status.active = self.last_valid.is_some();
        self.status.fresh.clear();
        for (col, _) in self.fresh(tr, now) {
            self.status.fresh.push(tr.set.params[col].def.name.clone());
        }
    }

    pub fn fresh(&self, tr: &Translator, now: Instant) -> Vec<(usize, f64)> {
        self.cols
            .iter()
            .zip(self.held.iter().copied())
            .filter_map(|(col, value)| {
                let (i, _) = (*col)?;
                let (t, v) = value?;
                (tr.set.params[i].enabled && now.duration_since(t) < STALE).then_some((i, v))
            })
            .collect()
    }
}

/// The recording row represents only this fragment, not held dashboard values.
pub(crate) fn sparse_row(
    updates: [(usize, f64); 3],
    t_micros: i64,
    width: usize,
) -> Option<rt_core::snapshot::SampleFrame> {
    if updates.iter().all(|&(i, _)| i == usize::MAX) {
        return None;
    }
    let mut values = vec![f64::NAN; width].into_boxed_slice();
    for (i, v) in updates {
        if i != usize::MAX {
            values[i] = v;
        }
    }
    Some(rt_core::snapshot::SampleFrame { t_micros, values })
}

#[cfg(test)]
#[path = "dynamic_push_v2_tests.rs"]
mod tests;
