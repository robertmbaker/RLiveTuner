// throwaway bench probe #14: functional addressing (0x7DF/0x7D0) + padded
// request variants + BARE (non-ISO-TP) RAMTUNE-style frames. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::{CanFrame, Phy};
use std::time::Duration;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_functional() {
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

    // ISO-TP-wrapped requests on various request IDs
    let cands: Vec<(&str, u32, Vec<u8>)> = vec![
        ("7DF 10 02", 0x7DF, vec![0x10, 0x02]),
        ("7DF 80 00", 0x7DF, vec![0x80, 0x00]),
        (
            "7DF 80 00 pad",
            0x7DF,
            vec![0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        ("7D0 10 02", 0x7D0, vec![0x10, 0x02]),
        ("7D0 80 00", 0x7D0, vec![0x80, 0x00]),
        ("7E0 10 02", 0x7E0, vec![0x10, 0x02]),
        (
            "7E0 10 02 pad",
            0x7E0,
            vec![0x10, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        (
            "7E0 80 00 pad",
            0x7E0,
            vec![0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        ("7E0 11 01", 0x7E0, vec![0x11, 0x01]),
    ];
    phy.clear_buffers();
    for (label, id, payload) in cands {
        if let Err(e) = phy.write(id, &payload, 500) {
            println!("{label}: write err {e}");
            continue;
        }
        let frames = phy.read(32, 500);
        if frames.is_empty() {
            println!("{label}: silent");
        } else {
            for f in frames {
                println!("{label}: rx {:03X} {:02X?}", f.id, f.data);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    // single-byte ISO-TP requests (RAMTUNE-advert style) on 7E0/7D0
    let bare: Vec<(&str, u32, Vec<u8>)> = vec![
        ("sf 0A @7E0", 0x7E0, vec![0x0A]),
        ("sf 0B @7E0", 0x7E0, vec![0x0B]),
        ("sf 0A @7D0", 0x7D0, vec![0x0A]),
        ("sf 01 @7D0", 0x7D0, vec![0x01]),
        ("sf 03 @7D0", 0x7D0, vec![0x03]),
    ];
    for (label, id, payload) in bare {
        phy.clear_buffers();
        if let Err(e) = phy.write(id, &payload, 500) {
            println!("{label}: write err {e}");
            continue;
        }
        let frames = phy.read(32, 500);
        if frames.is_empty() {
            println!("{label}: silent");
        } else {
            for g in frames {
                println!("{label}: rx {:03X} {:02X?}", g.id, g.data);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    println!("DONE");
}
