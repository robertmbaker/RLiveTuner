//! Reproduces param_sidebar's mirror-resync logic: when the worker
//! republishes the column list (defs swap at connect), do live UI
//! toggles survive? Mirrors the exact state machine in app.rs.

#[test]
fn graph_and_log_toggles_survive_column_republish() {
    // state, exactly as in RtApp
    let mut enabled: Vec<bool> = Vec::new();
    let mut telem_show: Vec<bool> = Vec::new();

    // frame 1: worker publishes built-in columns (30)
    let mut cols: Vec<(String, String)> =
        (0..30).map(|i| (format!("P{i}"), "unit".into())).collect();
    let mut snap_enabled = vec![false; 30];

    // mirror pass (frame 1)
    if enabled.len() != cols.len() {
        enabled = snap_enabled.clone();
    }
    if telem_show.len() != cols.len() {
        telem_show = vec![false; cols.len()];
    }
    assert_eq!(telem_show.iter().filter(|b| **b).count(), 0);

    // user ticks 4 log params and lights 2 graph lanes
    for i in [5usize, 9, 12, 20] {
        enabled[i] = true;
    }
    for i in [9usize, 12] {
        telem_show[i] = true;
    }

    // defs swap: worker republishes the SAME count (392->392 steady, but
    // here the swap is same-length on purpose: length-based resync cannot
    // see it) with its own enablement mirror
    cols = (0..30).map(|i| (format!("P{i}"), "unit".into())).collect();
    snap_enabled = vec![false; 30];
    for i in [5usize, 9, 12, 20] {
        snap_enabled[i] = true; // worker kept the user's logging ticks
    }

    // mirror pass (frame after swap)
    if enabled.len() != cols.len() {
        enabled = snap_enabled.clone();
    }
    if telem_show.len() != cols.len() {
        telem_show = vec![false; cols.len()];
    }

    // graph lanes must survive (UI-owned state)
    assert_eq!(
        telem_show.iter().filter(|b| **b).count(),
        2,
        "graph lanes wiped by same-length column republish"
    );
    // log ticks must match worker truth
    assert_eq!(enabled, snap_enabled, "logging mirror lost worker state");
}
