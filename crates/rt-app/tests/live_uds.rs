// throwaway bench probe #15: UDS path — the app answers 0x10 (NRC 0x22), so it
// has an ISO 14229 stack. Probe 10 03 extended session, 27 01 seed, 23
// ReadMemoryByAddress and 3D WriteMemoryByAddress on the RAM-tune window.
// Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use std::time::Duration;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_uds() {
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

    let reqs: Vec<(&str, Vec<u8>)> = vec![
        ("10 01", vec![0x10, 0x01]),
        ("10 03", vec![0x10, 0x03]),
        ("27 01", vec![0x27, 0x01]),
        ("22 F1 90 (vid)", vec![0x22, 0xF1, 0x90]),
        (
            "23 40 FFB124 20",
            vec![0x23, 0x44, 0xFF, 0xFF, 0xB1, 0x24, 0x00, 0x20],
        ),
        (
            "3D 44 FFB124 02 A5 5A",
            vec![0x3D, 0x44, 0xFF, 0xFF, 0xB1, 0x24, 0x00, 0x02, 0xA5, 0x5A],
        ),
        ("31 01 (routine)", vec![0x31, 0x01]),
        ("3E 00", vec![0x3E, 0x00]),
    ];
    for (label, payload) in reqs {
        phy.clear_buffers();
        if let Err(e) = phy.write(0x7E0, &payload, 500) {
            println!("{label}: write err {e}");
            continue;
        }
        let frames = phy.read(32, 800);
        if frames.is_empty() {
            println!("{label}: silent");
        } else {
            for f in frames {
                println!("{label}: rx {:03X} {:02X?}", f.id, f.data);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("DONE");
}
