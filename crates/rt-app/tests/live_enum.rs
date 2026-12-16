// throwaway bench probe #11: enumerate SSM services the RAMTUNE patch answers over CAN.
// Sends single-shot requests to candidate services and captures ANY response
// frame (raw, service-agnostic) so unknown-but-live services are discovered.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::ssm_can::{Endpoint, SsmCan};
use std::time::Duration;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_enum() {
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
    c.initialize().expect("init");
    match c.ecu_init() {
        Ok(_) => println!("AA ok"),
        Err(e) => println!("AA: {e}"),
    }

    // candidate requests: bare service, service+0x00, service+sub variants.
    let reqs: Vec<(&str, Vec<u8>)> = vec![
        ("01", vec![0x01]),
        ("02", vec![0x02]),
        ("03", vec![0x03]),
        ("04", vec![0x04]),
        ("05", vec![0x05]),
        ("06", vec![0x06]),
        ("07", vec![0x07]),
        ("08", vec![0x08]),
        ("09", vec![0x09]),
        ("42", vec![0x42]),
        ("43", vec![0x43]),
        ("42 00", vec![0x42, 0x00]),
        ("43 00", vec![0x43, 0x00]),
        ("42 01", vec![0x42, 0x01]),
        ("43 01", vec![0x43, 0x01]),
        ("0A", vec![0x0A]),
        ("0A 00", vec![0x0A, 0x00]),
        ("0A 42", vec![0x0A, 0x42]),
        ("0B", vec![0x0B]),
        ("0B 00", vec![0x0B, 0x00]),
        ("0C", vec![0x0C]),
        ("0C 00", vec![0x0C, 0x00]),
        ("0D", vec![0x0D]),
        ("0E", vec![0x0E]),
        ("0F", vec![0x0F]),
        ("3C", vec![0x3C]),
        ("3C 00", vec![0x3C, 0x00]),
        ("21", vec![0x21]),
        ("21 00", vec![0x21, 0x00]),
        ("1F01", vec![0x1F, 0x01]),
        ("B0 win", vec![0xB0, 0xFF, 0xB1, 0x24, 0x00, 0x00]),
        ("B0 win cks", vec![0xB0, 0xFF, 0xB1, 0x24, 0x00, 0x00, 0x34]),
        ("B8 win", vec![0xB8, 0xFF, 0xB1, 0x24, 0x00]),
        ("B8 low", vec![0xB8, 0x00, 0x01, 0x00, 0x00]),
        ("27 01", vec![0x27, 0x01]),
        ("27 03", vec![0x27, 0x03]),
        ("27 05", vec![0x27, 0x05]),
        ("27 00", vec![0x27, 0x00]),
        ("27 bare", vec![0x27]),
        ("3E 00", vec![0x3E, 0x00]),
        ("80 00", vec![0x80, 0x00]),
        ("C0", vec![0xC0]),
        ("C1", vec![0xC1]),
        ("C2", vec![0xC2]),
        ("D4", vec![0xD4]),
        ("D8", vec![0xD8]),
        ("CA", vec![0xCA]),
        ("9F", vec![0x9F]),
        ("BF", vec![0xBF]),
        ("5A", vec![0x5A]),
        ("BA", vec![0xBA]),
        ("9A", vec![0x9A]),
        ("A0 win", vec![0xA0, 0x00, 0xFF, 0xB1, 0x24, 0x0F]),
    ];
    // Use expect=0 sentinel: raw_request only matches service byte equal to req[0]+0x40? No —
    // use the capture-any helper: try each service-byte variant response acceptance below.
    for (label, req) in reqs {
        match c.request_any(&req, Duration::from_millis(700)) {
            Some(m) => println!("{label:10}: RESP svc={:02X} {:02X?}", m.service, m.data),
            None => println!("{label:10}: silent"),
        }
        // small gap so we don't trip inter-request pacing gates
        std::thread::sleep(Duration::from_millis(60));
    }
    println!("DONE");
}
