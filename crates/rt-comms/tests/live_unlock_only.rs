//! Explicitly opt-in bench test. Never writes calibration RAM or flash.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::{Endpoint, SsmCan};
use rt_core::security::KEYMAT_A2TB000N_CAN;

#[test]
#[ignore = "requires a stationary A2TB000N bench ECU and exclusive OpenPort access"]
fn live_unlock_only() {
    assert_eq!(
        std::env::var("RLIVETUNER_BENCH_UNLOCK").as_deref(),
        Ok("1"),
        "set RLIVETUNER_BENCH_UNLOCK=1 to authorize one handshake"
    );
    let phy = OpenPortIso15765::auto().expect("OpenPort required");
    let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
    c.initialize().expect("initialize adapter");
    c.ecu_init().expect("identify ECU");
    assert_eq!(c.ecu_id.as_deref(), Some("52125A5007"), "wrong bench ECU");
    let state = c.read_consecutive(0xFFAABC, 4).expect("session state");
    assert!(
        matches!(state[0], 1 | 0x43),
        "unexpected diagnostic session"
    );
    assert_eq!(state[1], 1, "session43 key-on predicate not met");
    let voltage = c.read_consecutive(0xFF5CAC, 4).expect("battery voltage");
    let volts = f32::from_be_bytes(voltage.try_into().expect("four-byte voltage"));
    assert!(
        (10.0..14.0).contains(&volts),
        "battery outside session window"
    );
    let limits = c.read_consecutive(0xFFA94E, 6).expect("security limits");
    assert_eq!(&limits[2..4], &[0, 0], "security cooldown active");
    assert_eq!(limits[4], 0, "do not consume another failed-key attempt");
    c.unlock(KEYMAT_A2TB000N_CAN)
        .expect("native CAN security handshake");
    let unlocked = c.read_consecutive(0xFFAABE, 1).expect("read unlock flag");
    assert_eq!(unlocked, vec![1], "ECU did not confirm unlocked state");
    println!(
        "A2TB000N native CAN unlock verified: positive handshake and ECU flag=1; no RAM/flash write"
    );
}
