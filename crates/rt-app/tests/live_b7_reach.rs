// throwaway probe #37: is our B7 handler reached? B7 with OEM-length payload
// (should NAK 13 from OUR code), plus B6/B8 OEM-handler liveness checks,
// after arming session with 10 43. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::Endpoint;
use rt_comms::ssm_can::SsmCan;

fn step(c: &mut SsmCan, req: &[u8]) {
    let exp = req[0] | 0x40;
    match c.raw_request(req, exp, 1200) {
        Ok(m) => println!("  {:02X?} -> {:02X?}", req, &m.data[..m.data.len().min(8)]),
        Err(e) => println!("  {:02X?} ERR {e}", req),
    }
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_b7_reach() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format_target(false)
        .init();
    let phy = match OpenPortIso15765::auto() {
        Ok(p) => p,
        Err(e) => {
            println!("AUTO: no cable: {e}");
            return;
        }
    };
    let mut c = SsmCan::new(Box::new(phy), Endpoint::Ecu);
    c.initialize().expect("phy init");
    let _ = c.ecu_init();

    step(&mut c, &[0x10, 0x43]);
    step(&mut c, &[0xB7, 0x01, 0x02, 0x03]); // OEM 3-byte dialect -> our NRC13 expected
    step(&mut c, &[0xB7, 0xFF, 0xB1, 0x24, 0x00, 0x00]); // our 6-byte wire
    step(&mut c, &[0xB6, 0x00]); // OEM B6 handler -> 19 expected
    step(&mut c, &[0xB8, 0x00]); // OEM B8 handler liveness
    step(&mut c, &[0xB8, 0x01, 0x00, 0x00, 0x00]); // B8 subfn-ish
    // A8 as the known-good control
    step(&mut c, &[0xA8, 0x00, 0x00, 0xFF, 0xB1, 0x24]);
}
