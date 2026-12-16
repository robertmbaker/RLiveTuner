// throwaway probe #31: SSM comm-init over CAN (A0 01 01 A2 / A2 10 11), watch
// mode byte FFAF94 + state FFAF95, then attempt 10 03 / 27 01 / B8 chain.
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

fn st(phy: &mut OpenPortIso15765, label: &str) {
    if let Some(v) = a8(phy, &[0x00FFAF91, 0x00FFAF94, 0x00FFAF95, 0x00FFAF9B]) {
        println!(
            "  {label}: 91={:02X} 94={:02X} 95={:02X} 9B={:02X}",
            v[0], v[1], v[2], v[3]
        );
    }
}

fn req(phy: &mut OpenPortIso15765, payload: &[u8], label: &str) {
    phy.clear_buffers();
    let _ = phy.write(0x7E0, payload, 500);
    std::thread::sleep(Duration::from_millis(140));
    let frames = phy.read(8, 400);
    let got: Vec<String> = frames
        .iter()
        .filter(|f| f.id == 0x7E8)
        .map(|f| format!("{:02X?}", f.data))
        .collect();
    println!("  {label} {:02X?} -> {got:?}", payload);
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_ssminit() {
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

    st(&mut phy, "before");
    req(&mut phy, &[0xA0, 0x01, 0x01, 0xA2], "A0 init");
    st(&mut phy, "after A0 init");
    req(&mut phy, &[0xA2, 0x10, 0x11], "A2 init");
    st(&mut phy, "after A2 init");
    req(&mut phy, &[0x10, 0x03], "10 03");
    st(&mut phy, "after 10 03");
    req(&mut phy, &[0x27, 0x01], "27 01");
    req(&mut phy, &[0xB8, 0xFF, 0xB1, 0x30, 0x5A], "B8 wr B130=5A");
    println!("  B130 now: {:02X?}", a8(&mut phy, &[0x00FFB130]));
    println!("DONE");
}
