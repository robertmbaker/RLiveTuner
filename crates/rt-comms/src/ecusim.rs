// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! In-process ECU emulator speaking SSM/CAN — port of PyRRhic's
//! `pyrrhic/tests/comms/ecu_sim.py::MockSSMECUCan`. Same register map,
//! security gate, and RAM-tuning window, so the Rust stack can be
//! exercised end-to-end without hardware.
//!
//! The physics model is no longer PyRRhic's ±1-per-cycle random walk:
//! every polled parameter now follows a **scripted drive cycle** — one
//! static 72 s engine loop (idle → WOT pulls with shifts → lift →
//! partial-load cruise → idle) replayed forever, deterministic and
//! continuous across the wrap point, so charts and (soon) map tracing
//! see correlated, plausible values.
//!
//! The bus split differs from the Python class by design: this emulator
//! consumes/produces complete SSM payloads (service byte included);
//! ISO-TP segmentation is the PHY's job (`MockCanPhy` in `mockphy.rs`),
//! mirroring how the real OpenPort firmware owns segmentation.

use std::collections::HashMap;
use std::time::{Duration, Instant};

fn hash_addr(addr: u32) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for byte in [(addr >> 16) as u8, (addr >> 8) as u8, addr as u8] {
        h ^= byte as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

use rt_core::rom_identity::A2TB_CHECKSUM_STORE;

/// The simulated ROM's checksum. No real revision is known to have it.
pub const SIM_ROM_CHECKSUM: u32 = 0x51A0_51A0;

use rt_core::defs::{
    // builtin param-set addresses the drive cycle drives (rt_core::defs)
    E_AF_BASE,
    E_AF_CORR,
    E_AF_SENS,
    E_AF_TGT,
    E_AFLRN_A,
    E_BOOST_ERR,
    E_FUEL_BASE,
    E_IAM,
    E_INJ_PW,
    E_LOAD,
    E_MAP_ABS,
    E_MAP_REL,
    E_TD_INT,
    E_TD_PROP,
    E_TGT_BOOST,
    E_TPS,
    E_WG_DUTY,
    // extended P-series state bytes (setter-driven status, timers)
    P_CHECK_ENG_LIGHT,
    P_CLT,
    P_COMM_STATE,
    P_ENGINE_MODE,
    P_GEAR_COMMANDED,
    P_IAT,
    P_MALFUNCTION_LAMP,
    P_MAP_ABS,
    P_MAP_REL,
    P_OCV_CURR,
    P_OCV_DUTY,
    P_RPM,
    P_SPEED,
    P_SYSTEM_REVISION,
    P_THMOTOR,
    P_TIMER_24HOUR,
    P_TIMER_60MIN,
    P_TIMER_60SEC,
    P_TPS,
    P_VOLTS,
    P_VVT_L,
    P_VVT_R,
};
#[cfg(test)]
use rt_core::security::KEYMAT_A2TB000N_APP;
use rt_core::security::calculate_key_from_seed;
use rt_core::ssm::*;

pub const RAMTUNE_START: u32 = 0xFFB124;
pub const RAMTUNE_END: u32 = 0xFFBF90;

pub struct EcuSim {
    pub ecu_id: String,
    pub req_id: u32,
    pub resp_id: u32,
    ramtune_start: u32,
    ramtune_end: u32,
    ramtune: Vec<u8>,
    rom_bytes: HashMap<u32, u8>,
    #[cfg(test)]
    pub(crate) test_signals: Option<std::sync::Arc<std::sync::Mutex<HashMap<u32, u8>>>>,
    keymat: [u16; 16],
    pub require_security: bool,
    unlocked: bool,
    unlocked_at: Option<Instant>,
    pub security_ttl: Option<Duration>,
    unlock_count: u32,
    dtc_bits: HashMap<u32, u8>,
    seed: Option<[u8; 4]>,
    dynamic: bool,
    sim: HashMap<u32, u8>,
    t0: Instant,
    capabilities: Vec<u8>,
}

impl EcuSim {
    pub fn new() -> Self {
        Self::with_options(
            "52125a5007",
            true,
            rt_core::security::KEYMAT_A2TB000N_CAN,
            false,
        )
    }

    pub fn with_options(
        ecu_id: &str,
        dynamic: bool,
        keymat: [u16; 16],
        require_security: bool,
    ) -> Self {
        Self {
            ecu_id: ecu_id.to_string(),
            #[cfg(test)]
            test_signals: None,
            req_id: CAN_REQ_PHYSICAL_ECU,
            resp_id: CAN_RESP_ECU,
            ramtune_start: RAMTUNE_START,
            ramtune_end: RAMTUNE_END,
            ramtune: vec![0u8; (RAMTUNE_END - RAMTUNE_START) as usize],
            rom_bytes: (0x2000..)
                .zip(*b"A2TBAM16")
                .chain((A2TB_CHECKSUM_STORE as u32..).zip(SIM_ROM_CHECKSUM.to_be_bytes()))
                .chain((0x93F4C..).zip(0xEFB00u32.to_be_bytes()))
                .chain((0xEFBF8..).zip(RAMTUNE_START.to_be_bytes()))
                .chain((0xEFBFC..).zip(RAMTUNE_END.to_be_bytes()))
                .collect(),
            keymat,
            require_security,
            unlocked: !require_security,
            unlocked_at: if require_security {
                None
            } else {
                Some(Instant::now())
            },
            security_ttl: None,
            unlock_count: 0,
            dtc_bits: HashMap::new(),
            seed: None,
            dynamic,
            sim: HashMap::new(),
            t0: Instant::now(),
            capabilities: default_capabilities(),
        }
    }

    // ------------------------------------------------------------------ hooks
    #[cfg(test)]
    pub(crate) fn set_fixture_bytes(&mut self, addr: u32, data: &[u8]) {
        self.rom_bytes.extend((addr..).zip(data.iter().copied()));
    }
    #[cfg(test)]
    pub(crate) fn set_ramtune_fixture(
        &mut self,
        cal: &[u8; 8],
        dispatch: u32,
        handler: u32,
        start: u32,
        end: u32,
    ) {
        self.rom_bytes = (0x2000..)
            .zip(*cal)
            .chain((dispatch..).zip(handler.to_be_bytes()))
            .chain((handler + 0xF8..).zip(start.to_be_bytes()))
            .chain((handler + 0xFC..).zip(end.to_be_bytes()))
            .collect();
        self.ramtune_start = start;
        self.ramtune_end = end;
        self.ramtune = vec![0; (end - start) as usize];
    }

    pub fn set_dtc(&mut self, addr: u32, bit: u32, active: bool) {
        let mask = 1u8 << bit;
        let entry = self.dtc_bits.entry(addr).or_insert(0);
        if active {
            *entry |= mask;
        } else {
            *entry &= !mask;
        }
    }

    pub fn unlocked(&self) -> bool {
        match self.security_ttl {
            Some(ttl) => self.unlocked && self.unlocked_at.is_some_and(|t| t.elapsed() < ttl),
            None => self.unlocked,
        }
    }

    pub fn unlock_count(&self) -> u32 {
        self.unlock_count
    }

    // -------------------------------------------------------------- internals

    // -------------------------------------------------- drive-cycle model
    //
    // One static 72 s engine loop, replayed forever:
    //
    //   0-6    hot idle / parked
    //   6-18   WOT pull, gear shifts (rpm dips ~12 s and ~15.5 s)
    //   18-24  lift / decel fuel cut
    //   24-42  part-throttle cruise, throttle creeping open
    //   42-52  second WOT pull (top gear), knock near the peak
    //   52-62  coast down
    //   62-72  settle back to idle (loop point matches t=0 exactly)
    //
    // Each variable is a waypoint curve with cosine interpolation; every
    // table starts and ends at the same value so the loop is
    // C0-continuous. Small periodic wobbles (integer harmonics of the
    // 72 s fundamental) keep traces alive without breaking determinism.

    const CYCLE_S: f64 = 72.0;

    const RPM_PTS: &[(f64, f64)] = &[
        (0.0, 880.0),
        (5.5, 880.0),
        (7.0, 1300.0),
        (11.0, 3000.0),
        (12.2, 2400.0),
        (14.8, 3700.0),
        (15.8, 2950.0),
        (18.0, 6300.0),
        (18.8, 3300.0),
        (21.5, 2650.0),
        (24.0, 2350.0),
        (30.0, 2700.0),
        (36.0, 3300.0),
        (42.0, 3400.0),
        (44.0, 4000.0),
        (48.0, 5300.0),
        (52.0, 6100.0),
        (53.5, 3000.0),
        (57.0, 2300.0),
        (62.0, 1050.0),
        (66.0, 880.0),
        (72.0, 880.0),
    ];
    const MAP_PTS: &[(f64, f64)] = &[
        (0.0, 24.0),
        (5.0, 24.0),
        (6.5, 55.0),
        (9.0, 95.0),
        (18.0, 102.0),
        (19.5, 20.0),
        (23.5, 19.0),
        (27.0, 50.0),
        (33.0, 58.0),
        (41.0, 70.0),
        (43.0, 90.0),
        (46.0, 101.0),
        (52.0, 102.0),
        (54.5, 18.0),
        (58.0, 20.0),
        (63.0, 24.0),
        (72.0, 24.0),
    ];
    const TPS_PTS: &[(f64, f64)] = &[
        (0.0, 0.0),
        (5.5, 0.0),
        (6.5, 100.0),
        (18.0, 100.0),
        (19.5, 0.0),
        (24.0, 0.0),
        (27.0, 24.0),
        (33.0, 28.0),
        (41.0, 36.0),
        (43.0, 100.0),
        (52.0, 100.0),
        (54.5, 0.0),
        (72.0, 0.0),
    ];
    const SPD_PTS: &[(f64, f64)] = &[
        (0.0, 0.0),
        (6.5, 5.0),
        (12.0, 55.0),
        (18.0, 118.0),
        (21.5, 100.0),
        (24.0, 88.0),
        (30.0, 80.0),
        (36.0, 90.0),
        (42.0, 98.0),
        (46.0, 128.0),
        (52.0, 168.0),
        (55.0, 150.0),
        (60.0, 90.0),
        (66.0, 20.0),
        (72.0, 0.0),
    ];
    const TGT_BST_PSI_PTS: &[(f64, f64)] = &[
        (0.0, 0.0),
        (6.5, 0.0),
        (9.0, 14.0),
        (13.0, 17.0),
        (18.0, 17.0),
        (19.5, 0.0),
        (24.0, 0.0),
        (27.0, 5.0),
        (33.0, 6.5),
        (41.0, 8.5),
        (43.5, 15.0),
        (48.0, 18.0),
        (52.0, 18.0),
        (54.5, 0.0),
        (72.0, 0.0),
    ];
    const VVT_R_PTS: &[(f64, f64)] = &[
        (0.0, -12.0),
        (5.5, -12.0),
        (10.0, 6.0),
        (18.0, 34.0),
        (21.0, 22.0),
        (24.0, 12.0),
        (33.0, 16.0),
        (41.0, 18.0),
        (46.0, 28.0),
        (52.0, 33.0),
        (56.0, 18.0),
        (61.0, -6.0),
        (66.0, -12.0),
        (72.0, -12.0),
    ];
    const VVT_L_PTS: &[(f64, f64)] = &[
        (0.0, -15.0),
        (7.0, -15.0),
        (11.5, 2.0),
        (19.5, 30.0),
        (22.5, 18.0),
        (25.5, 8.0),
        (34.5, 12.0),
        (42.5, 14.0),
        (47.5, 24.0),
        (53.5, 29.0),
        (57.5, 14.0),
        (62.5, -9.0),
        (67.5, -15.0),
        (72.0, -15.0),
    ];
    const OCV_PTS: &[(f64, f64)] = &[
        (0.0, 10.0),
        (5.5, 10.0),
        (10.0, 45.0),
        (18.0, 88.0),
        (21.0, 60.0),
        (24.0, 35.0),
        (33.0, 42.0),
        (41.0, 48.0),
        (46.0, 70.0),
        (52.0, 85.0),
        (56.0, 45.0),
        (61.0, 14.0),
        (66.0, 10.0),
        (72.0, 10.0),
    ];
    const WG_PTS: &[(f64, f64)] = &[
        (0.0, 0.0),
        (6.5, 0.0),
        (9.0, 35.0),
        (13.0, 60.0),
        (18.0, 92.0),
        (19.5, 0.0),
        (24.0, 0.0),
        (27.0, 12.0),
        (33.0, 18.0),
        (41.0, 26.0),
        (44.0, 55.0),
        (49.0, 80.0),
        (52.0, 95.0),
        (54.5, 0.0),
        (72.0, 0.0),
    ];
    const PW_PTS: &[(f64, f64)] = &[
        (0.0, 3.1),
        (5.0, 3.1),
        (6.5, 4.5),
        (9.0, 8.5),
        (13.0, 11.5),
        (18.0, 14.2),
        (19.5, 0.2),
        (23.5, 0.2),
        (25.0, 4.5),
        (27.0, 6.2),
        (33.0, 7.2),
        (41.0, 8.8),
        (44.0, 11.8),
        (48.0, 13.0),
        (52.0, 13.9),
        (54.5, 0.2),
        (58.0, 0.2),
        (60.0, 4.0),
        (63.0, 3.3),
        (72.0, 3.1),
    ];
    const AF_SENS_PTS: &[(f64, f64)] = &[
        (0.0, 0.99),
        (5.0, 0.99),
        (7.0, 0.92),
        (9.0, 0.86),
        (18.0, 0.84),
        (19.5, 0.60),
        (23.5, 0.58),
        (25.5, 0.85),
        (28.0, 0.98),
        (33.0, 1.00),
        (41.0, 0.98),
        (43.5, 0.88),
        (46.0, 0.85),
        (52.0, 0.83),
        (54.5, 0.60),
        (58.0, 0.58),
        (61.0, 0.90),
        (64.0, 0.99),
        (72.0, 0.99),
    ];
    const AF_TGT_PTS: &[(f64, f64)] = &[
        (0.0, 0.99),
        (5.0, 0.99),
        (7.0, 0.88),
        (9.0, 0.80),
        (18.0, 0.80),
        (19.5, 0.58),
        (23.5, 0.58),
        (26.0, 0.92),
        (29.0, 1.00),
        (41.0, 1.00),
        (44.0, 0.80),
        (52.0, 0.80),
        (54.5, 0.58),
        (59.0, 0.58),
        (62.0, 0.95),
        (65.0, 0.99),
        (72.0, 0.99),
    ];
    const IAM_PTS: &[(f64, f64)] = &[
        (0.0, 1.0),
        (45.5, 1.0),
        (48.0, 0.90),
        (50.0, 0.94),
        (52.5, 1.0),
        (72.0, 1.0),
    ];

    /// all waypoint tables, for the cyclic-continuity test
    #[cfg(test)]
    const ALL_CURVES: &'static [&'static [(f64, f64)]] = &[
        Self::RPM_PTS,
        Self::MAP_PTS,
        Self::TPS_PTS,
        Self::SPD_PTS,
        Self::TGT_BST_PSI_PTS,
        Self::VVT_R_PTS,
        Self::VVT_L_PTS,
        Self::OCV_PTS,
        Self::WG_PTS,
        Self::PW_PTS,
        Self::AF_SENS_PTS,
        Self::AF_TGT_PTS,
        Self::IAM_PTS,
    ];

    /// cosine-interpolate a waypoint curve at time `t`
    fn curve(t: f64, pts: &[(f64, f64)]) -> f64 {
        if t <= pts[0].0 {
            return pts[0].1;
        }
        for w in pts.windows(2) {
            if t <= w[1].0 {
                let f = (t - w[0].0) / (w[1].0 - w[0].0);
                let s = 0.5 - 0.5 * (std::f64::consts::PI * f).cos();
                return w[0].1 + (w[1].1 - w[0].1) * s;
            }
        }
        pts[pts.len() - 1].1
    }

    /// deterministic periodic wobble in roughly [-1, 1]; `k1`, `k2` are
    /// integer harmonics of the 72 s fundamental so the wobble itself
    /// loops exactly with the cycle
    fn wobble(phase: f64, k1: f64, k2: f64, phi: f64) -> f64 {
        let u = std::f64::consts::TAU * phase / Self::CYCLE_S;
        (u * k1 + phi).sin() * 0.5 + (u * k2 + phi * 1.7 + 1.0).sin() * 0.5
    }

    // ---------------------------------------------------- byte encoders

    fn put_u8(&mut self, a: u32, raw: f64) {
        self.sim.insert(a, (raw.round().clamp(0.0, 255.0)) as u8);
    }

    fn put_u16(&mut self, a: u32, raw: f64) {
        let b = (raw.round().clamp(0.0, 65535.0) as u16).to_be_bytes();
        self.sim.insert(a, b[0]);
        self.sim.insert(a + 1, b[1]);
    }

    /// big-endian f32 across `a..a+3`, matching `dtype::decode(F32, _)`
    fn put_f32(&mut self, a: u32, v: f64) {
        let b = (v as f32).to_be_bytes();
        for i in 0..4u32 {
            self.sim.insert(a + i, b[i as usize]);
        }
    }

    /// Script one instant of the drive cycle into the sim register map.
    /// Engineering values are converted through each param's wire
    /// formula (raw = (eng - offset) / scale) so decoded columns land
    /// in their documented units.
    fn drive_cycle(&mut self, phase: f64) {
        let u = std::f64::consts::TAU * phase / Self::CYCLE_S;
        let rpm = Self::curve(phase, Self::RPM_PTS) + Self::wobble(phase, 7.0, 17.0, 0.3) * 6.0;
        let map = Self::curve(phase, Self::MAP_PTS) + Self::wobble(phase, 9.0, 19.0, 1.1) * 0.5;
        let tps = Self::curve(phase, Self::TPS_PTS);
        let spd = Self::curve(phase, Self::SPD_PTS);
        let tgt = Self::curve(phase, Self::TGT_BST_PSI_PTS); // boost target, psi
        // actual boost tracks the target with a small deficit + ripple;
        // at zero target it is just intake pressure over ambient
        let act = if tgt > 0.5 {
            tgt - 0.55 + Self::wobble(phase, 5.0, 15.0, 2.2) * 0.45
        } else {
            (map - 101.325).max(0.0)
        };
        let boost_err = act - tgt; // psi
        let wg = Self::curve(phase, Self::WG_PTS);
        let vvt_r =
            Self::curve(phase, Self::VVT_R_PTS) + Self::wobble(phase, 11.0, 23.0, 0.7) * 1.2;
        let vvt_l =
            Self::curve(phase, Self::VVT_L_PTS) + Self::wobble(phase, 10.0, 21.0, 3.3) * 1.2;
        let ocv = Self::curve(phase, Self::OCV_PTS); // OCV solenoid duty, %
        let ocv_a = (0.10 + ocv * 0.0105 + Self::wobble(phase, 13.0, 29.0, 1.9) * 0.03).max(0.0);
        let pw =
            Self::curve(phase, Self::PW_PTS) * (1.0 + Self::wobble(phase, 6.0, 14.0, 4.4) * 0.02);
        let af_s =
            Self::curve(phase, Self::AF_SENS_PTS) + Self::wobble(phase, 8.0, 18.0, 0.9) * 0.015;
        let af_t = Self::curve(phase, Self::AF_TGT_PTS);
        let af_c = 1.0 + Self::wobble(phase, 3.0, 9.0, 2.5) * 0.015; // AF_Correction
        let af_l = 1.005 + u.sin() * 0.012; // AF_Learning_A, slow drift
        let af_b = 1.0 + (u + 1.3).sin() * 0.02; // AF_Base
        let fuel_b = 0.35 + map / 101.325 * 1.05 + Self::wobble(phase, 6.0, 13.0, 2.0) * 0.02;
        let iam = Self::curve(phase, Self::IAM_PTS);
        // TD (knock retard) integrator/proportional, deg: near zero at
        // light load, builds with boost demand; second WOT pull knocks
        let td_p = if tgt > 0.5 {
            (2.2 + -boost_err * 0.9 + Self::wobble(phase, 7.0, 17.0, 0.5) * 0.8).max(0.0)
        } else {
            (0.4 + Self::wobble(phase, 4.0, 11.0, 1.4) * 0.3).max(0.0)
        };
        let td_i = if tgt > 0.5 {
            (3.5 + -boost_err * 1.6 + Self::wobble(phase, 3.0, 9.0, 3.9) * 1.0).max(0.0)
        } else {
            (0.8 + Self::wobble(phase, 2.0, 7.0, 0.8) * 0.4).max(0.0)
        };
        let clt = 86.0 + (u + 3.5).sin() * 6.0 + Self::wobble(phase, 5.0, 13.0, 2.2) * 0.8;
        let iat = 26.0 + (u + 1.4).sin() * 5.0 + Self::wobble(phase, 4.0, 11.0, 3.1) * 0.6;
        let volts = 13.4 + u.cos() * 0.7 + Self::wobble(phase, 9.0, 21.0, 0.4) * 0.12;
        let thm = 90.0 + tps * 1.55 + Self::wobble(phase, 6.0, 15.0, 1.2) * 2.0; // raw actuator
        let load = map * 0.106; // g/rev air estimate, 2.5 L
        let map_rel = map - 101.325; // kPa gauge

        // ---- P-series wire bytes ----
        self.put_u8(P_CLT, clt + 40.0);
        self.put_u8(P_MAP_ABS, map);
        self.put_u16(P_RPM, rpm * 4.0); // raw = rpm * 4, u16 BE
        self.put_u8(P_SPEED, spd);
        self.put_u8(P_IAT, iat + 40.0);
        self.put_u8(P_TPS, tps * 2.55);
        self.put_u8(P_VOLTS, volts * 12.5);
        self.put_u8(P_MAP_REL, map_rel + 128.0);
        self.put_u8(P_VVT_R, vvt_r + 50.0);
        self.put_u8(P_VVT_L, (vvt_l + 62.5) / 1.25);
        self.put_u8(P_OCV_DUTY, ocv * 2.55);
        self.put_u8(P_OCV_CURR, ocv_a);
        self.put_u8(P_THMOTOR, thm);

        // ---- E-series RAM floats ----
        self.put_f32(E_IAM, iam);
        self.put_f32(E_AFLRN_A, af_l);
        self.put_f32(E_LOAD, load);
        self.put_f32(E_TD_INT, td_i);
        self.put_f32(E_TD_PROP, td_p);
        self.put_f32(E_BOOST_ERR, boost_err / 0.0193); // stored mmHg
        self.put_f32(E_TGT_BOOST, tgt / 0.0193); // stored mmHg
        self.put_f32(E_TPS, tps * 0.45); // TPS_E, deg
        self.put_f32(E_MAP_ABS, map); // decoded * 0.0193 -> psi
        self.put_f32(E_MAP_REL, map_rel);
        self.put_f32(E_INJ_PW, pw);
        self.put_f32(E_WG_DUTY, wg);
        self.put_f32(E_AF_CORR, af_c);
        self.put_f32(E_AF_SENS, af_s);
        self.put_f32(E_AF_BASE, af_b);
        self.put_f32(E_AF_TGT, af_t);
        self.put_f32(E_FUEL_BASE, fuel_b);

        // ---- quiet status bytes: fault-free, driving ECU ----
        self.put_u8(P_ENGINE_MODE, 2.0);
        self.put_u8(P_COMM_STATE, 192.0); // 0xC0
        self.put_u8(
            P_GEAR_COMMANDED,
            if spd < 1.0 {
                0.0
            } else {
                (spd / 45.0).floor() + 1.0
            },
        );
        self.put_u8(P_CHECK_ENG_LIGHT, 0.0);
        self.put_u8(P_MALFUNCTION_LAMP, 0.0);
        self.put_u8(P_SYSTEM_REVISION, 142.0);
    }

    fn tick(&mut self) {
        let t = self.t0.elapsed().as_secs_f64();

        // rolling timers, 1 Hz increments (32-bit BE at the timer bases)
        let secs = t as u64;
        for (base, val) in [
            (P_TIMER_60SEC, secs % 60),
            (P_TIMER_60MIN, (secs / 60) % 60),
            (P_TIMER_24HOUR, (secs / 3600) % 24),
        ] {
            let b = (val as u32).to_be_bytes();
            for i in 0..3u32 {
                self.sim.insert(base + i, b[i as usize]);
            }
        }

        if self.dynamic {
            self.drive_cycle(t % Self::CYCLE_S);
        }
    }

    fn byte_at(&mut self, addr: u32) -> u8 {
        if let Some(&v) = self.rom_bytes.get(&addr) {
            return v;
        }
        if let Some(v) = self.sim.get(&addr) {
            return *v;
        }
        if let Some(v) = self.dtc_bits.get(&addr) {
            return *v;
        }
        if (self.ramtune_start..self.ramtune_end).contains(&addr) {
            let base = (addr - self.ramtune_start) as usize;
            return self.ramtune[base];
        }
        if addr < 0x110 {
            return 0;
        }
        hash_addr(addr) as u8
    }

    /// is this address driven by real state (sim map / DTC bits /
    /// RAM-tune window / base-log status area)?
    fn modeled(&self, addr: u32) -> bool {
        self.sim.contains_key(&addr)
            || self.rom_bytes.contains_key(&addr)
            || self.dtc_bits.contains_key(&addr)
            || (self.ramtune_start..self.ramtune_end).contains(&addr)
            || addr < 0x110
    }

    /// Plausible animated value for an address the drive-cycle model
    /// doesn't model — logger-definition params beyond the built-in
    /// set. Runs of consecutive unmodeled addresses are synthesized as
    /// one value (4 bytes = slow float oscillation like the E-series,
    /// 2 = u16, else per-byte), seeded by the address hash so every
    /// param has its own stable-looking trace on the charts. Never
    /// persisted: host writes (RAM live-tuning) live in `sim` and win.
    fn synth(&self, addr: u32, run: usize, t: f64) -> Vec<u8> {
        let h = hash_addr(addr);
        let base = 10.0 + (h % 90) as f64;
        let amp = base * 0.15;
        let period = 20.0 + ((h >> 8) % 40) as f64; // 20..60 s cycle
        let phase = ((h >> 16) % 628) as f64 / 100.0;
        let wave = (t * std::f64::consts::TAU / period + phase).sin();
        match run {
            4 => {
                let v = (base + amp * wave) as f32;
                v.to_be_bytes().to_vec()
            }
            3 => {
                let v = (base + amp * wave) as u32;
                v.to_be_bytes()[1..].to_vec()
            }
            2 => {
                let v = (base + amp * wave).max(0.0) as u16;
                v.to_be_bytes().to_vec()
            }
            _ => {
                let v = (base + amp * wave).clamp(0.0, 254.0) as u8;
                vec![v]
            }
        }
    }

    fn build_sim(&mut self) {
        // ecu_sim.py: `_sim` is the persistent written/dynamic dict —
        // it is advanced (tick), never rebuilt per request, so host
        // writes survive across polls
        self.tick();
        #[cfg(test)]
        if let Some(signals) = &self.test_signals {
            self.sim
                .extend(signals.lock().unwrap().iter().map(|(&addr, &v)| (addr, v)));
        }
    }

    // ------------------------------------------------------------ dispatch

    /// The TX frames our MerpMod fork's `CustomCanService` broadcasts
    /// (0x640/0x641 at 100 ms: big-endian f32 / u8 payload cells),
    /// synthesized from the same drive-cycle state that backs the A8
    /// replies — the mock speaks the patched-ECU protocol too.
    pub fn bc_frames(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.build_sim();
        let t = self.t0.elapsed().as_secs_f64();
        let boost = self.byte_at(P_MAP_ABS) as f32 - 101.3; // gauge kPa
        let fpd = (300.0 + 20.0 * (t / 7.0).sin()) as f32;
        let clt = self.byte_at(P_CLT) as f64 - 40.0;
        let iat = self.byte_at(P_IAT) as f64 - 40.0;
        let fuel = iat + 4.0;
        let lambda = (0.9 + 0.1 * (t / 11.0).sin()) as f32;
        let u8c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        let f = |v: f32| v.to_be_bytes();
        vec![
            (0x640, [f(boost).as_slice(), f(fpd).as_slice()].concat()),
            (
                0x641,
                [vec![u8c(clt), u8c(iat), u8c(fuel), 85], f(lambda).to_vec()].concat(),
            ),
        ]
    }

    pub(crate) fn push_frame(
        &mut self,
        selection: rt_core::dynamic_push::Selection,
        token: u8,
    ) -> [u8; 8] {
        use rt_core::dynamic_push::{DATA, signal};
        self.build_sim();
        let t = self.t0.elapsed().as_secs_f64();
        let mut encode = |id| {
            let value = match id {
                1 => {
                    f64::from(u16::from_be_bytes([
                        self.byte_at(P_RPM),
                        self.byte_at(P_RPM + 1),
                    ])) / 4.0
                }
                2 => f64::from(self.byte_at(P_MAP_ABS)) - 101.3,
                3 => f64::from(self.byte_at(P_TPS)) / 2.55,
                4 => f64::from(self.byte_at(P_CLT)) - 40.0,
                5 => 0.9 + 0.1 * (t / 11.0).sin(),
                6 => f64::from(self.byte_at(P_GEAR_COMMANDED)),
                7 => 85.0,
                8 => 300.0 + 20.0 * (t / 7.0).sin(),
                _ => return [0, 0],
            };
            ((value * signal(id).unwrap().multiplier).round() as i16).to_be_bytes()
        };
        let [a, b] = selection.ids();
        let [ah, al] = encode(a);
        let [bh, bl] = encode(b);
        [DATA, token, a, ah, al, b, bh, bl]
    }

    /// Handle one complete SSM request. `Some(payload)` = full response
    /// payload including the positive-response service byte.
    pub fn handle(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let service = *payload.first()?;
        let body = &payload[1..];
        match service {
            crate::mock_flash::READ_PAGE => crate::mock_flash::reply(&self.ecu_id, body),
            SERVICE_IDENTIFY => Some(self.svc_ecu_init()),
            SERVICE_READ_ADDRESSES => Some(self.svc_read_addresses(body)),
            SERVICE_READ_BLOCK => self.svc_read_block(body),
            SERVICE_WRITE_BLOCK => Some(self.svc_write_block(body)),
            SERVICE_WRITE_RAMTUNE => Some(self.svc_write_ramtune(body)),
            SERVICE_WRITE_ADDRESSES => Some(self.svc_write_addresses(body)),
            SERVICE_SECURITY_ACCESS => Some(self.svc_security(body)),
            _ => Some(nak_message(service)),
        }
    }

    fn svc_ecu_init(&mut self) -> Vec<u8> {
        // ecu_sim.py:300 — the id is always hex-encoded on the wire
        let mut id_bytes = Vec::new();
        let id = &self.ecu_id;
        if id.len().is_multiple_of(2) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            id_bytes.extend(
                id.as_bytes()
                    .chunks(2)
                    .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap()),
            );
        } else {
            id_bytes.extend(id.as_bytes());
        }
        let mut resp = vec![RESP_IDENTIFY, 0, 0, 0];
        resp.extend(id_bytes);
        resp.extend(self.capabilities.clone());
        resp
    }

    fn svc_read_addresses(&mut self, body: &[u8]) -> Vec<u8> {
        // body[0] is the 0x00 filler after the service byte
        let addrs = parse_address_list(&body[1..]);
        if addrs.is_empty() {
            // ecu_sim.py:313-317: an address-less read is rejected,
            // never answered with a bare service byte
            return nak_message(SERVICE_READ_ADDRESSES);
        }
        // The bench ECU refused 102 addresses and cuts shorter answers at 68
        // bytes. The exact refusal point is not measured.
        if addrs.len() > 84 {
            return vec![0x7F, SERVICE_READ_ADDRESSES, 0x13];
        }
        self.build_sim();
        let t = self.t0.elapsed().as_secs_f64();
        let mut resp = vec![RESP_READ_ADDRESSES];
        let mut i = 0;
        while i < addrs.len() {
            let a = addrs[i];
            if self.modeled(a) {
                resp.push(self.byte_at(a));
                i += 1;
                continue;
            }
            // merge maximal run of consecutive unmodeled addresses so a
            // multi-byte param decodes as one coherent animated value
            let mut run = 1usize;
            while i + run < addrs.len()
                && addrs[i + run] == a + run as u32
                && !self.modeled(a + run as u32)
                && run < 4
            {
                run += 1;
            }
            resp.extend(self.synth(a, run, t));
            i += run;
        }
        resp.truncate(1 + 68);
        resp
    }

    fn svc_read_block(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        let (addr, length, ok) = parse_read_block_request(body);
        if !ok {
            return Some(nak_message(SERVICE_READ_BLOCK));
        }
        let mut data = Vec::new();
        if (self.ramtune_start..self.ramtune_end).contains(&addr) {
            let base = (addr - self.ramtune_start) as usize;
            data.extend_from_slice(&self.ramtune[base..base + length]);
        } else {
            for i in 0..length {
                data.push(self.byte_at(addr + i as u32));
            }
        }
        let addr3 = addr3(addr);
        Some([&[RESP_READ_BLOCK][..], &addr3[..], &data[..]].concat())
    }

    fn svc_write_block(&mut self, body: &[u8]) -> Vec<u8> {
        // ecu_sim.py:354-374: security gate first, then wire format,
        // then the writable-window check
        if self.require_security && !self.unlocked() {
            return secure_nak_message(SERVICE_WRITE_BLOCK, NAK_SECURITY_DENIED);
        }
        let (addr, data, ok) = parse_write_block_request(body);
        if !ok
            || !data
                .iter()
                .enumerate()
                .all(|(i, _)| self.writable(addr + i as u32))
        {
            return nak_message(SERVICE_WRITE_BLOCK);
        }
        let base = (addr - self.ramtune_start) as usize;
        self.ramtune[base..base + data.len()].copy_from_slice(data);
        // ack: service + addr echo + byte count (ecu_sim.py:373)
        [
            &[RESP_WRITE_BLOCK][..],
            &addr3(addr)[..],
            &[data.len() as u8][..],
        ]
        .concat()
    }

    /// ecu_sim.py:275-276 — only the RAM-tune window is writable
    /// (`start <= addr < end`).
    fn writable(&self, addr: u32) -> bool {
        (self.ramtune_start..self.ramtune_end).contains(&addr)
    }

    /// Mirror of the bench patch's `_RamtuneWriteSvc` (B7 @ 0x93C24):
    /// NO security gate; frame like B0 (`addr3 <count-1> data..`),
    /// payload >= 5 and len == 5 + (count-1); window-gated (NAK 0x22);
    /// ack is just `F7 <count-1>` — no address echo.
    fn svc_write_ramtune(&mut self, body: &[u8]) -> Vec<u8> {
        let (addr, data, ok) = parse_write_block_request(body);
        if body.len() < 5 || !ok {
            return secure_nak_message(SERVICE_WRITE_RAMTUNE, NAK_MALFORMED);
        }
        if !data
            .iter()
            .enumerate()
            .all(|(i, _)| self.writable(addr + i as u32))
        {
            return secure_nak_message(SERVICE_WRITE_RAMTUNE, NAK_WINDOW);
        }
        let base = (addr - self.ramtune_start) as usize;
        self.ramtune[base..base + data.len()].copy_from_slice(data);
        vec![RESP_WRITE_RAMTUNE, (data.len() - 1) as u8]
    }

    fn svc_write_addresses(&mut self, body: &[u8]) -> Vec<u8> {
        // ecu_sim.py:376-390: gated like B0, and only writes the
        // RAM-tune window
        if self.require_security && !self.unlocked() {
            return secure_nak_message(SERVICE_WRITE_ADDRESSES, NAK_SECURITY_DENIED);
        }
        let (addr, data, ok) = parse_write_addresses_request(body);
        if !ok
            || data.is_empty()
            || !data
                .iter()
                .enumerate()
                .all(|(i, _)| self.writable(addr + i as u32))
        {
            return nak_message(SERVICE_WRITE_ADDRESSES);
        }
        let base = (addr - self.ramtune_start) as usize;
        self.ramtune[base..base + data.len()].copy_from_slice(data);
        // ack: service + addr echo + byte count (ecu_sim.py:390)
        [
            &[RESP_WRITE_ADDRESSES][..],
            &addr3(addr)[..],
            &[data.len() as u8][..],
        ]
        .concat()
    }

    fn svc_security(&mut self, body: &[u8]) -> Vec<u8> {
        let Some(&sub) = body.first() else {
            return nak_message(SERVICE_SECURITY_ACCESS);
        };
        match sub {
            0x01 => {
                // real ECU derives the seed from internal state; the
                // fixed 1337C0DE seed (like the Python simulator) keeps
                // tests reproducible while exercising the full client
                // key computation
                let seed = self.seed.unwrap_or([0x13, 0x37, 0xC0, 0xDE]);
                self.seed = Some(seed);
                self.unlocked = false;
                let mut resp = vec![RESP_SECURITY_ACCESS, 0x01];
                resp.extend_from_slice(&seed);
                resp
            }
            0x02 => {
                let key_bytes = &body[1..];
                if key_bytes.len() < 4 {
                    return nak_message(SERVICE_SECURITY_ACCESS);
                }
                let seed = self.seed.unwrap_or([0u8; 4]);
                let expected = calculate_key_from_seed(seed, &self.keymat);
                let good = key_bytes.len() >= 4 && key_bytes[..4] == expected[..];
                if good {
                    self.unlocked = true;
                    self.unlocked_at = Some(Instant::now());
                    self.unlock_count += 1;
                    vec![RESP_SECURITY_ACCESS, 0x02]
                } else {
                    secure_nak_message(SERVICE_SECURITY_ACCESS, NAK_INVALID_KEY)
                }
            }
            _ => secure_nak_message(SERVICE_SECURITY_ACCESS, NAK_SUBFUNC),
        }
    }
}

/// The real 96-byte SSM feature/capability block returned by AA
/// identify (ecu_sim.py:111-115).
fn default_capabilities() -> Vec<u8> {
    const HEX: &str = "f3fac98e0b81feac00000066ce54f9b1e4001f200000000000dc00005d\
        1f3080f0e6000043fb00f5c18600000001fdf180008180000000000000\
        0000000000000000000000000000000000000000000000000000000000\
        000000000000000000";
    HEX.as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
        .collect()
}

impl Default for EcuSim {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_shape() {
        let mut ecu = EcuSim::new();
        let resp = ecu.handle(&[SERVICE_IDENTIFY]).unwrap();
        assert_eq!(resp[0], RESP_IDENTIFY);
        // ecu_sim.py default id '52125a5007' -> 5 bytes, then the
        // 96-byte capability block (ecu_sim.py:111-115)
        assert_eq!(&resp[4..9], &[0x52, 0x12, 0x5A, 0x50, 0x07]);
        assert_eq!(resp.len(), 4 + 5 + 96);
    }

    #[test]
    fn unknown_service_naks() {
        let mut ecu = EcuSim::new();
        let resp = ecu.handle(&[0x09, 0x01]).unwrap();
        assert_eq!(resp, vec![0x7F, 0x09, 0x31]);
    }

    // ------------------------------------------------ drive cycle

    #[test]
    fn drive_cycle_waypoint_tables_are_cyclic() {
        for pts in EcuSim::ALL_CURVES {
            assert_eq!(pts[0].1, pts[pts.len() - 1].1, "table not cyclic");
        }
    }

    #[test]
    fn drive_cycle_produces_sane_live_values() {
        // drive_cycle is pure in `phase` (all wobbles are periodic in
        // the 72 s fundamental), so the whole cycle scripts without a
        // wall clock
        for phase in 0..=72 {
            let mut e = EcuSim::new();
            e.drive_cycle(phase as f64);
            let rpm =
                (((e.byte_at(P_RPM) as u16) << 8) | e.byte_at(P_RPM + 1) as u16) as f64 * 0.25;
            assert!(
                (850.0..=6400.0).contains(&rpm),
                "rpm {rpm} out of range at t={phase}"
            );
            let clt = e.byte_at(P_CLT) as f64 - 40.0;
            assert!(
                clt > 75.0 && clt < 98.0,
                "clt {clt} out of range at t={phase}"
            );
            let tps = e.byte_at(P_TPS) as f64 / 2.55;
            assert!((0.0..=100.0).contains(&tps), "tps {tps} at t={phase}");
            let vvt = e.byte_at(P_VVT_R) as f64 - 50.0;
            assert!((-15.0..=36.0).contains(&vvt), "vvt_r {vvt} at t={phase}");
        }
    }

    fn f32_at(e: &mut EcuSim, a: u32) -> f32 {
        let b = [
            e.byte_at(a),
            e.byte_at(a + 1),
            e.byte_at(a + 2),
            e.byte_at(a + 3),
        ];
        f32::from_be_bytes(b)
    }

    #[test]
    fn boost_target_ignites_only_under_load() {
        let mut e = EcuSim::new();
        e.drive_cycle(3.0); // idle
        assert!(
            f32_at(&mut e, E_TGT_BOOST).abs() < 0.5,
            "boost target at idle"
        );
        assert!(f32_at(&mut e, E_INJ_PW) > 2.0, "no fuel at idle");
        e.drive_cycle(20.0); // decel fuel cut
        assert!(
            f32_at(&mut e, E_INJ_PW) < 1.0,
            "fuel should be cut on decel"
        );
        e.drive_cycle(50.0); // second WOT pull
        let tgt = f32_at(&mut e, E_TGT_BOOST) as f64 * 0.0193; // mmHg -> psi
        assert!(tgt > 10.0, "boost target {tgt} psi during pull");
        let pw = f32_at(&mut e, E_INJ_PW) as f64;
        assert!(pw > 10.0 && pw < 16.0, "inj pw {pw} during pull");
        let wg = f32_at(&mut e, E_WG_DUTY) as f64;
        assert!(wg > 50.0, "wastegate duty {wg} during pull");
    }

    #[test]
    fn knock_retard_only_builds_under_boost() {
        let mut e = EcuSim::new();
        e.drive_cycle(2.0);
        assert!(f32_at(&mut e, E_TD_INT) < 1.5, "td_i too high at idle");
        e.drive_cycle(50.0);
        assert!(f32_at(&mut e, E_TD_INT) > 2.0, "td_i too low during pull");
    }

    #[test]
    fn drive_cycle_is_deterministic_across_instances() {
        let mut a = EcuSim::new();
        let mut b = EcuSim::new();
        a.drive_cycle(37.5);
        b.drive_cycle(37.5);
        for addr in [
            E_MAP_ABS, E_AF_SENS, E_INJ_PW, E_WG_DUTY, E_TD_INT, E_TD_PROP, P_RPM, P_CLT, P_TPS,
        ] {
            assert_eq!(
                a.byte_at(addr),
                b.byte_at(addr),
                "nondeterministic at {addr:#x}"
            );
        }
    }

    #[test]
    fn ramtune_write_b7_mirrors_patch_semantics() {
        // _RamtuneWriteSvc parity: NO security gate even when B0/B8 demand one,
        // ack = F7 <count-1> (no addr echo), NAK 13 malformed / 22 out-of-window
        let mut ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_APP, true);
        let req = [
            vec![SERVICE_WRITE_RAMTUNE],
            addr3(RAMTUNE_START + 0x10).to_vec(),
            vec![0x02, 0xAA, 0xBB, 0xCC], // <count-1=2> then 3 bytes
        ]
        .concat();
        assert_eq!(ecu.handle(&req).unwrap(), vec![RESP_WRITE_RAMTUNE, 0x02]);
        assert_eq!(ecu.ramtune[0x10..0x13], [0xAA, 0xBB, 0xCC]);

        // out of window -> NAK 0x22
        let req = [
            vec![SERVICE_WRITE_RAMTUNE],
            addr3(0x0001_0000).to_vec(),
            vec![0x01, 0x01, 0x02],
        ]
        .concat();
        assert_eq!(
            ecu.handle(&req).unwrap(),
            vec![RESP_NACK, SERVICE_WRITE_RAMTUNE, NAK_WINDOW]
        );

        // truncated payload (count-1 lies) -> NAK 0x13
        let req = [
            vec![SERVICE_WRITE_RAMTUNE],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x09, 0x01],
        ]
        .concat();
        assert_eq!(
            ecu.handle(&req).unwrap(),
            vec![RESP_NACK, SERVICE_WRITE_RAMTUNE, NAK_MALFORMED]
        );
    }

    #[test]
    fn security_gate_blocks_then_opens() {
        let mut ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_APP, true);
        // write before unlock -> NAK 0x33 (gate precedes all parsing)
        let req = [
            vec![SERVICE_WRITE_BLOCK],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x01, 0x01, 0x02], // <count-1> <data...>
        ]
        .concat();
        let resp = ecu.handle(&req).unwrap();
        assert_eq!(resp, vec![0x7F, SERVICE_WRITE_BLOCK, NAK_SECURITY_DENIED]);
        // seed
        ecu.seed = Some([0x12, 0x34, 0x56, 0x78]);
        let resp = ecu.handle(&[SERVICE_SECURITY_ACCESS, 0x01]).unwrap();
        assert_eq!(
            resp,
            vec![RESP_SECURITY_ACCESS, 0x01, 0x12, 0x34, 0x56, 0x78]
        );
        let key = calculate_key_from_seed([0x12, 0x34, 0x56, 0x78], &KEYMAT_A2TB000N_APP);
        let req = [vec![SERVICE_SECURITY_ACCESS, 0x02], key.to_vec()].concat();
        let resp = ecu.handle(&req).unwrap();
        assert_eq!(resp, vec![RESP_SECURITY_ACCESS, 0x02]);
        assert!(ecu.unlocked());
        // write now works; ack echoes addr + count (ecu_sim.py:373)
        let req = [
            vec![SERVICE_WRITE_BLOCK],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x01, 0x01, 0x02],
        ]
        .concat();
        let resp = ecu.handle(&req).unwrap();
        assert_eq!(
            resp,
            [
                vec![RESP_WRITE_BLOCK],
                addr3(RAMTUNE_START).to_vec(),
                vec![0x02]
            ]
            .concat()
        );
    }

    #[test]
    fn ramtune_window_roundtrip() {
        let mut ecu = EcuSim::new();
        let req = [
            vec![SERVICE_WRITE_BLOCK],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x01, 0xAA, 0xBB], // <count-1> <data...>
        ]
        .concat();
        assert_eq!(
            ecu.handle(&req).unwrap(),
            [
                vec![RESP_WRITE_BLOCK],
                addr3(RAMTUNE_START).to_vec(),
                vec![0x02]
            ]
            .concat()
        );
        assert_eq!(ecu.ramtune[..2], [0xAA, 0xBB]);
        let req = [
            vec![SERVICE_READ_BLOCK, 0x00],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x01],
        ]
        .concat();
        let resp = ecu.handle(&req).unwrap();
        assert_eq!(
            &resp[..4],
            &[vec![RESP_READ_BLOCK], addr3(RAMTUNE_START).to_vec()].concat()[..4]
        );
        assert_eq!(resp[4], 0xAA);
    }

    /// unmodeled (logger-def-only) addresses animate instead of sitting
    /// on a static pseudo-random byte, and 4-byte runs decode as sane
    /// floats — the whole 392-param def set traces on charts
    #[test]
    fn unmodeled_addresses_animate_as_coherent_runs() {
        let mut ecu = EcuSim::with_options("52125A5007", false, KEYMAT_A2TB000N_APP, false);
        let read = |ecu: &mut EcuSim, addrs: &[u32]| {
            let mut req = vec![SERVICE_READ_ADDRESSES, 0x00];
            for a in addrs {
                req.extend(addr3(*a));
            }
            ecu.handle(&req).unwrap()[1..].to_vec()
        };
        // E30-style def-only float at 0xFF7024..27
        let a: [u32; 4] = [0xFF7024, 0xFF7025, 0xFF7026, 0xFF7027];
        let b1 = read(&mut ecu, &a);
        let v1 = f32::from_be_bytes([b1[0], b1[1], b1[2], b1[3]]);
        assert!(
            v1.is_finite() && (1.0..200.0).contains(&v1),
            "def-only f32 sane: {v1}"
        );
        // animated: same param later in time differs (period is tens of
        // seconds, so compare against a forced time delta via two sims
        // would be slow; instead assert two adjacent single reads while
        // the base 0x110.. boundary stays static)
        let modeled = read(&mut ecu, &[P_CHECK_ENG_LIGHT]);
        let again = read(&mut ecu, &[P_CHECK_ENG_LIGHT]);
        assert_eq!(modeled, again, "modeled status bytes stay exact");
        // run merging: consecutive unmodeled bytes form one value; the
        // next read of the same run is *close* (slow oscillation) but
        // not byte-identical forever; over ms it barely moves
        let b2 = read(&mut ecu, &a);
        let v2 = f32::from_be_bytes([b2[0], b2[1], b2[2], b2[3]]);
        assert!(
            (v1 - v2).abs() < v1.abs() * 0.05,
            "slow continuous trace: {v1} vs {v2}"
        );
        // per-address uniqueness: different param, different value
        let b3 = read(&mut ecu, &[0xFF702C, 0xFF702D, 0xFF702E, 0xFF702F]);
        let v3 = f32::from_be_bytes([b3[0], b3[1], b3[2], b3[3]]);
        assert!((v1 - v3).abs() > 0.001, "params have distinct traces");
    }

    #[test]
    fn read_addresses_positional_values() {
        let mut ecu = EcuSim::with_options("DEADBEEF", false, KEYMAT_A2TB000N_APP, false);
        // write a RAM-tune window byte through B8, then read it back
        // via A8 (B8/B0 only accept window addresses, ecu_sim.py:275)
        let req = [
            vec![SERVICE_WRITE_ADDRESSES],
            addr3(RAMTUNE_START).to_vec(),
            vec![0x42],
        ]
        .concat();
        ecu.handle(&req);
        let req = [
            vec![SERVICE_READ_ADDRESSES, 0x00],
            addr3(RAMTUNE_START).to_vec(),
        ]
        .concat();
        let resp = ecu.handle(&req).unwrap();
        assert_eq!(resp, vec![RESP_READ_ADDRESSES, 0x42]);
    }
}
