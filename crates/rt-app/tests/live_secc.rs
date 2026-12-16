// throwaway bench probe #17: full Subaru security chain 03 -> 07 -> 27 01 ->
// 27 02(key), then B0 write + A8 readback ground truth. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::ssm_can::{Endpoint, SsmCan};
use rt_core::security::{KEYMAT_A2TB000N_APP, calculate_key_from_seed};

const WIN: u32 = 0xFF_B184; // window+0x60: padding area of RAMTUNE section

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_security_chain() {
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

    for (req, expect, label) in [
        (vec![0x03u8], 0x43u8, "03 record"),
        (vec![0x07], 0x47, "07 record"),
        (vec![0x27, 0x01], 0x67, "27 01 seed"),
    ] {
        match c.raw_request(&req, expect, 1500) {
            Ok(m) => println!("{label}: OK {:02X?}", m.data),
            Err(e) => println!("{label}: {e}"),
        }
    }

    // seed -> key (rt_core port of the Denso Feistel)
    match c.raw_request(&[0x27, 0x01], 0x67, 1500) {
        Ok(m) => {
            println!("seed resp data: {:02X?}", m.data);
            if m.data.len() >= 5 {
                let mut seed = [0u8; 4];
                seed.copy_from_slice(&m.data[1..5]);
                let key = calculate_key_from_seed(seed, &KEYMAT_A2TB000N_APP);
                println!("seed {seed:02X?} -> key {key:02X?}");
                let req = vec![0x27, 0x02, key[0], key[1], key[2], key[3]];
                match c.raw_request(&req, 0x67, 1500) {
                    Ok(k) => println!("27 02: OK {:02X?}", k.data),
                    Err(e) => println!("27 02: {e}"),
                }
            }
        }
        Err(e) => println!("27 01 retry: {e}"),
    }

    // B0 write ground-truth test
    let before = c.read_addresses_raw(&(WIN..WIN + 2).collect::<Vec<u32>>());
    println!("before: {before:?}");
    let req: Vec<u8> = vec![0xB0, 0xFF, 0xB1, 0x84, 0x01, 0xA5, 0x5A];
    match c.raw_request(&req, 0xF0, 1500) {
        Ok(m) => println!("B0 ack: {:02X?}", m.data),
        Err(e) => println!("B0: {e}"),
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    let after = c.read_addresses_raw(&(WIN..WIN + 2).collect::<Vec<u32>>());
    println!("after: {after:?}");
    let wrote = matches!(after.as_deref(), Ok(b) if *b == [0xA5u8, 0x5A][..]);
    if wrote {
        println!("*** B0 WRITE CONFIRMED ***");
        if let Ok(b) = &before {
            if b.len() == 2 {
                let mut r: Vec<u8> = vec![0xB0, 0xFF, 0xB1, 0x84, 0x01];
                r.extend_from_slice(b);
                let _ = c.raw_request(&r, 0xF0, 1500);
            }
        }
    }
    println!("DONE");
}
