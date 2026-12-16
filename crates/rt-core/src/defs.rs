//! Built-in default parameter set, byte-identical to the mock ECU's
//! address map (which itself follows the RomRaider logger definitions
//! for ROMID 52125A5007). RomRaider XML import is a roadmap item; the
//! built-in set keeps the app useful out of the box against the mock.

use crate::dtype::{DType, Formula};
use crate::params::{DtcDef, ParamDef, ParamRuntime, ParamSet, SwitchDef};

const F: f64 = f64::NAN;

fn p(name: &str, address: u32, dtype: DType, unit: &str, scale: f64, offset: f64) -> ParamDef {
    ParamDef {
        name: name.into(),
        address,
        dtype,
        unit: unit.into(),
        formula: Formula::linear(scale, offset),
        virtual_src: false,
    }
}

/// P-series base-log bytes (RomRaider byte-index addresses)
pub const P_CLT: u32 = 8;
pub const P_MAP_ABS: u32 = 13;
pub const P_RPM: u32 = 14; // u16, raw = rpm * 4
pub const P_SPEED: u32 = 16;
pub const P_IAT: u32 = 18;
pub const P_TPS: u32 = 21;
pub const P_VOLTS: u32 = 28;
pub const P_MAP_REL: u32 = 36;
pub const P_VVT_R: u32 = 60;
pub const P_VVT_L: u32 = 61;
pub const P_OCV_DUTY: u32 = 62;
pub const P_OCV_CURR: u32 = 64;
pub const P_THMOTOR: u32 = 250;

/// Extended P-series state bytes used by the ECU simulator's dynamic
/// model (non-colliding with the core log set above; internal to the
/// simulator unless a param set requests them).
pub const P_TIMER_60SEC: u32 = 128;
pub const P_TIMER_60MIN: u32 = 132;
pub const P_TIMER_24HOUR: u32 = 136;
pub const P_ENGINE_SPEED: u32 = 140;
pub const P_MANIFOLD_PRESSURE: u32 = 142;
pub const P_VOLTAGE: u32 = 143;
pub const P_STFT: u32 = 144;
pub const P_WASTE_GATE_DUTY: u32 = 145;
pub const P_ENGINE_MODE: u32 = 146;
pub const P_OUTPUT_SHAFT_SPEED: u32 = 148;
pub const P_PID_Vehicle_Speed: u32 = 150;
pub const P_PID_Speed_Lamp: u32 = 151;
pub const P_COMM_STATE: u32 = 152;
pub const P_DYMMING: u32 = 153;
pub const P_SWITCH_Bit2: u32 = 154;
pub const P_SWITCH_Bit3: u32 = 155;
pub const P_SWITCH_Bit4: u32 = 156;
pub const P_SWITCH_Bit5: u32 = 157;
pub const P_VTEC_SOLINOID: u32 = 158;
pub const P_Gear_Commanded: u32 = 159;
pub const P_CHECK_ENG_LIGHT: u32 = 160;
pub const P_MALFUNCTION_Lamp: u32 = 161;
pub const P_SYSTEM_REVISION: u32 = 162;

/// 4-byte float RAM variables (full ECU addresses)
pub const E_IAM: u32 = 0xFF2F54;
pub const E_AFLRN_A: u32 = 0xFF2ED0;
pub const E_LOAD: u32 = 0xFF6C40;
pub const E_TD_INT: u32 = 0xFF63F4;
pub const E_BOOST_ERR: u32 = 0xFF63E8;
pub const E_TGT_BOOST: u32 = 0xFF63EC;
pub const E_TD_PROP: u32 = 0xFF63F0;
pub const E_TPS: u32 = 0xFF6B14;
pub const E_MAP_ABS: u32 = 0xFF6A74;
pub const E_MAP_REL: u32 = 0xFF6A78;
pub const E_INJ_PW: u32 = 0xFF7D10;
pub const E_WG_DUTY: u32 = 0xFF6410;
pub const E_AF_CORR: u32 = 0xFF764C;
pub const E_AF_SENS: u32 = 0xFF6D78;
pub const E_AF_BASE: u32 = 0xFF75C4;
pub const E_AF_TGT: u32 = 0xFF765C;
pub const E_FUEL_BASE: u32 = 0xFF7594;

pub fn builtin_param_set() -> ParamSet {
    let defs = vec![
        // --- P-series base log ---
        p("CLT", P_CLT, DType::U8, "\u{b0}C", 1.0, -40.0),
        p("MAP", P_MAP_ABS, DType::U8, "kPa", 1.0, 0.0),
        p("RPM", P_RPM, DType::U16, "rpm", 0.25, 0.0),
        p("Speed", P_SPEED, DType::U8, "km/h", 1.0, 0.0),
        p("IAT", P_IAT, DType::U8, "\u{b0}C", 1.0, -40.0),
        p("TPS", P_TPS, DType::U8, "%", 100.0 / 255.0, 0.0),
        p("Volts", P_VOLTS, DType::U8, "V", 1.0 / 12.5, 0.0),
        p("MapErr", P_MAP_REL, DType::U8, "kPa", 1.0, -128.0),
        p("VVT_R", P_VVT_R, DType::U8, "\u{b0}", 1.0, -50.0),
        p("VVT_L", P_VVT_L, DType::U8, "\u{b0}", 1.25, -62.5),
        p("OCV_Duty", P_OCV_DUTY, DType::U8, "%", 100.0 / 255.0, 0.0),
        p("OCV_Curr", P_OCV_CURR, DType::U8, "A", 1.0, 0.0),
        p("ThrottleMotor", P_THMOTOR, DType::U8, "raw", 1.0, 0.0),
        // --- E-series floats (mmHg params get the 0.0193 psi scale like RomRaider) ---
        p("IAM", E_IAM, DType::F32, "", 1.0, 0.0),
        p("AF_Learning_A", E_AFLRN_A, DType::F32, "ratio", 1.0, 0.0),
        p("Load", E_LOAD, DType::F32, "a.u.", 1.0, 0.0),
        p("TD_Integrator", E_TD_INT, DType::F32, "deg", 1.0, 0.0),
        p("BoostError", E_BOOST_ERR, DType::F32, "mmHg", 0.0193, 0.0),
        p("TargetBoost", E_TGT_BOOST, DType::F32, "psi", 0.0193, 0.0),
        p("TD_Proportional", E_TD_PROP, DType::F32, "deg", 1.0, 0.0),
        p("TPS_E", E_TPS, DType::F32, "deg", 1.0, 0.0),
        p("Map_Avg", E_MAP_ABS, DType::F32, "psi", 0.0193, 0.0),
        p("MapRel_Avg", E_MAP_REL, DType::F32, "psi", 0.0193, 0.0),
        p("InjectorPulseWidth", E_INJ_PW, DType::F32, "ms", 1.0, 0.0),
        p("WastegateDuty", E_WG_DUTY, DType::F32, "%", 1.0, 0.0),
        p("AF_Correction", E_AF_CORR, DType::F32, "ratio", 1.0, 0.0),
        p("AF_Sensor", E_AF_SENS, DType::F32, "ratio", 1.0, 0.0),
        p("AF_Base", E_AF_BASE, DType::F32, "ratio", 1.0, 0.0),
        p("AF_Target", E_AF_TGT, DType::F32, "ratio", 1.0, 0.0),
        p("Fuel_Base", E_FUEL_BASE, DType::F32, "ratio", 1.0, 0.0),
    ];

    let params = defs
        .into_iter()
        .map(|d| ParamRuntime::new(d, false))
        .collect();

    // demo switches: base-log status bytes read clean (0) on a
    // fault-free mock ECU, exactly like the Python simulator
    let switches = vec![
        SwitchDef {
            name: "CheckEngineLight".into(),
            address: 0x54,
            bit: 7,
        },
        SwitchDef {
            name: "AFC_On".into(),
            address: 0x64,
            bit: 1,
        },
    ];

    // demo DTCs wired to the simulator's set_dtc() hook
    let dtcs = vec![
        DtcDef {
            identifier: "P0171".into(),
            name: "System Too Lean (Bank 1)".into(),
            temp_addr: 0x54,
            mem_addr: 0x54,
            bit: 0,
        },
        DtcDef {
            identifier: "P0174".into(),
            name: "System Too Lean (Bank 2)".into(),
            temp_addr: 0x54,
            mem_addr: 0x54,
            bit: 1,
        },
    ];

    ParamSet {
        params,
        switches: switches.into_iter().map(|s| (s, true)).collect(),
        dtcs: dtcs.into_iter().map(|d| (d, true)).collect(),
    }
}

#[allow(dead_code)]
const _NAN_GUARD: f64 = F;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_set_shape() {
        let mut set = builtin_param_set();
        assert_eq!(set.params.len(), 30);
        assert_eq!(set.total_enabled(), 0, "no params selected by default");
        assert!(set.enable_by_name("rpm", true));
        assert_eq!(set.total_enabled(), 1);
        assert!(!set.enable_by_name("nope", true));
        // RAM float addresses are full 3-byte ECU addresses
        let iam = set.params.iter().find(|p| p.def.name == "IAM").unwrap();
        assert_eq!(iam.def.address, 0xFF2F54);
    }
}
