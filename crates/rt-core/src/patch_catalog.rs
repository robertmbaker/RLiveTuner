//! Evidence from the connected ECU. Never infer installation from a local file or CAL ID.

use crate::merpmod_features::{self, Features};
use crate::rom_hooks::RomHooks;
use crate::snapshot::{RamTuneSnapshot, WorkerStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Unknown,
    NotDetected,
    Advertised,
    Verified,
}

impl Evidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::NotDetected => "Not detected",
            Self::Advertised => "Advertised",
            Self::Verified => "Verified",
        }
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Capability {
    pub id: &'static str,
    pub label: &'static str,
    pub status: Evidence,
    pub evidence: &'static str,
}

/// What was found in the ECU when it was identified.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MerpModProbe {
    epoch: u64,
    features: Option<Features>,
}

impl MerpModProbe {
    /// `hooks` come from the patch files for this ROM. `fetch` reads the ECU.
    pub fn read(
        st: &WorkerStatus,
        hooks: Option<&RomHooks>,
        fetch: impl FnMut(&[u32]) -> Option<Vec<u8>>,
    ) -> Self {
        if !st.connected || st.connection_epoch == 0 {
            return Self::default();
        }
        let features = match hooks {
            Some(hooks) => Features::detect(hooks, fetch),
            None => Features::all(merpmod_features::NO_PATCH_FILE),
        };
        Self {
            epoch: st.connection_epoch,
            features: Some(features),
        }
    }

    fn capabilities(&self, st: &WorkerStatus) -> [Capability; 4] {
        let unknown = |why| Features::all((Evidence::Unknown, why));
        let found = match self.features {
            _ if !st.connected => unknown("No ECU connected"),
            Some(features) if self.epoch == st.connection_epoch => features,
            _ => unknown("No matching firmware probe on this connection"),
        };
        [
            ("flex_fuel", "Flex fuel", found.flex_fuel),
            (
                "si_drive_maps",
                "Si-Drive-style map selection",
                found.si_drive_maps,
            ),
            ("speed_density", "Speed density", found.speed_density),
            ("ram_persist", "RAM persistence", found.ram_persist),
        ]
        .map(|(id, label, (status, evidence))| Capability {
            id,
            label,
            status,
            evidence,
        })
    }
}

pub fn catalog(st: &WorkerStatus, rt: &RamTuneSnapshot) -> [Capability; 6] {
    use Evidence::*;
    let (ram, ram_evidence) = if !st.connected {
        (Unknown, "No ECU connected")
    } else if rt.for_connection(st) && rt.directory_verified() {
        (
            Verified,
            "Firmware profile matched and valid RAM directory read back",
        )
    } else if rt.for_connection(st) && rt.probed {
        (Unknown, "RAM window could not be verified")
    } else {
        (Unknown, "No verified RAM-window probe for this connection")
    };
    let push = &st.dynamic_push_v2;
    let (v2, v2_evidence) = if !st.connected {
        (Unknown, "No ECU connected")
    } else if push.capable && push.active {
        (
            Verified,
            "Receiving validated samples for the current Push v2 selection",
        )
    } else if push.capable {
        (
            Advertised,
            "Matching Push v2 beacon; no validated stream currently active",
        )
    } else if push.catalog_mismatch {
        (
            Advertised,
            "This PC does not have the channel list of this ROM. Choose its .patch file once in Patching, with its push_v2.tsv in the same folder",
        )
    } else {
        (Unknown, "No Push v2 capability beacon for this connection")
    };
    let [flex, maps, sd, persist] = st.merpmod.capabilities(st);
    [
        Capability {
            id: "dynamic_ram_tuning",
            label: "Dynamic RAM tuning",
            status: ram,
            evidence: ram_evidence,
        },
        Capability {
            id: "dynamic_push_v2",
            label: "Dynamic Push v2",
            status: v2,
            evidence: v2_evidence,
        },
        flex,
        maps,
        sd,
        persist,
    ]
}
