//! Live gauge configuration and alarm state. Feed only actual observations, not display caches.
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

pub const MAX_GAUGES: usize = 64;
pub const STALE_AFTER: Duration = Duration::from_millis(500);
const ALERT_LIFETIME: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gauge {
    pub channel: String,
    pub unit: String,
    pub min: f64,
    pub max: f64,
    pub low_warning: Option<f64>,
    pub low_critical: Option<f64>,
    pub high_warning: Option<f64>,
    pub high_critical: Option<f64>,
    #[serde(default)]
    pub hysteresis: f64,
    #[serde(default = "default_debounce")]
    pub debounce_ms: u64,
    #[serde(default)]
    pub audible: bool,
}

fn default_debounce() -> u64 {
    200
}

impl Default for Gauge {
    fn default() -> Self {
        Self {
            channel: String::new(),
            unit: String::new(),
            min: 0.,
            max: 100.,
            low_warning: None,
            low_critical: None,
            high_warning: None,
            high_critical: None,
            hysteresis: 0.,
            debounce_ms: default_debounce(),
            audible: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GaugeConfig {
    pub gauges: Vec<Gauge>,
    #[serde(default)]
    pub muted: bool,
}

impl GaugeConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.gauges.len() > MAX_GAUGES {
            return Err(format!("At most {MAX_GAUGES} gauges are allowed"));
        }
        let mut seen = HashSet::new();
        for g in &self.gauges {
            let problem = if g.channel.trim().is_empty()
                || g.channel.len() > 512
                || g.unit.len() > 128
                || g.channel
                    .chars()
                    .chain(g.unit.chars())
                    .any(char::is_control)
            {
                "invalid channel or unit"
            } else if !seen.insert((&g.channel, &g.unit)) {
                "duplicate channel and unit"
            } else if !(g.max - g.min).is_finite() || g.min >= g.max {
                "gauge range must be finite and increasing"
            } else if !g.hysteresis.is_finite() || g.hysteresis < 0.0 || g.debounce_ms > 60_000 {
                "hysteresis must be finite and non-negative; debounce must be 0–60000 ms"
            } else if g.audible && g.low_critical.is_none() && g.high_critical.is_none() {
                "audible alert requires a critical threshold"
            } else {
                let mut previous = None;
                for bound in [
                    g.low_critical,
                    g.low_warning,
                    g.high_warning,
                    g.high_critical,
                ]
                .into_iter()
                .flatten()
                {
                    if !bound.is_finite() || previous.is_some_and(|p| p >= bound) {
                        return Err(format!(
                            "{}: thresholds must be finite and strictly increasing",
                            g.channel
                        ));
                    }
                    previous = Some(bound);
                }
                let low_exit = g.low_critical.map(|x| x + g.hysteresis);
                let high_exit = g.high_critical.map(|x| x - g.hysteresis);
                if low_exit.is_some_and(|x| !x.is_finite())
                    || high_exit.is_some_and(|x| !x.is_finite())
                    || low_exit.zip(high_exit).is_some_and(|(lo, hi)| lo >= hi)
                {
                    "hysteresis must leave room to re-arm between critical zones"
                } else {
                    continue;
                }
            };
            return Err(format!("{}: {problem}", g.channel));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    Normal,
    Warning,
    Critical,
}

#[derive(Clone, Debug, Serialize)]
pub struct Reading {
    pub logging: bool,
    pub value: Option<f64>,
    pub zone: Option<Zone>,
    pub alarm_active: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Low,
    High,
}

impl Gauge {
    pub fn has_limits(&self) -> bool {
        [
            self.low_critical,
            self.low_warning,
            self.high_warning,
            self.high_critical,
        ]
        .iter()
        .any(Option::is_some)
    }

    fn critical(&self, value: f64) -> Option<Side> {
        if self.low_critical.is_some_and(|b| value <= b) {
            Some(Side::Low)
        } else if self.high_critical.is_some_and(|b| value >= b) {
            Some(Side::High)
        } else {
            None
        }
    }

    pub fn zone(&self, value: f64) -> Zone {
        if self.critical(value).is_some() {
            Zone::Critical
        } else if self.low_warning.is_some_and(|b| value <= b)
            || self.high_warning.is_some_and(|b| value >= b)
        {
            Zone::Warning
        } else {
            Zone::Normal
        }
    }
}

#[derive(Clone, Default)]
struct State {
    sample: Option<(Instant, f64)>,
    candidate: Option<(Instant, Side)>,
    active: Option<Side>,
    pending: Option<Instant>,
}

impl State {
    fn invalidate_sample(&mut self) {
        // Lost data breaks debounce and cancels pending playback, but
        // is not evidence that a previously confirmed excursion cleared.
        self.sample = None;
        self.candidate = None;
        self.pending = None;
    }

    fn reading(&self, now: Instant) -> Option<f64> {
        self.sample
            .filter(|(t, _)| now.saturating_duration_since(*t) <= STALE_AFTER)
            .map(|(_, v)| v)
    }
}

#[derive(Default)]
pub struct Dashboard {
    config: GaugeConfig,
    channels: Vec<(String, String)>,
    enabled: Vec<bool>,
    choices: Vec<(String, String)>,
    bindings: Vec<Option<usize>>,
    states: Vec<State>,
}

impl Dashboard {
    pub fn config(&self) -> &GaugeConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: GaugeConfig) {
        if self.config == config {
            return;
        }
        let states = config
            .gauges
            .iter()
            .map(|g| {
                let mut state = self
                    .config
                    .gauges
                    .iter()
                    .position(|old| old == g)
                    .map(|i| self.states[i].clone())
                    .unwrap_or_default();
                state.pending = None;
                state
            })
            .collect();
        self.config = config;
        self.states = states;
        self.bindings = self.config.gauges.iter().map(|g| self.binding(g)).collect();
    }

    fn binding(&self, gauge: &Gauge) -> Option<usize> {
        let mut matches = self
            .channels
            .iter()
            .enumerate()
            .filter(|(_, (name, unit))| name == &gauge.channel && unit == &gauge.unit);
        let (index, _) = matches.next()?;
        (matches.next().is_none() && self.enabled.get(index) == Some(&true)).then_some(index)
    }

    pub fn is_logged(&self, gauge: &Gauge) -> bool {
        self.binding(gauge).is_some()
    }

    /// Which columns are being logged, current even while stopped.
    pub fn enabled(&self) -> &[bool] {
        &self.enabled
    }

    pub fn choices(&self) -> &[(String, String)] {
        &self.choices
    }

    pub fn set_channels(&mut self, channels: &[(String, String)], enabled: &[bool]) {
        if self.channels != channels {
            self.clear();
        }
        self.channels = channels.to_vec();
        self.enabled = enabled.to_vec();
        let mut counts = HashMap::new();
        for key in channels {
            *counts.entry(key).or_insert(0usize) += 1;
        }
        self.choices = channels
            .iter()
            .zip(enabled)
            .filter(|&(key, &enabled)| enabled && counts[key] == 1)
            .map(|(key, _)| key.clone())
            .collect();
        let bindings: Vec<_> = self.config.gauges.iter().map(|g| self.binding(g)).collect();
        for (i, new) in bindings.iter().enumerate() {
            if self.bindings[i] != *new {
                self.states[i] = State::default();
            }
        }
        self.bindings = bindings;
    }

    pub fn clear(&mut self) {
        self.states.fill(State::default());
    }

    pub fn observe(&mut self, index: usize, value: f64, now: Instant) {
        self.observe_frame(now, |i| (i == index).then_some(value));
    }

    /// `None` means the source did not report this channel in this frame;
    /// `Some(NaN)` means a reported missing/invalid value, breaking continuity.
    pub fn observe_frame(&mut self, now: Instant, mut value_at: impl FnMut(usize) -> Option<f64>) {
        for ((index, g), state) in self
            .bindings
            .iter()
            .zip(&self.config.gauges)
            .zip(&mut self.states)
        {
            let Some(value) = index.and_then(&mut value_at) else {
                continue;
            };
            if state.reading(now).is_none() {
                state.invalidate_sample();
            }
            if !value.is_finite() {
                state.invalidate_sample();
                continue;
            }
            if state.sample.is_some_and(|(prior, _)| prior >= now) {
                continue;
            }
            state.sample = Some((now, value));
            let side = g.critical(value);
            if side != state.active {
                state.pending = None;
            }
            if state.active.is_some_and(|s| match s {
                Side::Low => value > g.low_critical.unwrap() + g.hysteresis,
                Side::High => value < g.high_critical.unwrap() - g.hysteresis,
            }) {
                state.active = None;
            }
            if state.active.is_some() {
                continue;
            }
            let Some(side) = side else {
                state.candidate = None;
                continue;
            };
            if !state.candidate.is_some_and(|(_, old)| old == side) {
                state.candidate = Some((now, side));
            }
            if now.duration_since(state.candidate.unwrap().0)
                >= Duration::from_millis(g.debounce_ms)
            {
                state.active = Some(side);
                state.candidate = None;
                state.pending = (g.audible && !self.config.muted).then_some(now);
            }
        }
    }

    pub fn readings(&self, now: Instant) -> Vec<Reading> {
        self.config
            .gauges
            .iter()
            .zip(&self.states)
            .zip(&self.bindings)
            .map(|((g, state), b)| {
                let value = state.reading(now);
                Reading {
                    logging: b.is_some(),
                    value,
                    zone: value.map(|v| g.zone(v)),
                    alarm_active: value.is_some() && state.active.is_some(),
                }
            })
            .collect()
    }

    /// Coalesce simultaneous alarms. No backlog survives a delayed UI frame.
    pub fn take_alert(&mut self, now: Instant) -> bool {
        let mut play = false;
        for state in &mut self.states {
            if state
                .pending
                .take()
                .is_some_and(|t| now.saturating_duration_since(t) <= ALERT_LIFETIME)
                && state.reading(now).is_some()
            {
                play = true;
            }
        }
        play
    }
}
