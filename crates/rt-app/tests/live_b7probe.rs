// throwaway probe #32: ground-truth check of the B7 write service on the bench
// ECU: (1) A8-read the hook site 0x93C24..0x93C2B and handler 0xEC7A0..,
// (2) send one B7 window write (B7 FFB124 count-1=0 data=00) and record the reply.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use std::time::Duration;

fn a8(phy: &mut OpenPortIso15765, addrs: &[u32]) -> Option<Vec<u8>> {
    let mut req = vec![0xA8u8, 0x00];
    for a in addrs {
        req.extend([
            ((a >> 16) as u8) & 0xFF,
            ((a >> 8) as u8) & 0xFF,
            (a & 0xFF) as u8,
        ]);
    }
    phy.clear_buffers();
    let _ = phy.write(0x7E0, &req, 500);
    let frames = phy.read(8, 1200);
    for f in &frames {
        if f.id == 0x7E8 && f.data.first() == Some(&0xE8) {
            return Some(f.data[1..].to_vec());
        }
    }
    None
}

fn req(phy: &mut OpenPortIso15765, payload: &[u8], label: &str) {
    phy.clear_buffers();
    let _ = phy.write(0x7E0, payload, 500);
    std::thread::sleep(Duration::from_millis(200));
    let frames = phy.read(8, 600);
    let got: Vec<String> = frames
        .iter()
        .filter(|f| f.id == 0x7E8)
        .map(|f| format!("{:02X?}", f.data))
        .collect();
    println!("  {label} {:02X?} -> {got:?}", payload);
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_b7probe() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format_target(false)
        .init();
    let mut phy = match OpenPortIso15765::auto() {
        Ok(p) => p,
        Err(e) => {
            println!("AUTO: no cable: {e}");
            return;
        }
    };
    phy.initialize().expect("init");

    // identify first (brings SSM session up the way RT does)
    req(&mut phy, &[0xAA], "AA identify");

    // 1) hook site + handler, ROM view (positive 24-bit addresses)
    let hook_addrs: Vec<u32> = (0..8).map(|i| 0x093C24 + i).collect();
    match a8(&mut phy, &hook_addrs) {
        Some(v) => println!("  hook  @93C24: {:02X?}", v),
        None => println!("  hook  @93C24: NO RESPONSE"),
    }
    let h_addrs: Vec<u32> = (0..16).map(|i| 0x00EC7A0 + i).collect();
    match a8(&mut phy, &h_addrs) {
        Some(v) => println!("  svc   @EC7A0: {:02X?}", v),
        None => println!("  svc   @EC7A0: NO RESPONSE"),
    }

    // 2) B7 write inside the RAM window: addr FFB124, count-1=0, one data byte 0x00
    req(
        &mut phy,
        &[0xB7, 0xFF, 0xB1, 0x24, 0x00, 0x00],
        "B7 window write",
    );
    // 3) B7 malformed (truncated payload) -> expect 7F B7 13 if dispatched
    req(
        &mut phy,
        &[0xB7, 0xFF, 0xB1, 0x24, 0x09, 0x01],
        "B7 malformed",
    );
    // 4) B7 out-of-window -> expect 7F B7 22 if dispatched
    req(
        &mut phy,
        &[0xB7, 0x00, 0x01, 0x00, 0x00, 0x00],
        "B7 out-window",
    );

    phy.terminate();
}
