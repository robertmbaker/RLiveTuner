// throwaway bench probe #18: Subaru reflash-entry pair 9F/BF then B8 write +
// A8 readback. Pre-compaction ROM analysis (DAT_ffff8b2d set by 9F/BF) says
// these arm the write path. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::{Endpoint, SsmCan};
use std::time::Duration;

const WIN: u32 = 0xFF_B184; // unused padding inside RAMTUNE section: safe scratch

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_reflash_entry() {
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

    for (req, label) in [
        (vec![0x9Fu8], "9F"),
        (vec![0xBF], "BF"),
        (vec![0x9F, 0x00], "9F 00"),
        (vec![0xBF, 0x00], "BF 00"),
    ] {
        // raw_request expects service+0x30 ack; these may ack differently —
        // use a generous raw read instead
        match c.request_any(&req, Duration::from_millis(800)) {
            Some(m) => println!("{label}: resp {:02X?}", m.data),
            None => println!("{label}: silent"),
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    // B8 write attempt after arming
    let req: Vec<u8> = vec![0xB8, 0xFF, 0xB1, 0x84, 0xA5, 0x5A];
    match c.request_any(&req, Duration::from_millis(1200)) {
        Some(m) => println!("B8 after 9F/BF: {:02X?}", m.data),
        None => println!("B8 after 9F/BF: silent"),
    }
    let after = c.read_addresses_raw(&(WIN..WIN + 2).collect::<Vec<u32>>());
    println!("readback: {after:?}");
    println!("DONE");
}
