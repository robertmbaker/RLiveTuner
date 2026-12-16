// throwaway bench probe #19: full window pull exactly as ramtune_handle does —
// chunked read_consecutive over DEFAULT_START..DEFAULT_END. Delete after use.
use rt_comms::openport::OpenPortIso15765;
use rt_comms::ssm_can::{Endpoint, SsmCan};

const START: u32 = 0xFF_B124;
const END: u32 = 0xFF_BF90;

#[test]
#[ignore = "needs the flashed ECU on COM6 at the bench; run with --ignored"]
fn live_pull_full() {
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
    let t0 = std::time::Instant::now();
    let mut got = 0usize;
    let mut addr = START;
    let mut first_err = None;
    while addr < END {
        let len = std::cmp::min(64, END - addr) as usize;
        match c.read_consecutive(addr, len) {
            Ok(v) => {
                got += v.len();
                addr += len as u32;
            }
            Err(e) => {
                first_err = Some(format!("{addr:06X}: {e}"));
                break;
            }
        }
    }
    println!(
        "pull: {} bytes in {:?} (need {})",
        got,
        t0.elapsed(),
        END - START
    );
    if let Some(e) = first_err {
        println!("ERR {e}");
    } else {
        println!("*** FULL WINDOW PULL OK ***");
    }
}
