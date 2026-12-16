//! Typed stored diagnostics. Physical OBD results never contain simulated counts.
//! No fixture operation is mapped to a CAN service or OEM memory address.

#[derive(Clone, Copy, Debug)]
pub enum Operation {
    ReadStoredDtcs,
    ReadFreezeFrames,
    ClearDtcs,
    ClearAdaptations,
    ClearEcmMemory,
}

impl Operation {
    pub fn mutates(self) -> bool {
        matches!(
            self,
            Self::ClearDtcs | Self::ClearAdaptations | Self::ClearEcmMemory
        )
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct FreezeFrame {
    pub code: &'static str,
    pub rpm: u16,
    pub coolant_c: i8,
    pub vehicle_speed_kph: u8,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LearnedValues {
    pub fuel_trim_pct: f32,
    pub knock_correction_deg: f32,
}

pub use rt_core::tunestore::DtcFrame as ObdFrame;
#[derive(Debug)]
pub enum Report {
    MemoryClearAcknowledged,
    ObdCodes(Vec<String>),
    ObdFrames(Vec<ObdFrame>),
    ObdClear {
        remaining: Vec<String>,
    },
    StoredDtcs(Vec<&'static str>),
    FreezeFrames(Vec<FreezeFrame>),
    DtcsCleared {
        removed_dtcs: usize,
        removed_frames: usize,
    },
    AdaptationsCleared {
        before: LearnedValues,
        after: LearnedValues,
    },
}

/// State belongs to one simulator instance, independent of the active DTC
/// bits used by the poller. A fresh mock connection starts with fresh data.
pub struct DiagnosticFixture {
    dtcs: Vec<&'static str>,
    frames: Vec<FreezeFrame>,
    learned: LearnedValues,
}

impl Default for DiagnosticFixture {
    fn default() -> Self {
        Self {
            dtcs: vec!["P0301", "P0171"],
            frames: vec![FreezeFrame {
                code: "P0301",
                rpm: 2240,
                coolant_c: 88,
                vehicle_speed_kph: 54,
            }],
            learned: LearnedValues {
                fuel_trim_pct: 6.25,
                knock_correction_deg: -1.4,
            },
        }
    }
}

impl DiagnosticFixture {
    pub(crate) fn execute(&mut self, op: Operation) -> Report {
        match op {
            Operation::ReadStoredDtcs => Report::StoredDtcs(self.dtcs.clone()),
            Operation::ReadFreezeFrames => Report::FreezeFrames(self.frames.clone()),
            Operation::ClearDtcs => Report::DtcsCleared {
                removed_dtcs: std::mem::take(&mut self.dtcs).len(),
                removed_frames: std::mem::take(&mut self.frames).len(),
            },
            Operation::ClearEcmMemory => {
                self.execute(Operation::ClearDtcs);
                self.execute(Operation::ClearAdaptations);
                Report::MemoryClearAcknowledged
            }
            Operation::ClearAdaptations => {
                let after = LearnedValues {
                    fuel_trim_pct: 0.0,
                    knock_correction_deg: 0.0,
                };
                let before = std::mem::replace(&mut self.learned, after.clone());
                Report::AdaptationsCleared { before, after }
            }
        }
    }
}
