// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-11-11.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

// throwaway bench probe #12: is B0 an ACK-less WRITE? change a byte via B0,
// then A8-read it back. Also probe RAMTUNE service numbers 0x01-0x09/0x42/0x43,
// and re-attempt 27 seed after a keepalive pattern.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use rt_comms::ssm_can::{Endpoint, SsmCan};
use std::time::Duration;

const WIN: u32 = 0xFF_B124;

fn a8(c: &mut SsmCan, addrs: &[u32]) -> Option<Vec<u8>> {
    c.read_addresses_raw(addrs).ok()
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_b0_groundtruth() {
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

    // ---- 1) RAMTUNE service-number candidates ----
    for svc in [
        0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x42, 0x43,
    ] {
        match c.request_any(&[svc], Duration::from_millis(500)) {
            Some(m) => println!("svc {svc:02X}: RESP svc={:02X} {:02X?}", m.service, m.data),
            None => println!("svc {svc:02X}: silent"),
        }
    }

    // ---- 2) B0 ACK-less write test at window+0x60 (header padding area) ----
    let addr = WIN + 0x60;
    let before = a8(&mut c, &[addr, addr + 1]);
    println!("before @ {addr:#08X}: {before:?}");
    // PyRRhic CAN framing: B0 <addr:3> <count-1> <data...>
    let req: Vec<u8> = vec![0xB0, 0xFF, 0xB1, 0x84, 0x01, 0xA5, 0x5A];
    match c.raw_request(&req, 0xF0, 1000) {
        Ok(m) => println!("B0 ack F0: {:02X?}", m.data),
        Err(e) => println!("B0: {e} (checking side effect anyway)"),
    }
    std::thread::sleep(Duration::from_millis(300));
    let after = a8(&mut c, &[addr, addr + 1]);
    println!("after  @ {addr:#08X}: {after:?}");
    let wrote = before.is_some() && after.as_deref() == Some(&[0xA5, 0x5A][..]);
    println!("B0 wrote bytes: {wrote}");
    if wrote {
        // restore original bytes
        if let Some(b) = &before {
            let mut r: Vec<u8> = vec![0xB0, 0xFF, 0xB1, 0x84, 0x01];
            r.extend_from_slice(b);
            let _ = c.raw_request(&r, 0xF0, 1000);
            println!("restore attempted");
        }
    }

    // ---- 3) 27 seed again with different lead-in patterns ----
    std::thread::sleep(Duration::from_millis(400));
    match c.raw_request(&[0x27, 0x01], 0x67, 1200) {
        Ok(m) => println!("27 01 seed: {:02X?}", m.data),
        Err(e) => println!("27 01: {e}"),
    }
    println!("DONE");
}
