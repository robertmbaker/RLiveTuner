//! Push counterparts to the Poll stages. Resolve against the connected
//! catalog's verified bindings, never a guessed address or a global ID.
use super::{Profile, Signal::*, Stage};
use crate::dynamic_push_v2::MAX_FAST;
use std::collections::BTreeMap;

impl Stage {
    pub fn push_name(&self) -> String {
        format!("Push · {}", self.name)
    }

    pub fn push_named(name: &str) -> Option<&'static Self> {
        let (prefix, stage) = name.trim().split_once(" · ")?;
        prefix.eq_ignore_ascii_case("Push").then(|| Self::named(stage))?
    }

    pub fn builtin(name: &str) -> Option<&'static Self> {
        Self::named(name).or_else(|| Self::push_named(name))
    }
}

impl Profile {
    /// Start from the resolved Poll profile, including configured wideband
    /// inputs. Add stage-specific ECU channels only when they can be pushed.
    pub fn into_push(mut self, available: &[(String, u8)]) -> (Self, BTreeMap<String, u8>) {
        let stage = Stage::by_key(self.stage).expect("built-in tuning stage");
        self.name = stage.push_name();
        let eligible = |name: &str| available.iter().any(|(n, _)| n == name);
        let extras: &[&str] = match self.stage {
            "injectors" => &["Merpmod Injector Duty Cycle", "Merpmod Fuel Pressure Delta"],
            "sd" => &["MerpMod SD Airflow Blending"],
            "open_loop" => &["Merpmod Injector Duty Cycle", "Merpmod Fuel Pressure Delta"],
            "boost" => &["Primary Wastegate Duty Maximum* (4-byte)*"],
            "knock" => &["Knock Sum*", "Ignition Base Timing*", "Knock Correction Advance (4-byte)*"],
            "transient" => &["Tip-in Enrichment (Last Calculated)*", "Target Throttle Plate Position*"],
            "verify" => &["Knock Sum*", "Boost Error*"],
            _ => &[],
        };
        for &extra in extras {
            if eligible(extra) && !self.params.iter().any(|n| n == extra) {
                self.params.push(extra.into());
            }
        }
        // The factory duty channel and MerpMod's calculated duty serve the
        // same logging purpose. Keep the original Poll profile unchanged.
        if self.stage == "open_loop" && eligible("Merpmod Injector Duty Cycle") {
            self.params.retain(|n| n != "Injector Duty Cycle");
        }
        // Only promote signals already selected for this stage. Keep slower
        // state (coolant, IAM, learned trims, blend) behind transient inputs.
        let priority: &[_] = match self.stage {
            "injectors" => &[Pulse, Latency, Short, Front, Boost],
            "maf" => &[Short, Front, ClosedTarget, Absolute, Boost],
            "sd" => &[Absolute, Ve, SdBlend, Front, Short, ClosedTarget],
            "open_loop" => &[Pulse, Absolute, Boost, Front],
            "boost" => &[Boost, BoostTarget, BoostError, TurboP, TurboI, Gear],
            "knock" => &[Learned, Iam, Boost, Front],
            "transient" => &[TipIn, Pulse, Absolute, Front, Short],
            "verify" => &[Boost, BoostTarget, Pulse, Front, Short, Absolute],
            _ => &[Front, Short, Absolute],
        };
        let matches_signal = |s: &super::Signal, name: &str| {
            s.names().iter().any(|alias| alias.eq_ignore_ascii_case(name))
        };
        let mut ranked: Vec<_> = self.params.iter().filter(|n| eligible(n)).collect();
        ranked.sort_by_key(|name| {
            let n = name.as_str();
            if let Some(i) = [Rpm, Load, Throttle, Feedback]
                .iter()
                .position(|s| matches_signal(s, n))
            {
                (0u8, i)
            } else if let Some(i) = priority.iter().position(|s| matches_signal(s, n)) {
                (1, i)
            } else if matches!(
                n,
                "Merpmod Wideband" | "MerpMod TGV Volts Left" | "MerpMod TGV Volts Right"
            ) {
                (2, 0)
            } else if let Some(i) = extras.iter().position(|e| *e == n) {
                (3, i)
            } else if matches_signal(&Learned, n) {
                (4, 0)
            } else if matches_signal(&Long, n) {
                (5, 0)
            } else if matches_signal(&Iam, n) {
                (6, 0)
            } else if matches_signal(&Coolant, n) {
                (8, 0)
            } else {
                (7, 0)
            }
        });
        let rates = ranked.into_iter().enumerate()
            .map(|(i, n)| (n.clone(), if i < MAX_FAST as usize { 100 } else { 20 }))
            .collect();
        (self, rates)
    }
}
