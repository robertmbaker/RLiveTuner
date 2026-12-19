use super::{CHANNELS, Wideband};
use crate::wideband_analysis::{
    Analysis, Control, FIELDS, Input, Primary, Run, matches_input, matches_target,
};
use rt_core::{gauges::Dashboard, snapshot::SampleFrame, translator::Translator};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Default)]
pub(crate) struct Columns {
    start: Option<usize>,
    last: Option<Instant>,
    control: Arc<Control>,
    run: Option<Arc<Run>>,
    engine: Analysis,
    input: Option<usize>,
    target: Option<usize>,
    simulated: bool,
    len: usize,
}
impl Columns {
    pub fn new(control: Arc<Control>) -> Self {
        Self {
            control,
            ..Self::default()
        }
    }
    pub fn reset(&mut self) {
        self.engine = Analysis::default();
        self.last = None;
        if let Some(r) = &self.run {
            r.latest.store(None)
        }
    }
    pub fn sync(
        &mut self,
        source: &Wideband,
        tr: &mut Translator,
        st: &rt_core::snapshot::WorkerStatus,
    ) -> bool {
        let mut run = self.control.active.load_full();
        if run.as_ref().is_some_and(|r| {
            !st.connected
                || st.connection_epoch != r.epoch
                || (r.scenario.is_some() && !st.mock_flash_backup)
        }) {
            self.control.active.store(None);
            if source.is_simulated() {
                source.stop()
            }
            run = None;
        }
        let simulated = run.as_ref().is_some_and(|r| r.scenario.is_some());
        let active = run.is_some() || (source.current().is_some() && !source.is_simulated());
        if !active && self.start.is_none() {
            return false;
        }
        let params = &mut tr.set.params;
        let installed = self.start.is_some_and(|i| {
            params.len() == i + self.len
                && params[i..].iter().zip(CHANNELS).all(|(p, (name, _))| {
                    p.def.virtual_src && p.def.name.trim_start_matches("SIM ") == name
                })
        });
        if !installed && !active {
            self.start = None;
            self.last = None;
            return false;
        }
        if installed
            && active
            && match (&self.run, &run) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
        {
            return false;
        }
        self.reset();
        self.run = run;
        self.simulated = simulated;
        if installed {
            params.truncate(self.start.take().unwrap());
        }
        if active {
            if let Some(r) = &self.run {
                let unique = |f: &dyn Fn(&rt_core::params::ParamDef) -> bool| {
                    let mut found = params.iter().enumerate().filter(|(_, p)| f(&p.def));
                    let idx = found.next()?.0;
                    found.next().is_none().then_some(idx)
                };
                self.input = unique(&|d| matches_input(d, r.setup.input));
                self.target = unique(&|d| matches_target(d, r.setup.target));
            }
            self.start = Some(params.len());
            self.len = CHANNELS.len() + if self.run.is_some() { FIELDS.len() } else { 0 };
            for (name, unit) in CHANNELS.into_iter().chain(FIELDS).take(self.len) {
                let label = if simulated {
                    format!("SIM {name}")
                } else {
                    name.into()
                };
                tr.add_broadcast_param(&label, unit);
            }
        }
        tr.replan();
        true
    }
    pub fn contains(&self, i: usize) -> bool {
        self.start.is_some_and(|s| i >= s && i < s + self.len)
    }

    pub(crate) fn assist_wideband_fault(&self, source: &Wideband, frame: &SampleFrame) -> bool {
        let Some(i) = self.start else {
            return false;
        };
        let serial = source.current().is_some();
        let ecu = self
            .run
            .as_ref()
            .is_some_and(|r| r.setup.input != Input::Off);
        let age = frame.values[i + 2];
        self.simulated
            || serial && !(0.0..=250.).contains(&age)
            || self.run.is_some() && !frame.values[i + 5].is_finite()
            || ecu && !frame.values[i + 4].is_finite()
            || serial && ecu && frame.values[i + 11] != 0.
    }
    pub fn merge(
        &mut self,
        source: &Wideband,
        now: Instant,
        frame: &mut SampleFrame,
        gauges: &Mutex<Dashboard>,
    ) {
        let Some(i) = self.start else { return };
        let sample = source.current().and_then(|f| {
            if f.simulated != self.simulated {
                return None;
            }
            let s = f.status.load();
            Some((s.at?, s.sample(now)?))
        });
        let (stamp, values) = sample.map_or((None, [f64::NAN; 3]), |(t, v)| (Some(t), v));
        frame.values[i..i + 3].copy_from_slice(&values);
        if let Some(r) = &self.run {
            let cfg = &r.setup;
            let read = |idx: Option<usize>| {
                idx.and_then(|k| frame.values.get(k).copied())
                    .filter(|x| x.is_finite())
            };
            let mut input = read(self.input);
            let mut target = read(self.target).map(|afr| afr / 14.7);
            if let Some(case) = r.scenario.as_deref() {
                let sec = now.saturating_duration_since(r.since).as_secs_f64();
                let demand = match case {
                    "step" => {
                        if sec % 4. < 2. {
                            1.
                        } else {
                            0.82
                        }
                    }
                    "sweep" | "delayed" => 1. + 0.12 * sec.sin(),
                    _ => 1.,
                };
                target = Some(demand);
                let lambda = if case == "disagreement" { 0.8 } else { demand };
                input = match cfg.input {
                    Input::MerpLambda => Some(lambda),
                    Input::Off => None,
                    _ => Some(5. * (lambda - 0.5) / (22.39 / 14.7 - 0.5)),
                };
            }
            let row = self
                .engine
                .observe(now, cfg, sample.map(|(t, v)| (t, v[0])), input, target);
            frame.values[i + 3..i + self.len].copy_from_slice(&row);
            r.latest.store(Some(Arc::new((now, row))));
            gauges.lock().unwrap().observe_frame(now, |idx| {
                let k = idx.checked_sub(i + 3)?;
                if (2..=6).contains(&k) && cfg.primary == Primary::Serial && stamp == self.last {
                    return None;
                }
                row.get(k).copied()
            });
        }
        // Never count repeated aligned samples towards an alarm debounce.
        if stamp != self.last {
            self.last = stamp;
            gauges
                .lock()
                .unwrap()
                .observe_frame(stamp.unwrap_or(now), |idx| {
                    values.get(idx.checked_sub(i)?).copied()
                });
        }
    }
    pub fn copy_to_display(&self, frame: &SampleFrame, display: &mut SampleFrame) {
        if let Some(i) = self.start {
            display.values[i..i + self.len].copy_from_slice(&frame.values[i..i + self.len]);
        }
    }
}
