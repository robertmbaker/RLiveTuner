// throwaway probe #33: dump both SSM service dispatch tables via A8 ROM view.
// Extended table @0x93E70 (21 entries x 12B), reduced @0x93F6C (12 entries x 12B).
// Also: B7 request then long multi-second frame capture to catch a late F7.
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
    let frames = phy.read(16, 1500);
    for f in &frames {
        if f.id == 0x7E8 && f.data.first() == Some(&0xE8) {
            return Some(f.data[1..].to_vec());
        }
    }
    None
}

fn dump_table(phy: &mut OpenPortIso15765, base: u32, n: usize, label: &str) {
    // 12B/entry, in 12-byte chunks to stay under the 68B response cap
    for e in 0..n {
        let a = base + (e * 12) as u32;
        let addrs: Vec<u32> = (0..12).map(|i| a + i as u32).collect();
        match a8(phy, &addrs) {
            Some(v) if v.len() == 12 => println!(
                "  {label} [{e:02}] @{a:06X} key={:02X} h={:06X} x={:06X}",
                v[0],
                ((v[4] as u32) << 16 | (v[5] as u32) << 8 | v[6] as u32),
                ((v[8] as u32) << 16 | (v[9] as u32) << 8 | v[10] as u32),
            ),
            Some(v) => println!("  {label} [{e:02}] short {:?}", v),
            None => {
                println!("  {label} [{e:02}] @{a:06X} NO RESPONSE");
                break;
            }
        }
    }
}

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_svc_tables() {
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

    dump_table(&mut phy, 0x093E70, 21, "ext");
    dump_table(&mut phy, 0x093F6C, 12, "red");

    // B7 then long capture: is a real F7 (or any 7E8 traffic) coming late?
    phy.clear_buffers();
    let _ = phy.write(0x7E0, &[0xB7, 0xFF, 0xB1, 0x24, 0x00, 0x00], 500);
    let mut seen = 0;
    for t in 0..10 {
        std::thread::sleep(Duration::from_millis(300));
        let frames = phy.read(16, 100);
        for f in &frames {
            if f.id == 0x7E8 {
                println!("  t={:.1}s reply {:02X?}", t as f64 * 0.3 + 0.3, f.data);
                seen += 1;
            }
        }
        if seen > 0 && t > 4 {
            break;
        }
    }
    if seen == 0 {
        println!("  no 7E8 reply after first 78 within 1s window");
    }
    phy.terminate();
}
