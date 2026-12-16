//! Derived wideband channels. Values are observations, never feedback commands.
use arc_swap::ArcSwapOption;
use rt_core::{dynamic_push_v2::binding, params::ParamDef};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Off,
    Left,
    Right,
    MerpLeft,
    MerpRight,
    MerpLambda,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primary {
    Serial,
    Ecu,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Off,
    ClosedLoop,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Setup {
    pub input: Input,
    pub primary: Primary,
    pub target: Target,
    pub points: Vec<[f64; 2]>,
    pub offset: f64,
    pub delay_ms: u64,
    pub tolerance: f64,
    pub stoich: f64,
}
impl Default for Setup {
    fn default() -> Self {
        Self {
            input: Input::Off,
            primary: Primary::Serial,
            target: Target::Off,
            points: Self::lc1(),
            offset: 0.,
            delay_ms: 0,
            tolerance: 0.05,
            stoich: 14.7,
        }
    }
}
impl Setup {
    pub fn lc1() -> Vec<[f64; 2]> {
        vec![[0., 0.5], [5., 22.39 / 14.7]]
    }
    pub fn aem() -> Vec<[f64; 2]> {
        [0.5, 4.5].map(|v| [v, 0.1621 * v + 0.499]).to_vec()
    }
    pub fn validate(&self) -> Result<(), String> {
        if !(2..=16).contains(&self.points.len())
            || self
                .points
                .iter()
                .any(|[v, l]| !(0.0..=5.).contains(v) || !(0.5..=2.).contains(l))
            || self.points.windows(2).any(|p| p[0][0] >= p[1][0])
        {
            return Err("Use 2–16 ascending voltage points (0–5 V), lambda 0.5–2".into());
        }
        if !(-1.0..=1.).contains(&self.offset)
            || !(5.0..=22.).contains(&self.stoich)
            || self.delay_ms > 2000
            || !(0.001..=1.).contains(&self.tolerance)
        {
            return Err("Invalid offset, stoich, delay or tolerance".into());
        }
        Ok(())
    }
    pub fn convert(&self, raw: f64) -> Option<f64> {
        if !(0.0..=5.).contains(&raw) {
            return None;
        }
        let v = raw + self.offset;
        let pair = self
            .points
            .windows(2)
            .find(|p| p[0][0] <= v && v <= p[1][0])?;
        let [[a, x], [b, y]] = [pair[0], pair[1]];
        Some(if v == b {
            y
        } else {
            x + (v - a) / (b - a) * (y - x)
        })
    }
}
#[derive(Default)]
pub struct Control {
    pub active: ArcSwapOption<Run>,
}
pub struct Run {
    pub setup: Setup,
    pub epoch: u64,
    pub scenario: Option<String>,
    pub since: Instant,
    pub latest: ArcSwapOption<(Instant, [f64; 9])>,
}
pub const FIELDS: [(&str, &str); 9] = [
    ("WB Input", "V"),
    ("WB ECU", "lambda"),
    ("WB Measured", "lambda"),
    ("WB Measured AFR", "AFR"),
    ("WB Aligned Target", "lambda"),
    ("WB Error", "lambda"),
    ("WB Error Percent", "%"),
    ("WB Serial Minus ECU", "lambda"),
    ("WB Disagreement", "flag"),
];
pub fn managed(name: &str) -> bool {
    let name = name.strip_prefix("SIM ").unwrap_or(name);
    FIELDS
        .iter()
        .chain(super::wideband::CHANNELS.iter())
        .any(|(s, _)| name.eq_ignore_ascii_case(s))
}
#[derive(Default)]
pub struct Analysis {
    targets: VecDeque<(Instant, f64)>,
}
impl Analysis {
    pub fn observe(
        &mut self,
        now: Instant,
        c: &Setup,
        serial: Option<(Instant, f64)>,
        input: Option<f64>,
        target: Option<f64>,
    ) -> [f64; 9] {
        let mut row = [f64::NAN; 9];
        if let Some(v) = target {
            self.targets.push_back((now, v));
        }
        while self.targets.len() > 8192
            || self
                .targets
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(3))
        {
            self.targets.pop_front();
        }
        let ok = |v: &f64| (0.5..=2.).contains(v);
        let ecu = if c.input == Input::MerpLambda {
            input.filter(ok)
        } else {
            input.and_then(|v| {
                row[0] = v;
                c.convert(v)
            })
        };
        if let Some(v) = ecu {
            row[1] = v;
        }
        let serial = serial.filter(|(t, v)| {
            ok(v)
                && now
                    .checked_duration_since(*t)
                    .is_some_and(|d| d <= Duration::from_millis(500))
        });
        if let (Some((_, s)), Some(e)) = (serial, ecu) {
            row[7] = s - e;
            row[8] = if row[7].abs() > c.tolerance { 1. } else { 0. };
        }
        let Some((stamp, v)) = (match c.primary {
            Primary::Serial => serial,
            Primary::Ecu => ecu.map(|x| (now, x)),
        }) else {
            return row;
        };
        row[2] = v;
        row[3] = v * c.stoich;
        if let Some(at) = stamp.checked_sub(Duration::from_millis(c.delay_ms))
            && let Some(&(t, x)) = self.targets.iter().rev().find(|(t, _)| *t <= at)
            && at.duration_since(t) <= Duration::from_millis(150)
            && ok(&x)
        {
            row[4] = x;
            row[5] = v - x;
            row[6] = 100. * row[5] / x;
        }
        row
    }
}
// Match only known sources. Never reinterpret an arbitrary rawdata column.
pub fn matches_input(d: &ParamDef, input: Input) -> bool {
    let tgv = |addr, name: &str| {
        d.address == addr
            && d.dtype == rt_core::dtype::DType::U8
            && d.name == name
            && d.unit == "V"
            && !d.virtual_src
            && d.formula.apply(0.) == 0.
            && (d.formula.apply(50.) - 1.).abs() < 1e-6
    };
    match input {
        Input::Off => false,
        Input::Left => tgv(0x34, "Tumble Valve Position Sensor Left"),
        Input::Right => tgv(0x33, "Tumble Valve Position Sensor Right"),
        Input::MerpLeft => binding(d).is_some_and(|b| b.id == 42),
        Input::MerpRight => binding(d).is_some_and(|b| b.id == 43),
        Input::MerpLambda => binding(d).is_some_and(|b| b.id == 5),
    }
}
pub fn matches_target(d: &ParamDef, target: Target) -> bool {
    binding(d).is_some_and(|b| matches!((target, b.id), (Target::ClosedLoop, 34)))
}
