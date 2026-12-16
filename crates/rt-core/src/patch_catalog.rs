//! Evidence from the connected ECU. Never infer installation from a local file or CAL ID.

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

struct Signature {
    id: &'static str,
    label: &'static str,
    words: [u32; 4],
    patched: [u32; 4],
    stock: [u32; 4],
    proof: &'static str,
}

// A2TB000N / A2TBAM16 Switch_Debug. Only linked code and pointers, never
// editable table contents. See docs/merpmod-detection.md for provenance.
const FEATURES: [Signature; 4] = [
    Signature {
        id: "flex_fuel",
        label: "Flex fuel",
        words: [0x325ec, 0x3aa18, 0xed8ac, 0xea1a0],
        patched: [0xffffafc0, 0xee408, 0xea188, 0x6110611c],
        stock: [0xc9658, 0x20ac, u32::MAX, u32::MAX],
        proof: "E85 injector and enrichment hooks plus CAN ethanol blend routine",
    },
    Signature {
        id: "si_drive_maps",
        label: "Si-Drive-style map selection",
        words: [0xed960, 0xea960, 0xea934, 0x16130],
        patched: [0xea8f4, 0xffff6637, 0xd10b713a, 0xecbf8],
        stock: [u32::MAX, u32::MAX, u32::MAX, 0x37268],
        proof: "SI-Drive selector, switch input and open-loop fueling hook",
    },
    Signature {
        id: "speed_density",
        label: "Speed density",
        words: [0x83b4, 0xef100, 0xef2f4, 0xef39c],
        patched: [0xef100, 0x2fe64f22, 0xe5414, 0xe5fa0],
        stock: [0x20ac, u32::MAX, u32::MAX, u32::MAX],
        proof: "MAF calculation hook with SD constant and blend-table references",
    },
    Signature {
        id: "ram_persist",
        label: "RAM persistence",
        words: [0x12cdc, 0xdc74, 0xed234, 0xed274],
        patched: [0xffffafaf, 0xed1e8, 0xed274, 0x2fe64f22],
        stock: [0xffffbfbb, 0xf9b8, u32::MAX, u32::MAX],
        proof: "Protected reset boundary and conditional RAM initializer",
    },
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MerpModProbe {
    epoch: u64,
    observations: [Option<[u32; 4]>; 4],
}

impl MerpModProbe {
    pub fn read(
        st: &WorkerStatus,
        cal: Option<&str>,
        mut fetch: impl FnMut(&[u32]) -> Option<Vec<u8>>,
    ) -> Self {
        if !st.connected
            || st.ecu_id != "52125A5007"
            || st.connection_epoch == 0
            || !matches!(cal, Some("A2TB000N" | "A2TBAM16"))
        {
            return Self::default();
        }
        let observations = FEATURES.each_ref().map(|feature| {
            let addresses: [u32; 16] =
                std::array::from_fn(|i| feature.words[i / 4] + (i % 4) as u32);
            let bytes: [u8; 16] = fetch(&addresses)?.try_into().ok()?;
            Some(std::array::from_fn(|i| {
                u32::from_be_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            }))
        });
        Self {
            epoch: st.connection_epoch,
            observations,
        }
    }

    fn capability(&self, st: &WorkerStatus, index: usize) -> Capability {
        use Evidence::*;
        let sig = &FEATURES[index];
        let (status, evidence) = if !st.connected {
            (Unknown, "No ECU connected")
        } else if self.epoch == 0 || self.epoch != st.connection_epoch || st.ecu_id != "52125A5007"
        {
            (Unknown, "No matching firmware probe on this connection")
        } else {
            match self.observations[index] {
                Some(words) if words == sig.patched => (Verified, sig.proof),
                Some(words) if words == sig.stock => {
                    (NotDetected, "Probe locations match stock A2TB000N")
                }
                Some(_) => (Unknown, "Unrecognized or mixed firmware signature"),
                None => (Unknown, "Incomplete ECU read; reconnect to retry"),
            }
        };
        Capability {
            id: sig.id,
            label: sig.label,
            status,
            evidence,
        }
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
            "Push v2 beacon received, but the ECU catalog does not match the host",
        )
    } else {
        (Unknown, "No Push v2 capability beacon for this connection")
    };
    let [flex, maps, sd, persist] = std::array::from_fn(|i| st.merpmod.capability(st, i));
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
