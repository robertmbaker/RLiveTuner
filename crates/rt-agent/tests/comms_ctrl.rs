//! Adapter lifecycle over the hub (SPEC §7.1 / §8): nothing is
//! connected at startup, the user connects a driver and disconnects
//! it again, only one adapter is ever attached, and logging alone can
//! never touch a bus while no adapter is connected.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use rt_agent::{hub::Session, registry};

fn st(s: &Session) -> rt_core::snapshot::WorkerStatus {
    s.worker.status.load_full().as_ref().clone()
}

fn wait_until<F: Fn() -> bool>(secs: f64, f: F) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    f()
}

#[test]
fn nothing_is_connected_until_the_user_connects() {
    let s = Session::start(30, None);
    thread::sleep(Duration::from_millis(300));

    // no adapter is attached at startup: not even the mock
    let g = st(&s);
    assert!(
        g.interface.is_empty(),
        "adapter attached at startup: {}",
        g.interface
    );
    assert!(!g.connected, "worker auto-connected");
    assert!(!g.running, "worker auto-started logging");
    assert_eq!(g.total_samples, 0, "samples logged before Start");

    // Start alone (no adapter) must not pollute samples or fake a link
    registry::call(&s, "start_logging", &json!({}), "ui").expect("start_logging");
    assert!(
        wait_until(2.0, || st(&s).state == "NO_ADAPTER"),
        "{:?}",
        st(&s).state
    );
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        st(&s).total_samples,
        0,
        "polled a bus that was never connected"
    );

    // Connect attaches the driver AND opens the link (green without Start)
    let v = registry::call(&s, "connect", &json!({"driver": "mock"}), "ui").expect("connect");
    assert_eq!(v["interface"], "mock");
    assert!(
        wait_until(4.0, || {
            let g = st(&s);
            g.interface == "mock" && g.connected
        }),
        "{:?}",
        st(&s)
    );
    // Start is still on, so polling resumes on the freshly attached link
    assert!(
        wait_until(2.0, || st(&s).total_samples > 3),
        "no samples after connect"
    );

    // Disconnect pauses polling even while Start stays on
    registry::call(&s, "disconnect", &json!({}), "ui").expect("disconnect");
    assert!(
        wait_until(2.0, || {
            let g = st(&s);
            g.interface.is_empty() && !g.connected
        }),
        "link still live after disconnect"
    );
    let n = st(&s).total_samples;
    thread::sleep(Duration::from_millis(400));
    assert_eq!(st(&s).total_samples, n, "kept polling after disconnect");
    assert_eq!(st(&s).state, "NO_ADAPTER");

    // Stop really stops
    registry::call(&s, "stop_logging", &json!({}), "ui").expect("stop_logging");
    let before = st(&s).total_samples;
    thread::sleep(Duration::from_millis(400));
    assert_eq!(st(&s).total_samples, before, "still logging after Stop");
}

#[test]
fn one_adapter_at_a_time_and_bad_drivers_err() {
    let s = Session::start(30, None);
    // unknown driver errors before the worker is touched at all
    assert!(
        s.connect("bluetooth")
            .unwrap_err()
            .contains("unknown driver")
    );
    assert!(
        st(&s).interface.is_empty(),
        "failed connect must not attach anything"
    );

    s.connect("mock").unwrap();
    assert!(
        wait_until(4.0, || {
            let g = st(&s);
            g.interface == "mock" && g.connected
        }),
        "{:?}",
        st(&s)
    );

    // hot-swap semantics work either way: if an Openport cable is
    // present the live mock link is replaced by it (single adapter at
    // a time); if not, the connect errors and the mock link survives
    match s.connect("openport") {
        Ok(_) => {
            assert!(
                wait_until(4.0, || st(&s).interface == "openport"),
                "hot swap to openport did not take effect"
            );
            assert_eq!(
                s.worker.status.load_full().total_samples,
                0,
                "mock samples kept after swapping adapters"
            );
        }
        Err(e) => {
            eprintln!("openport: {e}");
            assert!(e.contains("openport unavailable"));
            assert!(
                wait_until(2.0, || {
                    let g = st(&s);
                    g.interface == "mock" && g.connected
                }),
                "live link dropped by a failed swap"
            );
        }
    }

    s.disconnect().unwrap();
}
