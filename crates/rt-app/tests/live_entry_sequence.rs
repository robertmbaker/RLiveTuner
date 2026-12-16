// throwaway probe #36: brute-force the RAMTUNE entry sequence. Try A0/A2 comm
// init, 85, 10 01/02/03/42/43, 27 01 — dumping mode (FFAF94/95) and gates
// (FFAABC..C0) after every step. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::Endpoint;
use rt_comms::ssm_can::SsmCan;

fn dump(c: &mut SsmCan, base: u32, n: usize, label: &str) {
    let addrs: Vec<u32> = (0..n).map(|i| base + i as u32).collect();
    match c.read_addresses(&addrs) {
        Ok(v) => println!("  {label} @{base:06X}: {:02X?}", v),
        Err(e) => println!("  {label} @{base:06X}: ERR {e}"),
    }
}

fn step(c: &mut SsmCan, req: &[u8]) {
    let exp = req[0] | 0x40;
    match c.raw_request(req, exp, 1200) {
        Ok(m) => println!("  {:02X?} -> {:02X?}", req, &m.data[..m.data.len().min(8)]),
        Err(e) => println!("  {:02X?} ERR {e}", req),
    }
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_entry_sequence() {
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

    dump(&mut c, 0x00FFAF91, 8, "mode91");
    dump(&mut c, 0x00FFAABC, 5, "gates");
    for req in [
        &[0xA0u8, 0x01, 0x01, 0xA2][..],
        &[0xA2, 0x10, 0x11],
        &[0x85],
    ] {
        step(&mut c, req);
        dump(&mut c, 0x00FFAF91, 8, "  mode91");
        dump(&mut c, 0x00FFAABC, 5, "  gates");
    }
    for sub in [0x01u8, 0x02, 0x03, 0x42, 0x43] {
        step(&mut c, &[0x10, sub]);
        dump(&mut c, 0x00FFAF91, 8, "  mode91");
        dump(&mut c, 0x00FFAABC, 5, "  gates");
    }
    step(&mut c, &[0x27, 0x01]);
    dump(&mut c, 0x00FFAABC, 5, "gates");
    // final: does B7 answer now?
    step(&mut c, &[0xB7, 0xFF, 0xB1, 0x24, 0x00, 0x00]);
}
