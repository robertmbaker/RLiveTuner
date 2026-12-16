// throwaway bench probe #9: post-A8-patch window pull verification.
// Reads window head via adaptive read_consecutive, identity-writes 16
// bytes back (same values, no state change), probes 27 unlock state.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::ssm_can::{Endpoint, SsmCan};

const WIN: u32 = 0xFFB124;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_win2() {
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
    // 1) window head: 300 bytes through the adaptive path
    let t0 = std::time::Instant::now();
    match c.read_consecutive(WIN, 300) {
        Ok(d) => {
            println!("read_consecutive 300 ok in {:?}", t0.elapsed());
            for (i, row) in d.chunks(16).enumerate() {
                let hex: Vec<String> = row.iter().map(|b| format!("{b:02X}")).collect();
                println!("{:#08X}: {}", WIN + (i * 16) as u32, hex.join(" "));
            }
        }
        Err(e) => println!("read_consecutive: {e}"),
    }
    // 2) full window timing sanity
    let t1 = std::time::Instant::now();
    match c.read_consecutive(WIN, 0xBF90 - 0xB124) {
        Ok(d) => println!("full window {} bytes in {:?}", d.len(), t1.elapsed()),
        Err(e) => println!("full window: {e}"),
    }
    // 3) identity write of 16 bytes at WIN+0x5C (inside header area),
    //    values unchanged, just verifies the B0 write path + security.
    let probe_addr = WIN + 0x5C;
    match c.read_addresses_raw(&(probe_addr..probe_addr + 16).collect::<Vec<u32>>()) {
        Ok(cur) if cur.len() == 16 => {
            println!("pre-write bytes @ {probe_addr:#08X}: {:02X?}", cur);
            match c.write_block(probe_addr, &cur) {
                Ok(()) => println!("identity B0 write ok"),
                Err(e) => println!("identity B0 write: {e}"),
            }
            match c.read_addresses_raw(&(probe_addr..probe_addr + 16).collect::<Vec<u32>>()) {
                Ok(back) => println!("readback match: {}", back == cur),
                Err(e) => println!("readback: {e}"),
            }
        }
        Ok(cur) => println!("pre-write odd len {}: {:02X?}", cur.len(), cur),
        Err(e) => println!("pre-write read: {e}"),
    }
    println!("DONE");
}
