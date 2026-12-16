use std::time::{Duration, Instant};

use rt_comms::diagnostics::{Operation, Report};
use rt_comms::worker::WorkerCommand;
use serde_json::{Value, json};

use crate::{hub::Session, registry::ToolDef};

const TOOLS: [(&str, &str, Operation); 5] = [
    (
        "read_stored_dtcs",
        "Read stored fault codes, distinct from the active polling strip. Mock or experimental OBD on eligible OpenPort connections; stop logging first.",
        Operation::ReadStoredDtcs,
    ),
    (
        "read_freeze_frames",
        "Read stored fault snapshots with units (OBD frame zero only). Mock or experimental OBD on eligible OpenPort connections; stop logging first.",
        Operation::ReadFreezeFrames,
    ),
    (
        "clear_dtcs",
        "Clear emissions faults and freeze frames; resets readiness and may affect learning. Ignition on, engine off, parked. Requires explicit confirmation. Mock or experimental OBD on eligible OpenPort connections; stop logging first.",
        Operation::ClearDtcs,
    ),
    (
        "clear_ecm_memory",
        "General Subaru ECM reset, NOT selective. Can erase learning, DTCs, freeze frames and readiness. Save evidence first. Parked, ignition on, engine off, logging stopped. Experimental; human approval required.",
        Operation::ClearEcmMemory,
    ),
    (
        "clear_adaptations",
        "Reset simulated learned fuel trim and knock correction. Requires explicit confirmation. Physical ECU unsupported.",
        Operation::ClearAdaptations,
    ),
];

pub(crate) fn tools() -> impl Iterator<Item = ToolDef> {
    TOOLS.into_iter().map(|(name, desc, op)| {
        let mut schema = json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "expected_ecu_id": {"type":"string", "minLength":1},
                "connection_epoch": {"type":"integer", "minimum":1, "description":"Current worker_status connection_epoch"},
            },
            "required": ["expected_ecu_id", "connection_epoch"]
        });
        if op.mutates() {
            schema["properties"]["confirm"] = json!({"type":"boolean", "const":true});
            schema["required"].as_array_mut().unwrap().push(json!("confirm"));
        }
        ToolDef { name, desc, action: true, schema }
    })
}

pub(crate) fn operation(tool: &str) -> Option<Operation> {
    TOOLS
        .iter()
        .find(|(name, _, _)| *name == tool)
        .map(|(_, _, op)| *op)
}

pub(crate) fn execute(s: &Session, operation: Operation, args: &Value) -> Result<Value, String> {
    let fields = args
        .as_object()
        .ok_or("diagnostic arguments must be an object")?;
    let ecu = args["expected_ecu_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("expected_ecu_id is required; use worker_status")?;
    let epoch = args["connection_epoch"]
        .as_u64()
        .filter(|&e| e != 0)
        .ok_or("connection_epoch is required; use worker_status")?;
    let confirmed = args["confirm"].as_bool() == Some(true);
    if operation.mutates() && !confirmed {
        return Err("diagnostic mutation requires confirm: true".into());
    }
    if fields.len() != if operation.mutates() { 3 } else { 2 } {
        return Err("unexpected diagnostic arguments".into());
    }

    let simulated = s.worker.status.load().simulated_diagnostics;
    let (reply, rx) = std::sync::mpsc::channel();
    let budget = Duration::from_secs(8);
    s.worker
        .send(WorkerCommand::StoredDiagnostic {
            operation,
            expected_ecu_id: ecu.into(),
            connection_epoch: epoch,
            confirmed,
            deadline: Instant::now() + budget,
            reply,
        })
        .map_err(|e| e.to_string())?;
    let report = rx
        .recv_timeout(budget + Duration::from_millis(100))
        .map_err(|e| format!("stored diagnostic did not complete: {e}"))?
        .map_err(|e| e.to_string())?;
    if matches!(report, Report::MemoryClearAcknowledged) {
        return Ok(
            json!({"source":if simulated {"mock"} else {"ssm"},"ecu_id":ecu,"connection_epoch":epoch,"acknowledged":true,"learning_verified":false}),
        );
    }
    let physical = matches!(
        &report,
        Report::ObdCodes(_) | Report::ObdFrames(_) | Report::ObdClear { .. }
    );
    let mut out = match report {
        Report::MemoryClearAcknowledged => unreachable!(),
        Report::ObdCodes(codes) => json!({"stored_dtcs":codes}),
        Report::ObdFrames(frames) => json!({"freeze_frames":frames,"frame_number":0}),
        Report::ObdClear { remaining } => {
            json!({"acknowledged":true,"stored_dtcs":remaining,"clear_verified":remaining.is_empty()})
        }
        Report::StoredDtcs(codes) => json!({"stored_dtcs": codes}),
        Report::FreezeFrames(frames) => json!({"freeze_frames": frames}),
        Report::DtcsCleared {
            removed_dtcs,
            removed_frames,
        } => json!({"removed_dtcs": removed_dtcs, "removed_frames": removed_frames}),
        Report::AdaptationsCleared { before, after } => json!({"before": before, "after": after}),
    };
    out["source"] = json!(if physical { "obd" } else { "mock" });
    if physical {
        let codes: Vec<String> = out["stored_dtcs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        out["descriptions"] =
            json!(s.dtc_descriptions(ecu, rt_core::tunestore::DtcSource::SsmActive, &codes));
    }
    out["ecu_id"] = json!(ecu);
    out["connection_epoch"] = json!(epoch);
    Ok(out)
}
