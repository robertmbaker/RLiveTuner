// throwaway bench probe #10: reprogram-session entry + B0 variants.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::ssm_can::{Endpoint, SsmCan};

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_repro() {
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
    // 1) Subaru reprogram-session entry services seen in ROM dispatcher
    for req in [vec![0x9F], vec![0x9F, 0x00], vec![0xBF], vec![0xBF, 0x00]] {
        let svc = req[0];
        // acks: 9F->DF, BF->FF; use raw with generous expect, then also try Nak
        match c.raw_request(&req, svc | 0x40, 1200) {
            Ok(m) => println!("{svc:02X}: ok {:02X?}", m.data),
            Err(e) => println!("{svc:02X}: {e}"),
        }
    }
    // 2) B0 variants at window+0x5C, identity write of one zero byte
    let a = 0xFF_B180u32;
    let a3 = [(a >> 16) as u8, (a >> 8) as u8, a as u8];
    let variants: Vec<(&str, Vec<u8>)> = vec![
        // plain, 1 byte
        (
            "B0 plain",
            [vec![0xB0], a3.to_vec(), vec![0x00, 0x00]].concat(),
        ),
        // with trailing checksum (sum of payload bytes)
        ("B0 cks-sum", {
            let mut v = vec![0xB0];
            v.extend_from_slice(&a3);
            v.push(0x00); // count-1
            v.push(0x00); // data
            let cks: u8 = v.iter().skip(1).fold(0u8, |s, b| s.wrapping_add(*b));
            v.push(cks);
            v
        }),
        // count = 1 (byte count instead of count-1)
        ("B0 cnt1", vec![0xB0, a3[0], a3[1], a3[2], 0x01, 0x00]),
        // B8 write-address single
        ("B8 one", vec![0xB8, a3[0], a3[1], a3[2], 0x00]),
    ];
    for (label, req) in variants {
        match c.raw_request(&req, 0xF0, 1200) {
            Ok(m) => println!("{label}: F0 ok {:02X?}", m.data),
            Err(e) => match c.raw_request(&req, 0xF8, 1200) {
                Ok(m) => println!("{label}: F8 ok {:02X?}", m.data),
                Err(e2) => println!("{label}: {e} / {e2}"),
            },
        }
    }
    // 3) retry 27 01 after all that
    match c.raw_request(&[0x27, 0x01], 0x67, 1500) {
        Ok(m) => println!("27 01: 67 ok {:02X?}", m.data),
        Err(e) => println!("27 01: {e}"),
    }
    println!("DONE");
}
