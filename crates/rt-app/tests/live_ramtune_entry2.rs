// throwaway probe #35b: full RAMTUNE entry end-to-end on the bench ECU:
// AA identify -> 27 01 seed -> 10 42 (pre-key gate test) -> unlock ->
// 10 42 -> B7 write marker -> A8 read-back verify. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::Endpoint;
use rt_comms::ssm_can::SsmCan;
use rt_core::security::KEYMAT_A2TB000N_APP;
use std::time::Duration;

fn dump(c: &mut SsmCan, base: u32, n: usize, label: &str) {
    let addrs: Vec<u32> = (0..n).map(|i| base + i as u32).collect();
    match c.read_addresses(&addrs) {
        Ok(v) => println!("  {label} @{base:06X}: {:02X?}", v),
        Err(e) => println!("  {label} @{base:06X}: ERR {e}"),
    }
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_ramtune_entry() {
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
    let id = c.ecu_init().expect("ecu init");
    println!("  identify: {:02X?}", &id[..id.len().min(10)]);

    dump(&mut c, 0x00FFAAB8, 12, "gates before");

    match c.raw_request(&[0x27, 0x01], 0x67, 2000) {
        Ok(m) => println!("  27 01 -> {:02X?}", m.data),
        Err(e) => println!("  27 01 ERR {e}"),
    }
    match c.raw_request(&[0x10, 0x42], 0x50, 1500) {
        Ok(m) => println!("  10 42 (pre-key) -> {:02X?}", m.data),
        Err(e) => println!("  10 42 (pre-key) ERR {e}"),
    }
    match c.unlock(KEYMAT_A2TB000N_APP) {
        Ok(()) => println!("  unlock OK"),
        Err(e) => println!("  unlock ERR {e}"),
    }
    dump(&mut c, 0x00FFAAB8, 12, "gates after unlock");

    match c.raw_request(&[0x10, 0x42], 0x50, 1500) {
        Ok(m) => println!("  10 42 -> {:02X?}", m.data),
        Err(e) => println!("  10 42 ERR {e}"),
    }
    dump(&mut c, 0x00FFAAB8, 12, "gates after 10 42");

    match c.write_ramtune(0x00FFB124, &[0x5C]) {
        Ok(()) => println!("  B7 write OK"),
        Err(e) => println!("  B7 write ERR {e}"),
    }
    std::thread::sleep(Duration::from_millis(300));
    dump(&mut c, 0x00FFB124, 8, "window after B7");

    if let Some(m) = c.request_any(&[], Duration::from_millis(400)) {
        println!("  late: {:02X?}", m.data);
    }
}
