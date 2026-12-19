//! SPEC §14.4 gates for the physical write tools: the write tools can
//! NEVER run unattended (always queued for explicit human approval),
//! and their own gate layer refuses without a connected, matching ECU.

use std::thread;
use std::time::Duration;

use serde_json::json;

use rt_agent::{hub::Session, policy::Policy, registry};

#[test]
fn flash_write_tools_always_queue_confirmation_even_unattended() {
    let s = Session::start(30, None);
    thread::sleep(Duration::from_millis(300));
    s.set_policy(Policy::Unattended);

    let out = registry::call(
        &s,
        "flash_ecu_image",
        &json!({
            "profile": "denso-can-sh7058-1m-v1",
            "path": "C:/nowhere/x.ecu-flash.bin",
            "expected_image_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "expected_ecu_id": "52125A5007",
            "connection_epoch": 1
        }),
        "agent",
    )
    .expect("queued result, not error");
    assert_eq!(
        out["queued"], true,
        "write tool ran without confirmation: {out}"
    );
    assert!(out["confirmation_id"].is_number());
    assert_eq!(s.pending.lock().unwrap().len(), 1);

    let out = registry::call(
        &s,
        "restore_ecu_flash",
        &json!({"expected_ecu_id": "52125A5007", "connection_epoch": 1}),
        "agent",
    )
    .expect("queued result, not error");
    assert_eq!(
        out["queued"], true,
        "restore ran without confirmation: {out}"
    );
    assert_eq!(s.pending.lock().unwrap().len(), 2);
}

#[test]
fn write_gates_refuse_without_connected_matching_ecu() {
    // caller "ui" bypasses the policy queue and executes the gate
    // layer directly: with no adapter at all, no bus traffic can start.
    let s = Session::start(30, None);
    thread::sleep(Duration::from_millis(300));
    let out = registry::call(
        &s,
        "flash_ecu_image",
        &json!({
            "profile": "denso-can-sh7058-1m-v1",
            "path": "C:/nowhere/x.ecu-flash.bin",
            "expected_image_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "expected_ecu_id": "52125A5007",
            "connection_epoch": 1
        }),
        "ui",
    );
    let err = out.expect_err("must refuse without a physical adapter");
    assert!(err.contains("no write traffic sent"), "unexpected: {err}");

    let out = registry::call(
        &s,
        "restore_ecu_flash",
        &json!({"expected_ecu_id": "52125A5007", "connection_epoch": 1}),
        "ui",
    );
    let err = out.expect_err("must refuse without a physical adapter");
    assert!(err.contains("no write traffic sent"), "unexpected: {err}");
}
