//! A channel is usable only when both its meaning and its units are known.
//! Prefer the high-resolution RomRaider channel over the standard SSM fallback.

use serde::Serialize;
use std::ops::Index;

macro_rules! signals {
    ($($key:ident: $kind:ident => [$($name:literal),+]),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Signal { $($key),+ }
        impl Signal {
            pub const ALL: &[Self] = &[$(Self::$key),+];
            pub fn names(self) -> &'static [&'static str] {
                match self { $(Self::$key => &[$($name),+]),+ }
            }
            fn kind(self) -> Unit { match self { $(Self::$key => Unit::$kind),+ } }
        }
    }
}

signals! {
    Rpm: Rpm => ["Engine Speed", "RPM"],
    Coolant: Temperature => ["Coolant Temperature", "CLT"],
    Iat: Temperature => ["Intake Air Temperature", "IAT"],
    Battery: Volts => ["Battery Voltage", "Volts"],
    Speed: Speed => ["Vehicle Speed", "Speed"],
    Throttle: Percent => ["Throttle Plate Opening Angle (4-byte)*", "Throttle Opening Angle", "TPS"],
    Load: Load => ["Engine Load (4-Byte)*", "Engine Load (2-byte)**", "Engine Load (Calculated)"],
    MafV: Volts => ["Mass Airflow Sensor Voltage", "MAF Voltage"],
    Airflow: Airflow => ["Mass Airflow", "MAF"],
    Mode: Status => ["CL/OL Fueling*", "CL/OL Fueling"],
    Short: Percent => ["A/F Correction #1 (4-byte)*","A/F Correction #1 (2-byte)**","A/F Correction #1 (Direct)*","A/F Correction #1", "STFT"],
    // The reviewed A2TB current-learning binding is the U16 at FF703C.
    // The logger also offers an unverified, differently addressed float.
    Long: Percent => ["A/F Learning #1 (2-byte)**","A/F Learning #1 (4-byte)*","A/F Learning #1 (Current)*","A/F Learning #1", "LTFT"],
    Front: Front => ["A/F Sensor #1 (4-byte)*","A/F Sensor #1 (2-byte)**","A/F Sensor #1"],
    Feedback: Degrees => ["Feedback Knock Correction (4-byte)*","Feedback Knock Correction (1-byte)**","Feedback Knock Correction*","Feedback Knock Correction", "FBKC"],
    Learned: Degrees => ["Fine Learning Knock Correction (4-byte)*","Fine Learning Knock Correction (1-byte)**","Fine Learning Knock Correction*","Fine Learning Knock Correction", "FLKC"],
    Iam: Multiplier => ["IAM (4-byte)*", "IAM (1-byte)**","IAM", "DAM"],
    Timing: Degrees => ["Ignition Total Timing", "Ignition Timing"],
    Pulse: Ms => ["Fuel Injector #1 Pulse Width (4-byte)*","Fuel Injector #1 Pulse Width","InjectorPulseWidth"],
    Latency: Ms => ["Fuel Injector #1 Latency (4-byte)*"],
    Duty: Percent => ["Injector Duty Cycle"],
    Absolute: Absolute => ["Manifold Absolute Pressure (4-byte)*","Manifold Absolute Pressure (2-byte)**","Manifold Absolute Pressure","MAP"],
    Boost: Relative => ["Manifold Relative Pressure (4-byte)*","Manifold Relative Pressure","MapRel_Avg","Boost"],
    BoostTarget: Relative => ["Target Boost Relative (4-byte)*","Target Boost Relative"],
    BoostError: Pressure => ["Boost Error*","Boost Error"],
    Gear: Gear => ["Gear (Calculated)*", "Gear Position","Gear"],
    Wastegate: Percent => ["Primary Wastegate Duty Cycle","WastegateDuty"],
    TurboI: Percent => ["Turbo Dynamics Integral (4-byte)*"],
    TurboP: Percent => ["Turbo Dynamics Proportional (4-byte)*"],
    Wb: Lambda => ["WB Measured","External Wideband Lambda","Wideband Lambda"],
    SerialLambda: Lambda => ["External Wideband Lambda"],
    EcuLambda: Lambda => ["WB ECU"],
    SerialAge: Ms => ["External Wideband Age"],
    Aligned: Lambda => ["WB Aligned Target"],
    Disagree: Flag => ["WB Disagreement"],
    FinalBase: Lambda => ["Final Fueling Base (4-byte)*","Final Fueling Base (2-byte)*"],
    ClosedTarget: Front => ["Closed Loop Fueling Target (4-byte)*","Closed Loop Fueling Target (2-byte)*"],
    AirMode: Raw => ["MerpMod SD Mode Switch"],
    Blend: Raw => ["MerpMod Map Blending Ratio"],
    Ethanol: Raw => ["Merpmod Trigger Raw Ethanol Value"],
    Ve: Ve => ["MerpMod SD Volumetric Efficiency"],
    SdBlend: Ratio => ["MerpMod SD Blending Ratio"],
    TipIn: Percent => ["Tip-in Throttle*"],
    CamLeft: Degrees => ["Intake VVT Advance Angle Left","VVT_L"],
    CamRight: Degrees => ["Intake VVT Advance Angle Right","VVT_R"],
}

enum Unit {
    Rpm,
    Temperature,
    Volts,
    Speed,
    Percent,
    Load,
    Airflow,
    Status,
    Front,
    Degrees,
    Multiplier,
    Ms,
    Absolute,
    Relative,
    Pressure,
    Gear,
    Lambda,
    Flag,
    Raw,
    Ve,
    Ratio,
}

#[derive(Clone, Copy, Debug)]
struct Binding {
    column: usize,
    gain: f64,
    offset: f64,
}

impl Unit {
    fn convert(&self, unit: &str) -> Option<(f64, f64)> {
        use Unit::*;
        let u = unit.trim().to_ascii_lowercase();
        let scale = match (self, u.as_str()) {
            (Temperature, "°f" | "f") => return Some((5. / 9., -32. * 5. / 9.)),
            (Speed, "mph") => 1.609344,
            (Front, "estimated afr") => 1. / 14.7,
            (Absolute | Relative | Pressure, _) => {
                let suffix = match self {
                    Absolute => " absolute",
                    Relative => " relative",
                    _ => "",
                };
                match u.strip_suffix(suffix).unwrap_or(&u) {
                    "psi" => 1.,
                    "kpa" => 0.145037738,
                    "bar" => 14.5037738,
                    "mmhg" => 0.01933677,
                    _ => return None,
                }
            }
            (Rpm, "rpm")
            | (Temperature, "c" | "°c")
            | (Volts, "v")
            | (Speed, "km/h" | "kph")
            | (Percent, "%" | "absolute %")
            | (Load, "g/rev")
            | (Airflow, "g/s")
            | (Status, "status")
            | (Front | Lambda, "lambda")
            | (Degrees, "°" | "degrees" | "deg")
            | (Multiplier, "multiplier")
            | (Ms, "ms")
            | (Gear, "gear" | "position")
            | (Flag, "flag")
            | (Raw, "rawdata")
            | (Ve, "ve")
            | (Ratio, "ratio") => 1.,
            _ => return None,
        };
        Some((scale, 0.))
    }
}

const N: usize = Signal::ALL.len();

#[derive(Debug, Clone)]
pub struct Layout([Option<Binding>; N]);

impl Layout {
    pub fn new(columns: &[(String, String)]) -> Self {
        Self::selected(columns, |_| true)
    }

    pub fn selected(columns: &[(String, String)], enabled: impl Fn(usize) -> bool) -> Self {
        let mut bindings = [None; N];
        for &signal in Signal::ALL {
            for alias in signal.names() {
                let mut matches = columns.iter().enumerate().filter(|(i, (name, _))| {
                    name.trim().eq_ignore_ascii_case(alias) && enabled(*i)
                });
                let Some((column, (_, unit))) = matches.next() else {
                    continue;
                };
                if matches.next().is_some() {
                    break;
                }
                if let Some((gain, offset)) = signal.kind().convert(unit) {
                    bindings[signal as usize] = Some(Binding {
                        column,
                        gain,
                        offset,
                    });
                    break;
                }
            }
        }
        Self(bindings)
    }

    pub fn index(&self, signal: Signal) -> Option<usize> {
        self.0[signal as usize].map(|b| b.column)
    }

    /// No carry-forward. A sparse row cannot manufacture a simultaneous observation.
    pub fn sample(&self, t_us: i64, value: impl Fn(usize) -> Option<f64>) -> Sample {
        let mut row = Sample::empty(t_us);
        for (i, binding) in self.0.iter().enumerate() {
            if let Some(b) = binding
                && let Some(v) = value(b.column)
                && v.is_finite()
            {
                let scaled = v * b.gain + b.offset;
                if scaled.is_finite() {
                    row.values[i] = scaled;
                }
            }
        }
        row
    }
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub t_us: i64,
    pub active_fault: bool,
    pub wideband_fault: bool,
    values: [f64; N],
}

impl Sample {
    pub fn empty(t_us: i64) -> Self {
        Self {
            t_us,
            active_fault: false,
            wideband_fault: false,
            values: [f64::NAN; N],
        }
    }
    pub fn has(&self, s: Signal) -> bool {
        self[s].is_finite()
    }
    #[cfg(test)]
    pub(super) fn set(&mut self, s: Signal, v: f64) {
        self.values[s as usize] = v;
    }
}

impl Index<Signal> for Sample {
    type Output = f64;
    fn index(&self, s: Signal) -> &f64 {
        &self.values[s as usize]
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Profile {
    pub name: String,
    pub stage: &'static str,
    pub notes: &'static str,
    pub params: Vec<String>,
    pub missing: Vec<&'static str>,
}

use Signal::*;
const CORE: &[Signal] = &[Rpm, Coolant, Iat, Throttle, Load, Feedback, Learned, Iam];
const FUEL: &[Signal] = &[
    Mode,
    Short,
    Long,
    Front,
    AirMode,
    Absolute,
    Boost,
    Wb,
    Disagree,
    Aligned,
    ClosedTarget,
];

#[derive(Clone, Copy)]
pub struct Stage {
    pub key: &'static str,
    pub name: &'static str,
    pub notes: &'static str,
    groups: &'static [&'static [Signal]],
}

pub const STAGES: &[Stage] = &[
    Stage {
        key: "baseline",
        name: "01 · Baseline and warm-up",
        notes: "Check sensor plausibility, voltage, warm-up and knock before evaluating fuel trims.",
        groups: &[
            CORE,
            &[Battery, Speed, Mode, Front, Short, Long, Absolute, Airflow],
        ],
    },
    Stage {
        key: "injectors",
        name: "02 · Idle and injectors",
        notes: "Compare warm idle trims against pulse width and battery voltage. Check leaks and injector characterization first.",
        groups: &[
            CORE,
            &[
                Mode, Short, Long, Front, Pulse, Latency, Battery, MafV, Airflow, Boost,
            ],
        ],
    },
    Stage {
        key: "maf",
        name: "03 · Steady cruise / MAF",
        notes: "Use warmed, steady closed-loop samples near MAF voltage breakpoints. Exclude transitions and boost.",
        groups: &[CORE, FUEL, &[MafV, Airflow, Blend, Ethanol]],
    },
    Stage {
        key: "sd",
        name: "04 · Speed density and flex fuel",
        notes: "Check VE against absolute pressure and RPM. Separate blend states and verify the active VE table.",
        groups: &[CORE, FUEL, &[Ve, Blend, SdBlend, Ethanol]],
    },
    Stage {
        key: "open_loop",
        name: "05 · Open-loop fueling",
        notes: "Compare a calibrated wideband with delay-matched final fueling base. Check fuel delivery and injector headroom. Analysis only.",
        groups: &[
            CORE,
            &[
                Mode, FinalBase, Wb, Disagree, Front, Absolute, Boost, MafV, Pulse, Duty, AirMode,
                Blend, Ethanol,
            ],
        ],
    },
    Stage {
        key: "boost",
        name: "06 · Boost by gear",
        notes: "Compare relative boost with relative target per gear. Review wastegate and turbo dynamics corrections. Analysis only.",
        groups: &[
            CORE,
            &[
                Gear,
                Boost,
                BoostTarget,
                BoostError,
                Wastegate,
                TurboI,
                TurboP,
                Mode,
                FinalBase,
                Wb,
                Disagree,
            ],
        ],
    },
    Stage {
        key: "knock",
        name: "07 · Timing and knock",
        notes: "Review feedback, learned correction and IAM alongside load, timing, temperatures and fueling. Analysis only.",
        groups: &[
            CORE,
            &[
                Timing, Boost, Mode, FinalBase, Wb, Disagree, Front, Blend, Ethanol,
            ],
        ],
    },
    Stage {
        key: "transient",
        name: "08 · Tip-in and AVCS",
        notes: "Isolate throttle transients and compare left and right cam advance. Do not use transient rows for steady fuel trims.",
        groups: &[
            CORE,
            &[
                TipIn, CamLeft, CamRight, Mode, Short, Long, Front, Timing, Absolute, MafV, Pulse,
                Wb,
            ],
        ],
    },
    Stage {
        key: "verify",
        name: "09 · Post-change validation",
        notes: "Recheck the same operating region and fuel blend for trim, knock, boost and mixture regressions.",
        groups: &[
            CORE,
            FUEL,
            &[
                MafV,
                Ve,
                Blend,
                Ethanol,
                Gear,
                BoostTarget,
                FinalBase,
                Pulse,
            ],
        ],
    },
];

impl Stage {
    pub fn signals(&self) -> impl Iterator<Item = Signal> {
        self.groups.iter().flat_map(|g| g.iter().copied())
    }

    pub fn named(name: &str) -> Option<&'static Self> {
        STAGES
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn by_key(key: &str) -> Result<&'static Self, String> {
        STAGES
            .iter()
            .find(|s| s.key == key)
            .ok_or_else(|| format!("unknown tuning stage: {key}"))
    }

    pub fn profile(&self, layout: &Layout, columns: &[(String, String)]) -> Profile {
        let mut params = vec![];
        let mut missing = vec![];
        for s in self.signals() {
            if s == Duty
                && layout.index(Duty).is_none()
                && layout.index(Pulse).is_some()
                && layout.index(Rpm).is_some()
            {
                continue;
            }
            if let Some(i) = layout.index(s) {
                let name = &columns[i].0;
                if !params.contains(name) {
                    params.push(name.clone());
                }
            } else if !missing.contains(&s.names()[0]) {
                missing.push(s.names()[0]);
            }
        }
        Profile {
            name: self.name.into(),
            stage: self.key,
            notes: self.notes,
            params,
            missing,
        }
    }
}

pub fn profiles(columns: &[(String, String)]) -> Vec<Profile> {
    let layout = Layout::new(columns);
    STAGES.iter().map(|s| s.profile(&layout, columns)).collect()
}
