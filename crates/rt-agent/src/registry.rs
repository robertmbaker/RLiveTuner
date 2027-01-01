//! Tool registry (SPEC.md §7.1): the single capability surface used by
//! the MCP server, the in-app chat agent, and (for actions) the UI.

use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use rt_comms::ssm_can::denso_backup::BackupProfile;
use rt_comms::worker::WorkerCommand;

use crate::args::{req_bool, req_str};
use crate::hub::Session;
use crate::policy::Policy;
use crate::tune_assist::{self, ACCEPT, REQUEST, REVERT};

mod catalog;
mod logcfg;
mod logging;
mod ramtune;
mod rom;
mod vehicles;

pub use catalog::{ToolDef, tools};
pub use ramtune::{RomCheck, ecu_rom_check, ram_of_open_rom, rom_edits_at_risk};
pub(crate) use ramtune::{allocated_table, open_rom_identity};
pub(crate) use rom::{ecu_cell_addr, find_table};

/// Tools that NEVER run without an explicit human confirmation, even
/// under Policy::Unattended (SPEC §14.4): the physical flash write
/// path is destructive by nature; the policy knob is not authority to
/// skip the human.
const ALWAYS_CONFIRM: &[&str] = &[
    REQUEST,
    REVERT,
    ACCEPT,
    "ramtune_load_table",
    "ramtune_enable",
    "ramtune_disable",
    "ramtune_release",
    "commit_live_tune_to_rom",
    "copy_ram_table_to_rom",
    "configure_wideband",
    crate::flash_write::TOOL,
    crate::flash_write::TOOL_RESTORE,
    "clear_ecm_memory",
];

/// Dispatch one tool call. `caller` is "ui" or "agent". Action tools
/// from agents pass the policy gate first; when queued under Confirm
/// the result reports the confirmation id and nothing runs yet.
pub fn call(s: &Session, name: &str, args: &Value, caller: &str) -> Result<Value, String> {
    if caller != "ui"
        && name == crate::flash_backup::TOOL_PHYSICAL
        && args["profile"].as_str() == Some(BackupProfile::BUNDLED_READ)
    {
        return Err(
            "This kernel build is untested on hardware. Start its reads by hand in the Editor tab"
                .into(),
        );
    }
    let def = tools()
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("unknown tool: {name}"))?;

    if def.action && caller == "agent" {
        if matches!(name, REQUEST | REVERT | ACCEPT) && s.policy() != Policy::ReadOnly {
            tune_assist::validate_request(s, name, args)?;
        }
        match s.policy() {
            Policy::ReadOnly => {
                s.audit(caller, name, args, "blocked(read-only)");
                return Err("policy: read-only mode, action tools are blocked".into());
            }
            Policy::Confirm | Policy::Unattended
                if ALWAYS_CONFIRM.contains(&name)
                    || (name == "edit_map_cells" && args["target"] == "ram")
                    || (name == "clear_dtcs" && args["confirm"] == true) =>
            {
                let id = s.next_confirm_id.fetch_add(1, Ordering::Relaxed);
                s.pending.lock().unwrap().push(crate::policy::Confirmation {
                    id,
                    tool: name.to_string(),
                    args: args.clone(),
                    caller: caller.to_string(),
                });
                s.audit(caller, name, args, "queued(always-confirm)");
                return Ok(json!({"queued": true, "confirmation_id": id,
                    "note": "SAFETY: this tool always requires explicit user approval in the AI pane, even under Unattended policy" }));
            }
            Policy::Confirm => {
                let id = s.next_confirm_id.fetch_add(1, Ordering::Relaxed);
                s.pending.lock().unwrap().push(crate::policy::Confirmation {
                    id,
                    tool: name.to_string(),
                    args: args.clone(),
                    caller: caller.to_string(),
                });
                s.audit(caller, name, args, "queued(confirm)");
                return Ok(json!({"queued": true, "confirmation_id": id,
                    "note": "user must approve in the AI pane before this runs"}));
            }
            Policy::Unattended => {}
        }
    }
    let out = exec(s, name, args);
    if def.action {
        audit_execution(s, caller, name, args, &out, "ok");
    }
    out
}

/// Re-run a user-approved confirmation (gate already passed).
pub fn run_approved(s: &Session, tool: &str, args: &Value) -> Result<Value, String> {
    let out = if s.policy() == Policy::ReadOnly && tool != REVERT {
        Err("Policy changed to read-only. The approved action was cancelled.".into())
    } else {
        exec(s, tool, args)
    };
    audit_execution(s, "agent", tool, args, &out, "ok(after-approval)");
    out
}

fn audit_execution(
    s: &Session,
    caller: &str,
    tool: &str,
    args: &Value,
    out: &Result<Value, String>,
    success: &str,
) {
    match out {
        Ok(_) => s.audit(caller, tool, args, success),
        Err(err) => s.audit(caller, tool, args, &format!("error: {err}")),
    }
}

fn exec(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    let alters_calibration = matches!(
        name,
        "open_rom"
            | "close_rom"
            | "save_rom"
            | "edit_map_cell"
            | "edit_map_cells"
            | "revert_map_table"
            | "edit_map_axis"
            | "copy_ram_table_to_rom"
            | "commit_live_tune_to_rom"
            | "ramtune_load_table"
            | "ramtune_enable"
            | "ramtune_disable"
            | "ramtune_release"
            | "ramtune_sync"
            | "ramtune_pull"
            | "configure_wideband"
            | "set_param_enabled"
            | "apply_logging_profile"
            | "set_dynamic_push_v2"
            | crate::flash_write::TOOL
            | crate::flash_write::TOOL_RESTORE
    );
    let _dispatch = if alters_calibration || matches!(name, REQUEST | ACCEPT) {
        Some(
            s.trial_dispatch
                .try_lock()
                .map_err(|_| "Another calibration or trial request is in progress")?,
        )
    } else {
        None
    };
    let trial = s.worker.trial.load_full();
    if trial.blocks_commit()
        && (matches!(
            name,
            "commit_live_tune_to_rom"
                | "copy_ram_table_to_rom"
                | "ramtune_enable"
                | "ramtune_load_table"
                | crate::flash_write::TOOL
                | crate::flash_write::TOOL_RESTORE
        ) || name == "edit_map_cells" && args["target"] == "ram")
    {
        return Err("Resolve the monitored trial or verify rollback before changing RAM or capturing a tune".into());
    }
    if trial.busy() && alters_calibration {
        return Err("Revert or finish the monitored RAM trial first".into());
    }
    if alters_calibration {
        *s.tune_review.lock().unwrap() = None;
    }
    if let Some(op) = crate::diagnostics::operation(name) {
        return crate::diagnostics::execute(s, op, args);
    }
    let st = s.worker.status.load_full();
    match name {
        "analyze_tune" => Ok(json!(tune_assist::analyze(s, &s.follow_moved_takes(args))?)),
        "tune_assist_status" if args.as_object().is_some_and(|a| a.is_empty()) => {
            Ok(tune_assist::status(s))
        }
        "tune_assist_status" => Err("tune_assist_status takes no arguments".into()),
        REQUEST | REVERT | ACCEPT => tune_assist::execute(s, name, args),
        "wideband_status" => Ok(s.wideband_status()),
        "wideband_ports" => rt_comms::wideband::ports().map(|ports| json!({"ports":ports})),
        "configure_wideband" => s.configure_wideband(args),
        "get_dtc_history" if args.as_object().is_some_and(|a| a.is_empty()) => {
            Ok(json!(s.dtc_history()?))
        }
        "get_dtc_history" => Err("get_dtc_history takes no arguments".into()),
        "capture_active_dtcs" => Ok(json!(s.capture_active_dtcs(args)?)),
        "list_interfaces" => Ok(json!(["mock", "openport"])),
        "worker_status" => Ok(json!({
            "state": st.state, "running": st.running, "connected": st.connected,
            "security_unlocked": st.security_unlocked,
            "actual_sample_hz": st.actual_sample_hz, "target_sample_hz": st.target_sample_hz,
            "total_samples": st.total_samples, "dropped_samples": st.dropped_samples,
            "write_errors": st.write_errors, "ecu_id": st.ecu_id,
            "connection_epoch": st.connection_epoch,
            "mock_flash_profile": (st.connected && st.mock_flash_backup).then_some(rt_comms::mock_flash::FlashProfile::NAME),
            "ecu_backup_profile": st.denso_backup,
            "flash_method": st.flash_method,
            "flash_kernel": BackupProfile::detect_kernel(st.denso_backup).map(|k| json!({
                "profile": k.profile.spec().name,
                "file": k.profile.kernel_file(),
                "sha256": k.profile.kernel_sha256(),
                "write_blocked": k.write_blocked,
            })),
            "write_unfinished": st.write_unfinished,
            "stored_diagnostics": if !st.connected { "disconnected" } else if st.simulated_diagnostics { "mock" } else if st.obd_candidate { "obd_experimental" } else { "unsupported" },
            "poll_errors": st.write_errors, "poll_timeouts": st.poll_timeouts,
            "last_poll_error": st.last_poll_error, "poll_addresses": st.poll_addresses,
            "interface": st.interface, "protocol": st.protocol,
            "push_hz": st.push_hz,
            "push_frames": st.dynamic_push_v2.frames,
        })),
        "log_stats" => Ok(json!({
            "total_samples": st.total_samples, "dropped_samples": st.dropped_samples,
            "target_hz": st.target_sample_hz, "actual_hz": st.actual_sample_hz,
            "recording": s.recording(), "csv_path": s.recording_file(),
            "history_frames": s.history.lock().unwrap().len(),
        })),
        "list_parameters" | "get_parameter" => logging::parameters(s, name, args),
        "read_log_window" => logging::read_log_window(s, args),
        "list_dtcs" => Ok(json!((s.worker.latest.load_full()).dtc_active.clone())),
        "ecu_patch_catalog" => {
            let rt = s.worker.ramtune.load_full();
            Ok(json!({
                "ecu_id": st.connected.then_some(&st.ecu_id),
                "connection_epoch": st.connected.then_some(st.connection_epoch),
                "capabilities": rt_core::patch_catalog::catalog(&st, &rt),
            }))
        }
        "tune_state" => ramtune::tune_state(s),
        "session_summary" => Ok(json!({
            "driver": st.interface, "protocol": st.protocol, "ecu_id": st.ecu_id,
            "policy": s.policy().as_str(), "recording": s.recording(),
            "params": s.column_list().len(), "params_source": st.params_source,
            "mcp_port": s.mcp_port.load(Ordering::Relaxed),
        })),
        // ---- actions ----
        "connect" => {
            let d = req_str(args, "driver")?;
            let label = s.connect(d)?;
            Ok(
                json!({"interface": label, "note": "adapter attached + link attempted; press start_logging to poll on it"}),
            )
        }
        "disconnect" => {
            s.disconnect()?;
            Ok(json!({"disconnected": true}))
        }
        "start_logging" if st.write_unfinished => Err(
            "A flash write did not finish. Retry it or restore the backup before logging, and do not power-cycle the ECU".into(),
        ),
        "start_logging" => {
            s.command(WorkerCommand::Start);
            Ok(json!({"started": true}))
        }
        "stop_logging" => {
            s.command(WorkerCommand::Stop);
            Ok(json!({"stopped": true}))
        }
        "set_param_enabled" => logging::set_param_enabled(s, args),
        "security_unlock" => {
            s.command(WorkerCommand::Unlock);
            Ok(json!({"requested": true}))
        }
        "ramtune_load_table" => ramtune::ramtune_load_table(s, args),
        "ramtune_enable" => ramtune::ramtune_run(s, args, true),
        "ramtune_disable" => ramtune::ramtune_run(s, args, false),
        "ramtune_release" => ramtune::ramtune_release(s, args),
        "ramtune_pull" => ramtune::ramtune_pull(s),
        "commit_live_tune_to_rom" => ramtune::commit_live_tune_to_rom(s, args),
        "get_marker_trigger" => logging::get_marker_trigger(s, args),
        "set_marker_trigger" => logging::set_marker_trigger(s, args),
        "set_marker_test" => logging::set_marker_test(s, args),
        "add_log_marker" => logging::add_log_marker(s, args),
        "set_recording" => {
            let on = req_bool(args, "on")?;
            if on {
                s.set_recording(true)?;
            } else {
                s.finish_recording(); // the caller may read the file at once
            }
            Ok(json!({"recording": on, "csv_path": s.recording_file()}))
        }
        "get_gauge_dashboard" => Ok(json!(s.gauge_dashboard()?)),
        "set_gauge_dashboard" => logging::set_gauge_dashboard(s, args),
        "list_logging_params" => logging::list_logging_params(s),
        "get_dynamic_push_v2" => Ok(json!(s.worker.status.load().dynamic_push_v2)),
        "set_dynamic_push_v2" => logging::set_dynamic_push_v2(s, args),
        // ---- logging profiles (named param selections) ----
        "list_logging_profiles" => logging::list_logging_profiles(s),
        "save_logging_profile" => logging::save_logging_profile(s, args),
        "apply_logging_profile" => logging::apply_logging_profile(s, args),
        "delete_logging_profile" => logging::delete_logging_profile(s, args),
        "open_rom" => rom::open_rom(s, args),
        "compare_rom_revisions" => crate::rom_compare::revisions(s, args),
        "compare_rom_to_ecu_flash" => crate::rom_compare::ecu_flash(s, args),
        crate::flash_backup::TOOL => crate::flash_backup::execute(s, args),
        crate::flash_backup::TOOL_PHYSICAL => crate::flash_backup::execute_physical(s, args),
        crate::flash_write::TOOL => crate::flash_write::execute(s, args),
        crate::flash_write::TOOL_RESTORE => crate::flash_write::execute_restore(s, args),
        "read_ram_block" => ramtune::read_ram_snapshot(s, args),
        "close_rom" => rom::close_rom(s, args),
        "list_rom_tables" => rom::list_rom_tables(s, args),
        "get_rom_table" => rom::get_rom_table(s, args),
        "edit_map_cell" => rom::edit_map_cell(s, args),
        "revert_map_table" => rom::revert_map_table(s, args),
        "edit_map_cells" => crate::map_edit::execute(s, args),
        "copy_ram_table_to_rom" => ramtune::copy_ram_table_to_rom(s, args),
        "save_rom" => rom::save_rom(s, args),
        "edit_map_axis" => rom::edit_map_axis(s, args),
        "ramtune_sync" => ramtune::ramtune_sync(s),
        "compare_csv_logs" => crate::log_tools::compare_csv_logs(&s.follow_moved_takes(args)),
        "read_csv_log" => logging::read_csv_log(&s.follow_moved_takes(args)),
        "list_vehicles" => vehicles::list_vehicles(s),
        "get_vehicle" => vehicles::get_vehicle(s, args),
        "create_vehicle" => vehicles::create_vehicle(s, args),
        "update_vehicle" => vehicles::update_vehicle(s, args),
        "file_log_to_vehicle" => vehicles::file_log_to_vehicle(s, args),
        "list_logcfg_params" => logcfg::list_logcfg_params(s, args),
        "generate_logcfg" | "save_logcfg" => logcfg::build(s, name, args),
        other => Err(format!("unimplemented tool: {other}")),
    }
}

pub(crate) fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        v
    }
}
