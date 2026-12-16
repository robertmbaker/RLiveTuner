// throwaway probe #32: does the AA identify responder live on the flashed
// Switch_Debug ROM? dump every 7E8 frame for AA 00, plus one A8 sanity read.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use std::time::Duration;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn aa_probe() {
    let mut phy = OpenPortIso15765::new("COM6").expect("openport COM6");
    phy.initialize().expect("phy init");

    // AA identify
    phy.clear_buffers();
    phy.write(0x7E0, &[0xAA, 0x00], 500).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let frames = phy.read(64, 1000);
    println!("AA 00 -> {} frame(s):", frames.len());
    for f in &frames {
        println!("  {:03X} {:02X?}", f.id, f.data);
    }

    // A8 sanity read
    phy.clear_buffers();
    phy.write(
        0x7E0,
        &[0xA8, 0x00, 0x00, 0xFF, 0xF0, 0x00, 0x00, 0xFF, 0xF0, 0x04],
        500,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let frames = phy.read(64, 1000);
    println!("A8 x3 -> {} frame(s):", frames.len());
    for f in &frames {
        println!("  {:03X} {:02X?}", f.id, f.data);
    }
}
