// throwaway probe #34: after a B7 request, read ECU RAM state bytes to find
// whether our handler ran (FFA962=F7 staged?) and dump the per-service state
// table area FFAF88..FFAF9B + the 78 frame buffer FFAF6C..FFAF74. Delete after use.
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
    let frames = phy.read(16, 1500);
    for f in &frames {
        if f.id == 0x7E8 && f.data.first() == Some(&0xE8) {
            return Some(f.data[1..].to_vec());
        }
    }
    None
}

fn dump(phy: &mut OpenPortIso15765, base: u32, n: usize, label: &str) {
    let addrs: Vec<u32> = (0..n).map(|i| base + i as u32).collect();
    match a8(phy, &addrs) {
        Some(v) => println!("  {label} @{base:06X}: {:02X?}", v),
        None => println!("  {label} @{base:06X}: NO RESPONSE",),
    }
}

fn req(phy: &mut OpenPortIso15765, payload: &[u8], label: &str) {
    phy.clear_buffers();
    let _ = phy.write(0x7E0, payload, 500);
    std::thread::sleep(Duration::from_millis(250));
    let frames = phy.read(16, 400);
    let got: Vec<String> = frames
        .iter()
        .filter(|f| f.id == 0x7E8)
        .map(|f| format!("{:02X?}", f.data))
        .collect();
    println!("  {label} {:02X?} -> {got:?}", payload);
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_b7state() {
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

    dump(&mut phy, 0x00FFAF88, 20, "state before");
    dump(&mut phy, 0x00FFA962, 8, "respbuf before");
    dump(&mut phy, 0x00FFAF6C, 8, "pending-frame before");

    // session extended first (10 03), then B7 write
    req(&mut phy, &[0x10, 0x03], "10 03");
    req(&mut phy, &[0xB7, 0xFF, 0xB1, 0x24, 0x00, 0x00], "B7 write");
    std::thread::sleep(Duration::from_millis(600));

    dump(&mut phy, 0x00FFAF88, 20, "state after");
    dump(&mut phy, 0x00FFA962, 8, "respbuf after");
    dump(&mut phy, 0x00FFAF6C, 8, "pending-frame after");
    // B7 per-service status slots: FFAF90 + svc*2 and FFAF8F+svc*2 (16-bit stride arrays)
    dump(&mut phy, 0x00FFAF90 + 0xB7 * 2, 4, "ffaf90[B7]");
    dump(&mut phy, 0x00FFAF8F + 0xB7 * 2, 4, "ffaf8f[B7]");
    dump(&mut phy, 0x00FFAF91 + 0xB7 * 2, 4, "ffaf91[B7]");

    // late replies?
    let frames = phy.read(16, 500);
    for f in frames.iter().filter(|f| f.id == 0x7E8) {
        println!("  late: {:02X?}", f.data);
    }
    phy.terminate();
}
