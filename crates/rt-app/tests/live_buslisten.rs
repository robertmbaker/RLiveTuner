// throwaway probe #33: passive bus listen — are the ECU's periodic SSM
// broadcast frames alive, or is the whole SSM task silent?
use rt_comms::openport::OpenPortIso15765;
use rt_comms::phy::Phy;
use std::collections::HashMap;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn bus_listen() {
    let mut phy = OpenPortIso15765::new("COM6").expect("openport COM6");
    phy.initialize().expect("phy init");
    phy.clear_buffers();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    let frames = phy.read(2000, 3000);
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for f in &frames {
        *counts.entry(f.id).or_insert(0) += 1;
    }
    println!("{} frames, {} distinct ids:", frames.len(), counts.len());
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    for (id, c) in v.iter().take(20) {
        println!(
            "  {:03X} x{}  first={:02X?}",
            id,
            c,
            frames
                .iter()
                .find(|f| f.id == *id)
                .map(|f| &f.data[..])
                .unwrap_or(&[])
        );
    }
}
