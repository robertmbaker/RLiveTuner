// throwaway probe #30: live-sample FFAF60..FFAF9C before/after accepted A8 and
// rejected 27 01 to decode the gate state block. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use std::time::Duration;

fn snap(phy: &mut OpenPortIso15765, label: &str) {
    let lo: u32 = 0xFFAF60;
    let n = 0x40u32;
    let mut req = vec![0xA8u8, 0x00];
    for i in 0..n {
        let a = lo + i;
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
            println!("{label}:");
            for (i, b) in f.data[1..].iter().enumerate() {
                if i % 8 == 0 {
                    print!("  FFAF{:02X}:", 0x60 + i);
                }
                print!(" {b:02X}");
            }
            println!();
        }
    }
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_gate_state() {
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

    snap(&mut phy, "idle");

    // rejected service
    phy.clear_buffers();
    let _ = phy.write(0x7E0, &[0x27, 0x01], 500);
    std::thread::sleep(Duration::from_millis(120));
    let r = phy.read(8, 300);
    for f in &r {
        println!("27 01 -> {:02X?}", f.data);
    }
    snap(&mut phy, "after 27 01 (rejected)");

    // accepted service
    phy.clear_buffers();
    let _ = phy.write(0x7E0, &[0x07], 500);
    std::thread::sleep(Duration::from_millis(120));
    let r = phy.read(8, 400);
    for f in &r {
        println!("07 -> {:02X?}", &f.data[..8.min(f.data.len())]);
    }
    snap(&mut phy, "after 07 (accepted)");
    println!("DONE");
}
