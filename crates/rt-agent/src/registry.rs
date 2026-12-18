//! Tool registry (SPEC.md §7.1): the single capability surface used by
//! the MCP server, the in-app chat agent, and (for actions) the UI.

use std::path::Path;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use rt_comms::worker::{WorkerCommand, read_log_csv};
use rt_core::logcfg::{
    LogCfgOptions, LogCfgParamSelection, LogCfgProtocol, LogCfgTrigger, OP2_MAX_PARAMS,
    generate_logcfg as build_logcfg,
};
use rt_core::loggerdef::LoggerDef;
use rt_core::mapops;
use rt_core::maps::{RomDoc, eval_formula, load_defs_for_rom};
use rt_core::tunestore::{LogProfile, Store};

use crate::hub::Session;
use crate::policy::Policy;

pub struct ToolDef {
    pub name: &'static str,
    pub desc: &'static str,
    /// action tools mutate state / touch the ECU: policy-gated + audited
    pub action: bool,
    pub schema: Value,
}

pub fn tools() -> Vec<ToolDef> {
    use ToolDef as T;
    let mut tools = vec![
        // ---- read tools (always allowed) ----
        T {
            name: "list_interfaces",
            desc: "available PHY drivers",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "worker_status",
            desc: "comms worker state, rate, drops, ecu id",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "list_parameters",
            desc: "logged params with live values",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "get_parameter",
            desc: "one param's live value",
            action: false,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "read_log_window",
            desc: "recent log frames (downsampled)",
            action: false,
            schema: json!({"type":"object","properties":{"seconds":{"type":"number"}}}),
        },
        T {
            name: "log_stats",
            desc: "sample counts / rate / drops",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "list_dtcs",
            desc: "cached active DTCs from Logger; does not scan or save",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "session_summary",
            desc: "hub summary: policy, csv, mcp port",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "wideband_status",
            desc: "External wideband state, current lambda/AFR, sample age and selected vehicle settings. No serial I/O.",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "wideband_ports",
            desc: "List available serial port names excluding identified OpenPort adapters. Does not open ports.",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "configure_wideband",
            desc: "Use vehicle_epoch from wideband_status. start/save serial config; analyze or save_analysis with analysis settings. simulate requires mock and config. analyze/simulate require connection_epoch. Stop closes both. Requires approval.",
            action: true,
            schema: json!({"type":"object","required":["operation","vehicle_epoch"],"properties":{
                "operation":{"enum":["start","stop","save","analyze","save_analysis","simulate"]},
                "vehicle_epoch":{"type":"integer"},"connection_epoch":{"type":"integer"},
                "scenario":{"enum":["fixed","sweep","step","warmup","calibration","fault","dropout","corrupt","disagreement","delayed"]},
                "analysis":{"type":"object","properties":{
                    "primary":{"enum":["serial","ecu"]},"input":{"enum":["off","left","right","merp_left","merp_right","merp_lambda"]},
                    "target":{"enum":["off","closed_loop"]},"points":{"type":"array","items":{"type":"array","items":{"type":"number"},"minItems":2,"maxItems":2}},
                    "stoich":{"type":"number"},"delay_ms":{"type":"integer"},"offset":{"type":"number"},"tolerance":{"type":"number"}}},
                "config":{"type":"object","required":["port","protocol","stoich"],"properties":{"port":{"type":"string"},"protocol":{"enum":["aem_afr","aem_lambda","aem_status","innovate"]},"stoich":{"type":"number","minimum":5,"maximum":22}}}}}),
        },
        T {
            name: "ecu_patch_catalog",
            desc: "Cached ECU patch capabilities: unknown, not_detected (stock signature), advertised or verified. MerpMod signatures verify installed features, not active modes. No bus requests from this tool.",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "tune_state",
            desc: "MerpMod RAM manager snapshot (verified capacity, allocated, active, pending tables); no bus requests",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "list_rom_tables",
            desc: "tables from the opened ROM's matched defs: name, addr, size, editable, modified",
            action: false,
            schema: json!({"type":"object","properties":{"filter":{"type":"string"}}}),
        },
        T {
            name: "get_rom_table",
            desc: "decoded axes + engineering cells of one ROM table",
            action: false,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"scale_idx":{"type":"integer"}},"required":["name"]}),
        },
        T {
            name: "compare_rom_revisions",
            desc: "Read-only table/definition diff (after minus before). Omit before for the opened baseline and after for current open edits; otherwise each source is a local ROM path or archived vehicle/revision plus its definitions. Supply an exact table name for per-cell detail.",
            action: false,
            schema: json!({"type":"object","$defs":{"source":{"type":"object","properties":{
                "rom_path":{"type":"string"},"vehicle_id":{"type":"string"},"revision_id":{"type":"string"},"defs_path":{"type":"string"}},
                "required":["defs_path"],"oneOf":[{"required":["rom_path"]},{"required":["vehicle_id","revision_id"]}]}},"properties":{
                "before":{"$ref":"#/$defs/source"},"after":{"$ref":"#/$defs/source"},"table":{"type":"string"},"scale_idx":{"type":"integer","minimum":0}}}),
        },
        T {
            name: crate::flash_backup::TOOL,
            desc: "Back up a synthetic full flash image over in-process mock CAN only. Stop logging; use the mock_flash_profile, ECU ID and epoch reported by worker_status. Creates a new absolute *.mock-flash.bin file; never reads physical flash or overwrites files.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"profile":{"type":"string","enum":[rt_comms::mock_flash::FlashProfile::NAME]},"path":{"type":"string"},"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0}},"required":["profile","path","expected_ecu_id","connection_epoch"]}),
        },
        T {
            name: crate::flash_backup::TOOL_PHYSICAL,
            desc: "Read the ENTIRE physical ECU flash over the Subaru DensoCAN kernel path (read-only; bench only). The ECU enters its bootloader (power-cycle the ECU when prompted: ignition off, then on) then runs the verified external bench kernel for reading. The SSM application is suspended during the read: stop logging first. Use the ecu_backup_profile, ECU ID and connection_epoch reported by worker_status. Creates a new absolute *.ecu-flash.bin file; never writes the ECU. The application resumes only after an ignition power-cycle.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"profile":{"type":"string","enum":[rt_comms::ssm_can::denso_backup::BackupProfile::NAME_SH7058]},"path":{"type":"string"},"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0}},"required":["profile","path","expected_ecu_id","connection_epoch"]}),
        },
        T {
            name: crate::flash_write::TOOL,
            desc: "PHYSICAL FLASH WRITE over the Subaru DensoCAN kernel path (bench only; SPEC §14). Refuses unless: identified ECU + epoch match worker_status, the profile is writable, the image is exactly the profile size with a caller-echoed SHA-256, and the quad checksum closes or is CORRECTED IN MEMORY (edited ROMs: on by default — the result carries checksum_repair {stored,required} and image_sha256 becomes the sha256 of the bytes actually written; fix_checksum:false restores the hard refusal). A prior READ is NOT required: writing works with no backup on record (the result then warns there is no on-bus recovery source); a RECORDED backup's file integrity is still verified when present, and restore_ecu_flash still requires one. dry_run defaults true (kernel DISABLE mode: full pipeline, flash untouched). ALWAYS requires explicit user confirmation, even under Unattended policy. Real writes verify every byte via the resident kernel before restart. Power-cycle only after success to start the application.  Real writes gate ONLY on the adapter-measured VBATT supply (OpenPort VBAT pin, >= 11.5 V, re-checked before FLASH_ENABLE and before every block write); a real write is also refused when the adapter cannot read VBATT. The kernel's 0x04 reading is an ECU-side sense point (apparently post-regulator) and NEVER gates — logged for forensics only.  voltage_floor_override=true only when the operator has verified supply at the ECU pins.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"profile":{"type":"string","enum":[rt_comms::ssm_can::denso_backup::BackupProfile::NAME_SH7058]},"path":{"type":"string"},"expected_image_sha256":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0},"dry_run":{"type":"boolean"},"voltage_floor_override":{"type":"boolean"},"fix_checksum":{"type":"boolean"}},"required":["profile","path","expected_image_sha256","expected_ecu_id","connection_epoch"]}),
        },
        T {
            name: crate::flash_write::TOOL_RESTORE,
            desc: "Write back the exact full-ECU backup published by backup_ecu_flash (recovery / restore). The recorded backup survives reconnects; the file is re-hashed against the publish-time record AND the worker's backup record before any bus traffic. A recorded backup is REQUIRED here (unlike flash_ecu_image, which may run with none). dry_run defaults true; ALWAYS requires explicit user confirmation under every policy. voltage_floor_override applies as for flash_ecu_image.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0},"dry_run":{"type":"boolean"},"voltage_floor_override":{"type":"boolean"},"fix_checksum":{"type":"boolean"}},"required":["expected_ecu_id","connection_epoch"]}),
        },
        T {
            name: "compare_rom_to_ecu_flash",
            desc: "Read-only app-mode ECU I/O after verifying the open ROM's calibration ID. Compare an exact table (cells and addressable axes) or 1–4096 bytes at a ROM file offset. This never flashes, unlocks, or registers RAM tables.",
            action: true,
            schema: json!({"type":"object","properties":{"table":{"type":"string"},"offset":{"type":"integer","minimum":0},
                "length":{"type":"integer","minimum":1,"maximum":4096},"scale_idx":{"type":"integer","minimum":0}},
                "oneOf":[{"required":["table"],"not":{"anyOf":[{"required":["offset"]},{"required":["length"]}]}},{"required":["offset","length"],"not":{"required":["table"]}}]}),
        },
        // ---- action tools (policy-gated, audited) ----
        T {
            name: "read_ram_block",
            desc: "Read a 1–64 byte block of A2TB000N on-chip RAM over the existing ECU connection. Read-only bus operation; no MMIO, flash, unlock or writes. Returns hex in address order; multi-request reads are not atomic.",
            action: true,
            schema: json!({"type":"object","properties":{"address":{"type":"string","description":"0x-prefixed 24-bit or full RAM address, e.g. 0xFFFF3B00"},"length":{"type":"integer","minimum":1,"maximum":rt_comms::worker::RAM_SNAPSHOT_MAX_BYTES},"expected_ecu_id":{"type":"string","enum":["52125A5007"]}},"required":["address","length","expected_ecu_id"],"additionalProperties":false}),
        },
        T {
            name: "open_rom",
            desc: "open a ROM image + MeRp/RomRaider defs XML (local files only, never touches the ECU)",
            action: false,
            schema: json!({"type":"object","properties":{"rom_path":{"type":"string"},"defs_path":{"type":"string"}},"required":["rom_path","defs_path"]}),
        },
        T {
            name: "edit_map_cell",
            desc: "edit one ROM table cell (engineering value; in-memory until save_rom)",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"x":{"type":"integer"},"y":{"type":"integer"},"value":{"type":"number"},"scale_idx":{"type":"integer"}},"required":["name","x","y","value"]}),
        },
        T {
            name: "revert_map_table",
            desc: "revert one table's cells+axes to the original bytes",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "edit_map_cells",
            desc: "batch op on selected cells: set/add/multiply/increment/decrement/increment_raw/decrement_raw/revert/interp_horizontal/interp_vertical/interp_2d; target rom (default) or ram",
            action: true,
            schema: json!({"type":"object","properties":{
                "name":{"type":"string"},"op":{"type":"string"},"value":{"type":"number"},
                "rect":{"type":"object","properties":{"x0":{"type":"integer"},"y0":{"type":"integer"},"x1":{"type":"integer"},"y1":{"type":"integer"}}},
                "cells":{"type":"array","items":{"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2}},
                "target":{"type":"string","enum":["rom","ram"]},"scale_idx":{"type":"integer"}},
                "required":["name","op"]}),
        },
        T {
            name: "copy_ram_table_to_rom",
            desc: "single-op RAM->ROM copy: pull the ECU window and bake ONE table's live bytes into the ROM model; save_rom to persist",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"pull":{"type":"boolean"},"wait_ms":{"type":"integer"}},"required":["name"]}),
        },
        T {
            name: "save_rom",
            desc: "write the edited ROM to disk (original path unless path given)",
            action: true,
            schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        },
        T {
            name: "close_rom",
            desc: "close the opened ROM image (discards unsaved edits)",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "connect",
            desc: "attach a comms adapter by name (mock | openport) and open the ECU link; only one adapter is attached at a time (connecting swaps any live one out); disconnect first to go cable-free",
            action: true,
            schema: json!({"type":"object","properties":{"driver":{"type":"string"}},"required":["driver"]}),
        },
        T {
            name: "disconnect",
            desc: "detach the connected adapter (PHY closed, no bus path); logging pauses until a new connect",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "start_logging",
            desc: "start the logging poll loop",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "stop_logging",
            desc: "stop the logging poll loop",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "set_param_enabled",
            desc: "enable/disable one logged param",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"enabled":{"type":"boolean"}},"required":["name","enabled"]}),
        },
        T {
            name: "security_unlock",
            desc: "request 0x27 security access",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "ramtune_load_table",
            desc: "copy an editable ROM table into an ECU RAM slot (register + allocate; prerequisite for running it from RAM)",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "ramtune_enable",
            desc: "run a loaded table from RAM; rejected until ramtune_load_table completed",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "ramtune_disable",
            desc: "stop running a table from RAM (ECU switches back to the ROM copy)",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "ramtune_release",
            desc: "release a table's RAM slot (must not be running from RAM)",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "ramtune_pull",
            desc: "re-read the ECU RAM-tune window; adopts tables allocated in earlier sessions (RAM_PERSIST) with their live bytes",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "commit_live_tune_to_rom",
            desc: "bake the ECU's live RAM table bytes into the open ROM image (the live-tune end step); then save_rom to a NEW file for flashing",
            action: true,
            schema: json!({"type":"object","properties":{"pull":{"type":"boolean"},"wait_ms":{"type":"integer"}}}),
        },
        T {
            name: "get_marker_trigger",
            desc: "read the active vehicle's marker trigger, supported keys, live ECU switch definitions and test level; optionally read another vehicle's saved trigger",
            action: false,
            schema: json!({"type":"object","properties":{"vehicle_id":{"type":"string"}}}),
        },
        T {
            name: "set_marker_trigger",
            desc: "save Off, Keyboard, or an allowlisted driver switch from the connected ECU's active logger definitions for a vehicle (default: open vehicle)",
            action: true,
            schema: json!({"type":"object","properties":{"vehicle_id":{"type":"string"},"trigger":{"oneOf":[
                {"type":"object","properties":{"mode":{"const":"off"}},"required":["mode"],"additionalProperties":false},
                {"type":"object","properties":{"mode":{"const":"keyboard"},"key":{"enum":rt_core::marker::MARKER_KEYS}},"required":["mode","key"],"additionalProperties":false},
                {"type":"object","properties":{"mode":{"const":"ecu_switch"},"switch_id":{"type":"string"}},"required":["mode","switch_id"],"additionalProperties":false}
            ]}},"required":["trigger"]}),
        },
        T {
            name: "set_marker_test",
            desc: "turn stationary trigger testing on/off without recording a marker; an ECU switch test reads only its defined byte when stopped",
            action: true,
            schema: json!({"type":"object","properties":{"enabled":{"type":"boolean"}},"required":["enabled"]}),
        },
        T {
            name: "add_log_marker",
            desc: "add a timestamped marker to the current CSV take regardless of the configured trigger",
            action: true,
            schema: json!({"type":"object","properties":{"label":{"type":"string","maxLength":120}}}),
        },
        T {
            name: "set_recording",
            desc: "start/stop CSV recording",
            action: true,
            schema: json!({"type":"object","properties":{"on":{"type":"boolean"}},"required":["on"]}),
        },
        T {
            name: "list_logging_params",
            desc: "every loggable param: name, unit, currently logging",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "get_gauge_dashboard",
            desc: "Read the Logger gauge layout, currently logged channel and unit choices, and fresh readings (index-aligned with gauges; null when unavailable).",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "set_gauge_dashboard",
            desc: "Replace the ordered Logger gauge layout and mute setting; use exact channel/unit pairs from get_gauge_dashboard. Thresholds are in those units and ordered low critical < low warning < high warning < high critical. Critical alerts are optional and one-shot.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"required":["gauges"],"properties":{
                "muted":{"type":"boolean","default":false},
                "gauges":{"type":"array","maxItems":rt_core::gauges::MAX_GAUGES,"items":{
                    "type":"object","additionalProperties":false,"required":["channel","unit","min","max"],"properties":{
                        "channel":{"type":"string"},"unit":{"type":"string"},"min":{"type":"number"},"max":{"type":"number"},
                        "low_warning":{"type":["number","null"]},"low_critical":{"type":["number","null"]},
                        "high_warning":{"type":["number","null"]},"high_critical":{"type":["number","null"]},
                        "hysteresis":{"type":"number","minimum":0,"default":0},
                        "debounce_ms":{"type":"integer","minimum":0,"maximum":60000,"default":200},
                        "audible":{"type":"boolean","default":false}
                    }
                }}
            }}),
        },
        T {
            name: "get_dynamic_push_v2",
            desc: "inspect the telemetry v2 catalog, eligible parameters, selected rates, freshness and host-side COMMIT diagnostics",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "set_dynamic_push_v2",
            desc: "Set the Logger Push rates for exact catalog-matched ordinary parameters (max 12 at 100 Hz, 48 at 20 Hz). Empty clears Push. Polling remains available.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"channels":{"type":"array","maxItems":rt_core::dynamic_push_v2::MAX_FAST + rt_core::dynamic_push_v2::MAX_SLOW,"items":{"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"hz":{"enum":[20,100]}},"required":["name","hz"]}}},"required":["channels"]}),
        },
        T {
            name: "list_logging_profiles",
            desc: "saved named logging profiles (param sets for repeatable sessions)",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "save_logging_profile",
            desc: "create/overwrite a named logging profile: the EXACT param names that should log for a tuning task (e.g. 'knock pull', 'warmup AFR'). Pick from list_logging_params.",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"params":{"type":"array","items":{"type":"string"}},"notes":{"type":"string"}},"required":["name","params"]}),
        },
        T {
            name: "apply_logging_profile",
            desc: "make the live logging set exactly one saved profile's params",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        T {
            name: "delete_logging_profile",
            desc: "remove a saved logging profile",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
        },
        // ---- map axis editing + RAM-tune sync ----
        T {
            name: "edit_map_axis",
            desc: "edit one X or Y axis breakpoint of an editable ROM table (engineering value; in-memory until save_rom)",
            action: true,
            schema: json!({"type":"object","properties":{
                "name":{"type":"string"},
                "axis":{"type":"string","enum":["x","y"]},
                "index":{"type":"integer"},
                "value":{"type":"number"}
            },"required":["name","axis","index","value"]}),
        },
        T {
            name: "ramtune_sync",
            desc: "verify the connected ECU's ROM matches the open ROM; if it matches, probe dynamic RAM tuning and register/adopt every table already in ECU RAM",
            action: true,
            schema: json!({"type":"object","properties":{}}),
        },
        // ---- recorded OpenPort 2.0 CSV log analysis ----
        T {
            name: "compare_csv_logs",
            desc: "compare saved OpenPort CSV logs: signed A minus B, optional multi-file overlay points, and session metrics (observed peak boost, sample-aligned mean AFR delta, knock hits, heuristic pulls). A is elapsed-time reference; positive offsets move a file later. No bridging missing cells or long gaps, extrapolation, or unit conversion.",
            action: false,
            schema: json!({"type":"object","properties":{
                "path_a":{"type":"string"}, "path_b":{"type":"string"},
                "b_offset_s":{"type":"number","default":0}, "max_gap_s":{"type":"number","default":0.25},
                "assume_same_untagged_units":{"type":"boolean","default":false},
                "channels":{"type":"array","items":{"type":"string"},"description":"normalized lane names, optionally with [unit]; omit for all, [] for session metrics only"},
                "overlays":{"type":"array","maxItems":6,"items":{"type":"object","properties":{"path":{"type":"string"},"offset_s":{"type":"number"}},"required":["path"]}},
                "start_s":{"type":"number"},"end_s":{"type":"number"},
                "max_points":{"type":"integer","minimum":0,"maximum":1000,"default":0,"description":"maximum points per trace, zero for summary only; optional time bounds trim returned points, not statistics"}
            },"required":["path_a","path_b"]}),
        },
        T {
            name: "read_csv_log",
            desc: "read an OpenPort 2.0 CSV log file (sample,time,...): returns duration, column stats (min/max/mean), and downsampled rows for an optional [start_s, end_s] window and column subset",
            action: false,
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},
                "columns":{"type":"array","items":{"type":"string"}},
                "start_s":{"type":"number"},
                "end_s":{"type":"number"},
                "max_rows":{"type":"integer"}
            },"required":["path"]}),
        },
        // ---- vehicles / tune & log manager ----
        T {
            name: "list_vehicles",
            desc: "list all vehicles in the tune/log manager store with ECU/ROM IDs, mods, and revision/log counts",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "get_vehicle",
            desc: "get full metadata, tune revision history, and filed logs for one vehicle",
            action: false,
            schema: json!({"type":"object","properties":{"vehicle_id":{"type":"string"}},"required":["vehicle_id"]}),
        },
        T {
            name: "create_vehicle",
            desc: "create a new vehicle record in the tune/log manager store",
            action: true,
            schema: json!({"type":"object","properties":{
                "make":{"type":"string"},"model":{"type":"string"},"year":{"type":"string"},
                "owner":{"type":"string"},"ecu_id":{"type":"string"},"rom_id":{"type":"string"},
                "vin":{"type":"string"},"mileage":{"type":"string"},
                "mods":{"type":"array","items":{"type":"string"}},"notes":{"type":"string"}
            },"required":["make","model","year"]}),
        },
        T {
            name: "update_vehicle",
            desc: "update metadata fields on an existing vehicle record",
            action: true,
            schema: json!({"type":"object","properties":{
                "vehicle_id":{"type":"string"},
                "make":{"type":"string"},"model":{"type":"string"},"year":{"type":"string"},
                "owner":{"type":"string"},"ecu_id":{"type":"string"},"rom_id":{"type":"string"},
                "vin":{"type":"string"},"mileage":{"type":"string"},
                "mods":{"type":"array","items":{"type":"string"}},"notes":{"type":"string"}
            },"required":["vehicle_id"]}),
        },
        T {
            name: "file_log_to_vehicle",
            desc: "copy/file a recorded OpenPort 2.0 CSV log under a vehicle (enforces ECU-ID gate)",
            action: true,
            schema: json!({"type":"object","properties":{
                "vehicle_id":{"type":"string"},"csv_path":{"type":"string"},
                "note":{"type":"string"},"ecu_id":{"type":"string"}
            },"required":["vehicle_id","csv_path"]}),
        },
        // ---- OpenPort 2.0 standalone SD logcfg.txt generator ----
        T {
            name: "list_logcfg_params",
            desc: "list available OpenPort 2.0 logcfg.txt parameters, switches, calculated params, conversions, and ECU IDs from the loaded logger defs (or a given logger_xml path)",
            action: false,
            schema: json!({"type":"object","properties":{
                "ecu_id":{"type":"string"},"filter":{"type":"string"},
                "include_calc":{"type":"boolean"},"include_switches":{"type":"boolean"},
                "logger_xml":{"type":"string"}
            }}),
        },
        T {
            name: "generate_logcfg",
            desc: "generate an OpenPort 2.0 standalone microSD logcfg.txt in memory (returns text, param_count, warnings)",
            action: false,
            schema: json!({"type":"object","properties":{
                "ecu_id":{"type":"string"},
                "protocol":{"type":"string","enum":["ssmcan","ssmk"]},
                "trigger":{"type":"string","enum":["defogger","engine_running","always_on"]},
                "zero_sample_count":{"type":"boolean"},
                "zero_time_count":{"type":"boolean"},
                "debug_noout":{"type":"boolean"},
                "logger_xml":{"type":"string"},
                "params":{"type":"array","items":{"type":"object","properties":{
                    "id":{"type":"string"},"units":{"type":"string"},"sampgroup":{"type":"integer"}
                },"required":["id"]}}
            },"required":["params"]}),
        },
        T {
            name: "save_logcfg",
            desc: "generate an OpenPort 2.0 standalone logcfg.txt and write it to disk (e.g. root of the OpenPort 2.0 microSD card)",
            action: true,
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},
                "ecu_id":{"type":"string"},
                "protocol":{"type":"string","enum":["ssmcan","ssmk"]},
                "trigger":{"type":"string","enum":["defogger","engine_running","always_on"]},
                "zero_sample_count":{"type":"boolean"},
                "zero_time_count":{"type":"boolean"},
                "debug_noout":{"type":"boolean"},
                "logger_xml":{"type":"string"},
                "params":{"type":"array","items":{"type":"object","properties":{
                    "id":{"type":"string"},"units":{"type":"string"},"sampgroup":{"type":"integer"}
                },"required":["id"]}}
            },"required":["path","params"]}),
        },
    ];
    tools.extend(crate::diagnostics::tools());
    tools.extend([
        T { name: "get_dtc_history", desc: "Read the open saved vehicle's combined DTC reports, code descriptions and capture context. Works offline.", action: false,
            schema: json!({"type":"object","additionalProperties":false}) },
        T { name: "capture_active_dtcs", desc: "Scan active SSM and stored emissions codes together with available freeze frames. Check stored.status for availability. File one report for the open saved vehicle. Pass the exact target fields from get_dtc_history.capture_target.", action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{
                "vehicle_id":{"type":"string"},"vehicle_epoch":{"type":"integer"},"connection_epoch":{"type":"integer"},
                "expected_ecu_id":{"type":"string"},"mileage_mi":{"type":"integer","minimum":0}
            },"required":["vehicle_id","vehicle_epoch","connection_epoch","expected_ecu_id"]}) },
    ]);
    tools
}

/// Tools that NEVER run without an explicit human confirmation, even
/// under Policy::Unattended (SPEC §14.4): the physical flash write
/// path is destructive by nature; the policy knob is not authority to
/// skip the human.
const ALWAYS_CONFIRM: &[&str] = &[
    "configure_wideband",
    crate::flash_write::TOOL,
    crate::flash_write::TOOL_RESTORE,
    "clear_ecm_memory",
];

/// Dispatch one tool call. `caller` is "ui" or "agent". Action tools
/// from agents pass the policy gate first; when queued under Confirm
/// the result reports the confirmation id and nothing runs yet.
pub fn call(s: &Session, name: &str, args: &Value, caller: &str) -> Result<Value, String> {
    if caller != "ui" && name == crate::flash_backup::TOOL_PHYSICAL
        && args["profile"].as_str() == Some(rt_comms::ssm_can::denso_backup::BackupProfile::BUNDLED_READ)
    {
        return Err("Experimental bundled reads require manual selection in Diagnostics".into());
    }
    let def = tools()
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("unknown tool: {name}"))?;

    if def.action && caller == "agent" {
        match s.policy() {
            Policy::ReadOnly => {
                s.audit(caller, name, args, "blocked(read-only)");
                return Err("policy: read-only mode, action tools are blocked".into());
            }
            Policy::Confirm | Policy::Unattended
                if ALWAYS_CONFIRM.contains(&name)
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
                    "note": "SAFETY: this tool always requires explicit user approval in the Agent tab, even under Unattended policy" }));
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
                    "note": "user must approve in the Agent tab before this runs"}));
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
    let out = exec(s, tool, args);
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
        Err(err)
            if tool == "capture_active_dtcs"
                || tool == crate::flash_backup::TOOL
                || tool == crate::flash_backup::TOOL_PHYSICAL
                || tool == crate::flash_write::TOOL
                || tool == crate::flash_write::TOOL_RESTORE
                || crate::diagnostics::operation(tool).is_some() =>
        {
            s.audit(caller, tool, args, &format!("error: {err}"));
        }
        Err(_) => {}
    }
}

fn read_ram_snapshot(s: &Session, args: &Value) -> Result<Value, String> {
    use rt_comms::worker::ram_snapshot_wire_address;
    use std::time::{Duration, Instant};

    let fields = args.as_object().ok_or("expected RAM snapshot arguments")?;
    if fields.len() != 3 {
        return Err("supply only address, length and expected_ecu_id".into());
    }
    let digits = args["address"]
        .as_str()
        .and_then(|a| a.strip_prefix("0x").or_else(|| a.strip_prefix("0X")))
        .filter(|d| matches!(d.len(), 6 | 8) && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("address must be a 0x-prefixed six- or eight-digit hex address")?;
    let address = u32::from_str_radix(digits, 16).map_err(|e| e.to_string())?;
    let length = args["length"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("invalid length")?;
    let wire_address = ram_snapshot_wire_address(address, length)
        .ok_or("RAM snapshot span must be within A2TB000N RAM (1–64 bytes)")?;
    let ecu = args["expected_ecu_id"]
        .as_str()
        .ok_or("expected_ecu_id is required")?;
    let (reply, recv) = std::sync::mpsc::channel();
    let budget = Duration::from_secs(3);
    s.worker
        .send(WorkerCommand::ReadRamBlock {
            address,
            length,
            expected_ecu_id: ecu.into(),
            deadline: Instant::now() + budget,
            reply,
        })
        .map_err(|e| e.to_string())?;
    let bytes = recv
        .recv_timeout(budget)
        .map_err(|e| format!("RAM snapshot did not complete: {e}"))?
        .map_err(|e| e.to_string())?;
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    Ok(
        json!({"address":format!("0x{:08X}", wire_address | 0xFF00_0000),
        "length":length,"ecu_id":ecu,"hex":hex,"atomic":false}),
    )
}

fn exec(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    if let Some(op) = crate::diagnostics::operation(name) {
        return crate::diagnostics::execute(s, op, args);
    }
    let st = s.worker.status.load_full();
    match name {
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
            "recording": s.recording(), "csv_path": s.csv_path().display().to_string(),
            "history_frames": s.history.lock().unwrap().len(),
        })),
        "list_parameters" | "get_parameter" => {
            let snap = s.worker.latest.load_full();
            let mut out = Vec::new();
            for (i, (n, u)) in s.column_list().iter().enumerate() {
                if name == "get_parameter"
                    && args
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map_or(true, |q| q != n)
                {
                    continue;
                }
                out.push(json!({"name": n, "unit": u, "value": snap.values.get(i).copied()}));
            }
            if name == "get_parameter" {
                out.first().cloned().ok_or_else(|| {
                    format!(
                        "no such param: {}",
                        args.get("name").unwrap_or(&Value::Null)
                    )
                })
            } else {
                Ok(json!(out))
            }
        }
        "read_log_window" => {
            let secs = args
                .get("seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(30.0)
                .max(1.0);
            let h = s.history.lock().unwrap();
            let want = (secs * st.target_sample_hz as f64) as usize;
            let want = want.min(h.len());
            // downsample to <= 240 rows so tool payloads stay model-sized
            let step = (want / 240).max(1);
            let mut colnames: Vec<String> = vec!["t_us".into()];
            colnames.extend(s.column_list().into_iter().map(|(n, _)| n));
            let rows: Vec<Value> = h
                .iter()
                .rev()
                .step_by(step)
                .take(240)
                .map(|f| {
                    let mut row = vec![json!(f.t_micros)];
                    row.extend(f.values.iter().map(|v| json!(round2(*v))));
                    Value::Array(row)
                })
                .collect();
            let cutoff = s.worker.markers.now_micros() - (secs.min(120.0) * 1_000_000.0) as i64;
            let markers: Vec<_> = s
                .worker
                .markers
                .events()
                .into_iter()
                .filter(|m| m.t_micros >= cutoff)
                .collect();
            Ok(
                json!({"columns": colnames, "rows": rows, "markers": markers, "t_unit": "us since worker start"}),
            )
        }
        "list_dtcs" => Ok(json!((s.worker.latest.load_full()).dtc_active.clone())),
        "ecu_patch_catalog" => {
            let rt = s.worker.ramtune.load_full();
            Ok(json!({
                "ecu_id": st.connected.then_some(&st.ecu_id),
                "connection_epoch": st.connected.then_some(st.connection_epoch),
                "capabilities": rt_core::patch_catalog::catalog(&st, &rt),
            }))
        }
        "tune_state" => {
            let observed = s.worker.ramtune.load_full();
            let blank = Default::default();
            let rt = if observed.for_connection(&st) {
                &*observed
            } else {
                &blank
            };
            let directory_verified = rt.directory_verified();
            Ok(json!({
                "security_unlocked": st.security_unlocked,
                "ram_tune": {
                    "probed": rt.probed,
                    "supported": rt.supported,
                    "window": [format!("{:#x}", rt.window_start), format!("{:#x}", rt.window_end)],
                    "window_bytes": rt.window_bytes(),
                    "remaining_bytes": rt.remaining_bytes,
                    "requires_refresh": rt.requires_refresh,
                    "directory_verified": directory_verified,
                    "allocated_count": directory_verified.then(|| rt.tables.iter().filter(|t| t.allocated).count()),
                    "active_count": directory_verified.then(|| rt.tables.iter().filter(|t| t.active).count()),
                    "pending_count": rt.tables.iter().filter(|t| t.pending()).count(),
                    "tables": rt.tables.iter().map(|t| json!({
                        "name": t.name,
                        "rom_addr": format!("{:#08x}", t.rom_addr),
                        "ram_addr": t.ram_addr.filter(|_| directory_verified).map(|a| format!("{a:#010x}")),
                        "num_bytes": (t.num_bytes != 0).then_some(t.num_bytes),
                        "adopted": t.allocated && t.live.is_some(),
                        "allocated": directory_verified.then_some(t.allocated),
                        "active": directory_verified.then_some(t.active),
                        "modified": t.modified,
                        "pending": t.pending(),
                        "pending_alloc": t.pending_alloc,
                        "pending_activate": t.pending_activate,
                    })).collect::<Vec<_>>(),
                    "last_error": rt.last_error,
                    "pull_seq": rt.pull_seq,
                },
            }))
        }
        "session_summary" => Ok(json!({
            "driver": st.interface, "protocol": st.protocol, "ecu_id": st.ecu_id,
            "policy": s.policy().as_str(), "recording": s.recording(),
            "params": s.column_list().len(), "params_source": st.params_source,
            "mcp_port": s.mcp_port.load(Ordering::Relaxed),
        })),
        // ---- actions ----
        "connect" => {
            let d = args
                .get("driver")
                .and_then(|v| v.as_str())
                .ok_or("driver required")?;
            let label = s.connect(d)?;
            Ok(
                json!({"interface": label, "note": "adapter attached + link attempted; press start_logging to poll on it"}),
            )
        }
        "disconnect" => {
            s.disconnect()?;
            Ok(json!({"disconnected": true}))
        }
        "start_logging" => {
            s.command(WorkerCommand::Start);
            Ok(json!({"started": true}))
        }
        "stop_logging" => {
            s.command(WorkerCommand::Stop);
            Ok(json!({"stopped": true}))
        }
        "set_param_enabled" => {
            let n = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("name required")?;
            let on = args
                .get("enabled")
                .and_then(|v| v.as_bool())
                .ok_or("enabled required")?;
            if !on
                && st
                    .dynamic_push_v2
                    .selected
                    .iter()
                    .any(|(name, _)| name == n)
            {
                return Err(
                    "this parameter is enabled for Push fallback; clear its Push rate first".into(),
                );
            }
            if !s.column_list().iter().any(|(c, _)| c == n) {
                return Err(format!("no such param: {n}"));
            }
            s.command(WorkerCommand::SetParamEnabled {
                name: n.into(),
                enabled: on,
            });
            Ok(json!({"name": n, "enabled": on}))
        }
        "security_unlock" => {
            s.command(WorkerCommand::Unlock);
            Ok(json!({"requested": true}))
        }
        // ---- MerpMod RAM live-tune (table-scoped only; no raw RAM pokes) ----
        // These queue commands onto the bus thread; poll tune_state for
        // the confirmed ECU-side state. Ordering is worker-enforced:
        // load (register+allocate) -> enable; enable of an unallocated
        // table is rejected there with an explicit reason.
        "ramtune_load_table" => {
            let (name, ecu_addr, bytes) = {
                let g = s.rom.lock().unwrap();
                let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
                let ti = find_table(
                    &rs.store.roms[rs.rom_def_idx].tables,
                    args.get("name")
                        .and_then(|v| v.as_str())
                        .ok_or("name required")?,
                )?;
                let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
                if !(t.complete() && t.fits(&rs.doc)) {
                    return Err(format!(
                        "table {} is not editable from these defs",
                        t.name.trim()
                    ));
                }
                let (ecu_addr, len) = ecu_cell_addr(rs, t)?;
                let bytes = rs
                    .doc
                    .get(t.addr.unwrap(), len)
                    .ok_or("table bytes outside ROM image")?
                    .to_vec();
                (t.name.trim().to_string(), ecu_addr, bytes)
            };
            s.command(WorkerCommand::RamTuneRegister {
                name: name.clone(),
                rom_addr: ecu_addr,
                rom_bytes: bytes.clone(),
            });
            s.command(WorkerCommand::RamTuneAllocate { rom_addr: ecu_addr });
            Ok(
                json!({"queued": true, "table": name, "rom_addr": format!("{ecu_addr:#08x}"),
                      "len": bytes.len(),
                      "note": "poll tune_state; then ramtune_enable to run from RAM"}),
            )
        }
        "ramtune_enable" | "ramtune_disable" => {
            let (tname, ecu_addr) = resolve_table_addr(s, args)?;
            s.command(WorkerCommand::RamTuneActivate { rom_addr: ecu_addr });
            Ok(
                json!({"queued": true, "table": tname, "rom_addr": format!("{ecu_addr:#08x}"),
                      "toggles": true, "note": "flips RAM-run state; verify via tune_state"}),
            )
        }
        "ramtune_release" => {
            let (name, ecu_addr) = resolve_table_addr(s, args)?;
            s.command(WorkerCommand::RamTuneAllocate { rom_addr: ecu_addr });
            Ok(json!({"queued": true, "table": name, "rom_addr": format!("{ecu_addr:#08x}")}))
        }
        // Re-read the ECU's RAM-tune window and rebuild the engine's view
        // from the ECU's own allocation table. Tables allocated in an
        // earlier session (RAM_PERSIST) or by another actor become
        // visible with their live bytes.
        "ramtune_pull" => {
            let before = s.worker.ramtune.load_full().pull_seq;
            s.command(WorkerCommand::RamTuneInit);
            Ok(json!({"queued": true, "pull_seq_before": before,
                      "note": "poll tune_state; pull_seq increments on success"}))
        }
        // The end-state of a live tune: bake the ECU's current RAM table
        // bytes into the open ROM image, then save_rom to a NEW file and
        // review the saved image before flashing.
        "commit_live_tune_to_rom" => {
            let want_pull = args.get("pull").and_then(|v| v.as_bool()).unwrap_or(true);
            let wait_ms = args.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(3000);
            let rt = ram_snapshot_for_rom(s, want_pull, wait_ms)?;
            let strict = args["require_complete"].as_bool().unwrap_or(false);
            if strict && (!want_pull || !rt.for_connection(&s.worker.status.load())
                || !rt.directory_verified() || rt.tables.iter().any(|t| t.pending()))
            {
                return Err("Finish pending RAM changes and refresh the live tables before preparing a ROM.".into());
            }

            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let mut updates = Vec::new();
            let mut committed = Vec::new();
            let mut in_sync = Vec::new();
            let mut not_in_defs = Vec::new();
            for st in &rt.tables {
                if !st.allocated {
                    continue;
                }
                let live = match &st.live {
                    Some(b) => b.clone(),
                    None => {
                        // allocated on the ECU but we could not size/adopt
                        // its region (not registered before the pull)
                        not_in_defs.push(json!({
                            "rom_addr": format!("{:#08x}", st.rom_addr),
                            "reason": "no live bytes (register table then ramtune_pull)",
                        }));
                        continue;
                    }
                };
                let td = rs.store.roms[rs.rom_def_idx].tables.iter().find(|td| {
                    td.addr.is_some()
                        && td.complete()
                        && td.fits(&rs.doc)
                        && ((rs.doc.origin + td.addr.unwrap()) & 0x00FF_FFFF) == st.rom_addr
                        && td.sizex * td.sizey * td.st.size() == live.len()
                });
                let Some(td) = td else {
                    not_in_defs.push(json!({
                        "rom_addr": format!("{:#08x}", st.rom_addr),
                        "len": live.len(),
                        "reason": "no table at this address in the open ROM's defs",
                    }));
                    continue;
                };
                updates.push((td.name.trim().to_string(), td.addr.unwrap(), st.rom_addr, live));
            }
            if strict && !not_in_defs.is_empty() {
                return Err(format!("{} RAM table(s) could not be matched. Check definitions and refresh before writing.", not_in_defs.len()));
            }
            for (name, offset, rom_addr, live) in updates {
                let changed = rs
                    .doc
                    .set_bytes(offset, &live)
                    .map_err(|e| e.to_string())?;
                if changed == 0 {
                    in_sync.push(name);
                } else {
                    committed.push(json!({"name": name,
                                          "rom_addr": format!("{rom_addr:#08x}"),
                                          "bytes": live.len(), "changed": changed}));
                }
            }
            Ok(json!({
                "pull": if want_pull { "fresh" } else { "cached (pull explicitly disabled)" },
                "committed": committed,
                "in_sync": in_sync,
                "not_in_defs": not_in_defs,
                "edited_bytes_total": rs.doc.edited.len(),
                "note": "ROM updated in memory. Save a new image and review it before writing the ECU."
            }))
        }
        "get_marker_trigger" => {
            let status = s.marker_status();
            let saved = args
                .get("vehicle_id")
                .map(|v| {
                    let id = v.as_str().ok_or("vehicle_id must be a string")?;
                    s.saved_marker_trigger(id)
                })
                .transpose()?;
            Ok(
                json!({"active": status, "saved": saved, "keyboard_keys": rt_core::marker::MARKER_KEYS}),
            )
        }
        "set_marker_trigger" => {
            let vehicle = args
                .get("vehicle_id")
                .map(|v| v.as_str().ok_or("vehicle_id must be a string"))
                .transpose()?;
            let trigger: rt_core::marker::MarkerTrigger =
                serde_json::from_value(args.get("trigger").cloned().ok_or("trigger required")?)
                    .map_err(|err| format!("invalid marker trigger: {err}"))?;
            s.save_marker_trigger(vehicle, trigger.clone())?;
            Ok(json!({"trigger": trigger}))
        }
        "set_marker_test" => {
            let on = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("enabled required")?;
            s.set_marker_test(on)?;
            Ok(json!(s.marker_status()))
        }
        "add_log_marker" => {
            let label = args
                .get("label")
                .map(|v| v.as_str().ok_or("label must be a string"))
                .transpose()?;
            Ok(json!(s.add_log_marker(label)?))
        }
        "set_recording" => {
            let on = args
                .get("on")
                .and_then(|v| v.as_bool())
                .ok_or("on required")?;
            s.set_recording(on);
            Ok(json!({"recording": on, "csv_path": s.csv_path().display().to_string()}))
        }
        // ---- logging profiles (named param selections) ----
        "get_gauge_dashboard" => Ok(json!(s.gauge_dashboard()?)),
        "set_gauge_dashboard" => {
            let config: rt_core::gauges::GaugeConfig = serde_json::from_value(args.clone())
                .map_err(|e| format!("invalid gauge dashboard: {e}"))?;
            s.set_gauge_dashboard(config, None)?;
            Ok(json!(s.gauge_dashboard()?))
        }
        "list_logging_params" => {
            let cols = s.column_list();
            let snap = s.worker.latest.load_full();
            let params: Vec<Value> = cols
                .iter()
                .enumerate()
                .map(|(i, (n, u))| json!({
                    "name": n, "unit": u, "logging": snap.enabled.get(i).copied().unwrap_or(false)
                }))
                .collect();
            Ok(json!({"params": params}))
        }
        "get_dynamic_push_v2" => Ok(json!(s.worker.status.load().dynamic_push_v2)),
        "set_dynamic_push_v2" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Channel {
                name: String,
                hz: u8,
            }
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Selector {
                channels: Vec<Channel>,
            }
            let selector: Selector =
                serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
            use rt_core::dynamic_push_v2::{MAX_FAST, MAX_SLOW};
            if selector.channels.len() > (MAX_FAST + MAX_SLOW) as usize {
                return Err("push v2 transport permits at most 60 channels".into());
            }
            let (mut fast, mut slow) = (0, 0);
            for channel in &selector.channels {
                match channel.hz {
                    100 => fast += 1,
                    20 => slow += 1,
                    _ => return Err("push v2 rate must be 100 or 20 Hz".into()),
                }
            }
            if fast > MAX_FAST || slow > MAX_SLOW {
                return Err("push v2 caps are 12 at 100 Hz and 48 at 20 Hz".into());
            }
            s.configure_dynamic_push_v2(
                selector
                    .channels
                    .into_iter()
                    .map(|v| (v.name, v.hz))
                    .collect(),
            )?;
            Ok(json!(s.worker.status.load().dynamic_push_v2))
        }
        "list_logging_profiles" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let profiles: Vec<Value> = store
                .list_profiles()
                .into_iter()
                .map(|pr| json!({"name": pr.name, "notes": pr.notes, "params": pr.params}))
                .collect();
            Ok(json!({"profiles": profiles, "root": store.root().display().to_string()}))
        }
        "save_logging_profile" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let pr = LogProfile {
                name: args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                params: args
                    .get("params")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                notes: args
                    .get("notes")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                created: 0,
            };
            let saved = store.save_profile(pr).map_err(|e| e.to_string())?;
            Ok(json!({"saved": saved.name, "params": saved.params}))
        }
        "apply_logging_profile" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("name required")?;
            let pr = store
                .get_profile(name)
                .ok_or_else(|| format!("no profile named {name}"))?;
            let known: Vec<String> = s.column_list().into_iter().map(|(n, _)| n).collect();
            let unknown: Vec<&String> = pr.params.iter().filter(|n| !known.contains(n)).collect();
            s.command(WorkerCommand::ApplyParamSelection {
                names: pr.params.clone(),
            });
            Ok(
                json!({"profile": name, "enabled": pr.params.len(), "unknown_to_current_ecu": unknown}),
            )
        }
        "delete_logging_profile" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            store
                .delete_profile(args.get("name").and_then(|v| v.as_str()).unwrap_or(""))
                .map_err(|e| e.to_string())?;
            Ok(json!({"deleted": args["name"]}))
        }
        // ---- ROM / map editor ----
        "open_rom" => {
            let rp = args
                .get("rom_path")
                .and_then(|v| v.as_str())
                .ok_or("rom_path required")?;
            let dp = args
                .get("defs_path")
                .and_then(|v| v.as_str())
                .ok_or("defs_path required")?;
            // IO happens outside the session lock
            let doc = RomDoc::load(Path::new(rp)).map_err(|e| e.to_string())?;
            let store = load_defs_for_rom(Path::new(dp), &doc).map_err(|e| e.to_string())?;
            let idx = store.match_rom(&doc).ok_or_else(|| {
                "no definition block in these defs matches the ROM's internal id".to_string()
            })?;
            let rd = &store.roms[idx];
            let editable = rd
                .tables
                .iter()
                .filter(|t| t.complete() && t.fits(&doc))
                .count();
            let total = rd.tables.len();
            let xmlid = rd.xmlid.clone();
            let warns: Vec<String> = store.warns.iter().take(5).cloned().collect();
            *s.rom.lock().unwrap() = Some(crate::hub::RomState {
                doc,
                store,
                rom_def_idx: idx,
            });
            Ok(
                json!({"opened": true, "xmlid": xmlid, "total_tables": total,
                      "editable": editable, "def_warnings": warns}),
            )
        }
        "compare_rom_revisions" => crate::rom_compare::revisions(s, args),
        "compare_rom_to_ecu_flash" => crate::rom_compare::ecu_flash(s, args),
        crate::flash_backup::TOOL => crate::flash_backup::execute(s, args),
        crate::flash_backup::TOOL_PHYSICAL => crate::flash_backup::execute_physical(s, args),
        crate::flash_write::TOOL => crate::flash_write::execute(s, args),
        crate::flash_write::TOOL_RESTORE => crate::flash_write::execute_restore(s, args),
        "read_ram_block" => read_ram_snapshot(s, args),
        "close_rom" => {
            *s.rom.lock().unwrap() = None;
            Ok(json!({"closed": true}))
        }
        "list_rom_tables" => {
            let g = s.rom.lock().unwrap();
            let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
            let rd = &rs.store.roms[rs.rom_def_idx];
            let filt = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let tables: Vec<Value> = rd
                .tables
                .iter()
                .enumerate()
                .filter(|(_, t)| filt.is_empty() || t.name.to_lowercase().contains(&filt))
                .map(|(i, t)| {
                    let modified = RomDoc::table_span(t).iter().any(|(a, len)| {
                        rs.doc
                            .edited
                            .iter()
                            .any(|e| *e >= *a && *e < *a + *len as u32)
                    });
                    json!({
                        "idx": i, "name": t.name.trim(), "category": t.category,
                        "kind": if t.kind == rt_core::maps::Kind::D3 { "3D" } else { "2D" },
                        "addr": t.addr.map(|a| format!("{a:#x}")),
                        "sizex": t.sizex, "sizey": t.sizey,
                        "editable": t.complete() && t.fits(&rs.doc),
                        "modified": modified,
                        "units": t.scalings.first().map(|sc| sc.units.clone()),
                    })
                })
                .collect();
            Ok(json!({"xmlid": rd.xmlid, "total_tables": rd.tables.len(),
                      "matching": tables.len(), "tables": tables}))
        }
        "get_rom_table" => {
            let g = s.rom.lock().unwrap();
            let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(
                &rs.store.roms[rs.rom_def_idx].tables,
                args.get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("name required")?,
            )?;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            let si = args.get("scale_idx").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let sc = t.scaling(si);
            let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
            let cell_eng = |v: f64| {
                eval_formula(&sc.expr, v)
                    .map(|x| round2(x))
                    .unwrap_or(f64::NAN)
            };
            let axis_eng = |ax: &rt_core::maps::AxisDef, raw: f64| {
                eval_formula(&ax.scaling.expr, raw)
                    .map(|x| round2(x))
                    .unwrap_or(f64::NAN)
            };
            let rows: Vec<Value> = (0..t.sizey)
                .map(|y| {
                    let row: Vec<Value> = (0..t.sizex)
                        .map(|x| json!(cell_eng(d.cells[y * t.sizex + x])))
                        .collect();
                    Value::Array(row)
                })
                .collect();
            Ok(json!({
                "name": t.name.trim(), "category": t.category, "addr": format!("{:#x}", t.addr.unwrap()),
                "sizex": t.sizex, "sizey": t.sizey,
                "scales": t.scalings.iter().map(|s| format!("{} ({})", s.name, s.units)).collect::<Vec<_>>(),
                "scale_idx": si, "units": sc.units,
                "x_axis": t.x.as_ref().map(|ax| d.x.iter().map(|v| axis_eng(ax, *v)).collect::<Vec<f64>>()),
                "y_axis": t.y.as_ref().map(|ax| d.y.iter().map(|v| axis_eng(ax, *v)).collect::<Vec<f64>>()),
                "cells": rows,
            }))
        }
        "edit_map_cell" => {
            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(
                &rs.store.roms[rs.rom_def_idx].tables,
                args.get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("name required")?,
            )?;
            let x = args.get("x").and_then(|v| v.as_u64()).ok_or("x required")? as usize;
            let y = args.get("y").and_then(|v| v.as_u64()).ok_or("y required")? as usize;
            let eng = args
                .get("value")
                .and_then(|v| v.as_f64())
                .ok_or("value required")?;
            let si = args.get("scale_idx").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            if x >= t.sizex || y >= t.sizey {
                return Err(format!("cell ({x},{y}) outside {}x{}", t.sizex, t.sizey));
            }
            rs.doc
                .edit_cell(t, y, x, eng, si)
                .map_err(|e| e.to_string())?;
            let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
            let back =
                eval_formula(&t.scaling(si).expr, d.cells[y * t.sizex + x]).unwrap_or(f64::NAN);
            // keep a live RAM copy in sync automatically
            let live_pushed = maybe_live_push(s, &*rs, t);
            Ok(
                json!({"edited": true, "name": t.name.trim(), "x": x, "y": y,
                      "written_back_as": round2(back), "units": t.scaling(si).units,
                      "live_pushed_to_ram": live_pushed,
                      "note": "in-memory; call save_rom to persist"}),
            )
        }
        "revert_map_table" => {
            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(
                &rs.store.roms[rs.rom_def_idx].tables,
                args.get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("name required")?,
            )?;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            rs.doc.revert_table(t);
            let live_pushed = maybe_live_push(s, &*rs, t);
            Ok(json!({"reverted": t.name.trim(), "live_pushed_to_ram": live_pushed}))
        }
        // Batch cell-grid operations over a selection (the map editor's
        // toolbar). target "rom" (default) edits the ROM model — and
        // auto-syncs a loaded RAM table via maybe_live_push; target
        // "ram" patches only the ECU's staged copy (ROM untouched until
        // copy_ram_table_to_rom / commit_live_tune_to_rom).
        "edit_map_cells" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("name required")?;
            let op_s = args
                .get("op")
                .and_then(|v| v.as_str())
                .ok_or("op required")?;
            let target = args.get("target").and_then(|v| v.as_str()).unwrap_or("rom");
            let si_in = args.get("scale_idx").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let value = args.get("value").and_then(|v| v.as_f64());
            let grid_op: Option<mapops::Op> = match op_s {
                "set" => Some(mapops::Op::Set),
                "add" => Some(mapops::Op::Add),
                "multiply" => Some(mapops::Op::Multiply),
                "interp_horizontal" => Some(mapops::Op::InterpH),
                "interp_vertical" => Some(mapops::Op::InterpV),
                "interp_2d" => Some(mapops::Op::Interp2D),
                _ => None,
            };
            let percell = matches!(
                op_s,
                "increment" | "decrement" | "increment_raw" | "decrement_raw" | "revert"
            );
            if grid_op.is_none() && !percell {
                return Err(format!("unknown op: {op_s}"));
            }
            // selection: explicit [[x,y],...] cells and/or a rect; a rect
            // alone selects its whole area, cells alone their bounding box
            let pts: Option<Vec<(usize, usize)>> =
                args.get("cells").and_then(|v| v.as_array()).map(|cs| {
                    cs.iter()
                        .filter_map(|c| {
                            let a = c.as_array()?;
                            if a.len() < 2 {
                                return None;
                            }
                            Some((a[0].as_u64()? as usize, a[1].as_u64()? as usize))
                        })
                        .collect()
                });
            let rect = match args.get("rect") {
                Some(r) => {
                    let g = |k: &str| {
                        r.get(k)
                            .and_then(|v| v.as_u64())
                            .map(|v| v as usize)
                            .ok_or_else(|| format!("rect.{k} required"))
                    };
                    mapops::Rect {
                        x0: g("x0")?,
                        y0: g("y0")?,
                        x1: g("x1")?,
                        y1: g("y1")?,
                    }
                }
                None => match &pts {
                    Some(ps) if !ps.is_empty() => mapops::Rect {
                        x0: ps.iter().map(|p| p.0).min().unwrap(),
                        x1: ps.iter().map(|p| p.0).max().unwrap(),
                        y0: ps.iter().map(|p| p.1).min().unwrap(),
                        y1: ps.iter().map(|p| p.1).max().unwrap(),
                    },
                    _ => return Err("rect or cells selection required".into()),
                },
            };

            if target == "ram" {
                // patch the ECU's staged copy in place (read-modify-write
                // happens on the bus thread; this call queues the deltas)
                let (tname, ecu_addr) = resolve_table_addr(s, args)?;
                let (sx, sy, stt, endian, expr, to_byte) = {
                    let g = s.rom.lock().unwrap();
                    let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
                    let ti = find_table(&rs.store.roms[rs.rom_def_idx].tables, name)?;
                    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
                    let si = si_in.min(t.scalings.len().saturating_sub(1));
                    (
                        t.sizex,
                        t.sizey,
                        t.st,
                        t.endian,
                        t.scaling(si).expr.clone(),
                        t.scaling(si).to_byte.clone(),
                    )
                };
                let rt = s.worker.ramtune.load_full();
                let entry = rt
                    .tables
                    .iter()
                    .find(|x| x.rom_addr == ecu_addr)
                    .ok_or_else(|| {
                        format!("{tname} is not registered in the RAM live-tune window")
                    })?;
                if !entry.allocated {
                    return Err(format!(
                        "{tname} has no RAM slot (ramtune_load_table first)"
                    ));
                }
                let base = entry
                    .staged
                    .clone()
                    .or_else(|| entry.live.clone())
                    .ok_or_else(|| format!("{tname} has no staged/live bytes on the ECU"))?;
                let n = stt.size();
                if base.len() != sx * sy * n {
                    return Err(format!(
                        "staged bytes {} != {}x{}x{}",
                        base.len(),
                        sx,
                        sy,
                        n
                    ));
                }
                let raws: Vec<f64> = (0..sx * sy)
                    .map(|i| stt.decode(&base[i * n..i * n + n], endian))
                    .collect();
                let engs: Vec<f64> = raws
                    .iter()
                    .map(|r| eval_formula(&expr, *r).unwrap_or(f64::NAN))
                    .collect();
                let cellset: Vec<usize> = match &pts {
                    Some(ps) => ps
                        .iter()
                        .map(|(x, y)| y * sx + x)
                        .filter(|i| *i < sx * sy)
                        .collect(),
                    None => (rect.y0.min(sy - 1)..=rect.y1.min(sy - 1))
                        .flat_map(|y| {
                            (rect.x0.min(sx - 1)..=rect.x1.min(sx - 1)).map(move |x| y * sx + x)
                        })
                        .collect(),
                };
                // original ROM bytes for revert
                let rombytes: Option<Vec<u8>> = if op_s == "revert" {
                    let g = s.rom.lock().unwrap();
                    let rs = g.as_ref().ok_or("no ROM open")?;
                    let ti = find_table(&rs.store.roms[rs.rom_def_idx].tables, name)?;
                    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
                    t.addr
                        .and_then(|a| rs.doc.get(a, sx * sy * n))
                        .map(|b| b.to_vec())
                } else {
                    None
                };
                let mut new_raws: Vec<(usize, f64)> = Vec::new();
                match op_s {
                    "revert" => {
                        let rb =
                            rombytes.ok_or("table not addressable in the ROM; cannot revert")?;
                        for &i in &cellset {
                            if i * n + n <= rb.len() {
                                new_raws.push((i, stt.decode(&rb[i * n..i * n + n], endian)));
                            }
                        }
                    }
                    "increment" | "decrement" => {
                        let d = if op_s == "increment" { 1.0 } else { -1.0 };
                        for &i in &cellset {
                            let e = engs[i] + d;
                            if e.is_finite() {
                                if let Ok(r) = eval_formula(&to_byte, e) {
                                    new_raws.push((i, r));
                                }
                            }
                        }
                    }
                    "increment_raw" | "decrement_raw" => {
                        let d = if op_s == "increment_raw" { 1.0 } else { -1.0 };
                        for &i in &cellset {
                            new_raws.push((i, raws[i] + d));
                        }
                    }
                    _ => {
                        let opv = grid_op.unwrap();
                        let need_v = matches!(op_s, "set" | "add" | "multiply");
                        let v = if need_v {
                            value.ok_or_else(|| format!("value required for op {op_s}"))?
                        } else {
                            0.0
                        };
                        let mut writes = mapops::apply(opv, v, &engs, sx, sy, rect);
                        if pts.is_some() {
                            let keep: std::collections::HashSet<usize> =
                                cellset.iter().copied().collect();
                            writes.retain(|(i, _)| keep.contains(i));
                        }
                        for (i, e) in writes {
                            if let Ok(r) = eval_formula(&to_byte, e) {
                                new_raws.push((i, r));
                            }
                        }
                    }
                }
                let patches: Vec<(usize, Vec<u8>)> = new_raws
                    .iter()
                    .map(|(i, r)| (i * n, stt.encode(*r, endian)))
                    .collect();
                let sample: Vec<Value> = new_raws.iter().take(4).map(|(i, r)| {
                    json!({"x": i % sx, "y": i / sx,
                           "new": (eval_formula(&expr, *r).unwrap_or(f64::NAN) * 100.0).round() / 100.0})
                }).collect();
                if patches.is_empty() {
                    return Err(
                        "op produced no writable cells (check value / scale conversion)".into(),
                    );
                }
                s.command(WorkerCommand::RamTunePatchCells {
                    rom_addr: ecu_addr,
                    patches,
                });
                return Ok(json!({"op": op_s, "target": "ram", "table": tname,
                                 "applied": new_raws.len(), "queued": true, "sample": sample,
                                 "note": "staged on the ECU next bus cycle; ROM not changed (copy_ram_table_to_rom to bring back)"}));
            }

            // ROM target (default)
            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(&rs.store.roms[rs.rom_def_idx].tables, name)?;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            let si = si_in.min(t.scalings.len().saturating_sub(1));
            let (sx, sy) = (t.sizex, t.sizey);
            let rect = rect.clamp(sx, sy);
            let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
            let engs: Vec<f64> = d
                .cells
                .iter()
                .map(|r| eval_formula(&t.scaling(si).expr, *r).unwrap_or(f64::NAN))
                .collect();
            let cellset: Vec<usize> = match &pts {
                Some(ps) => ps
                    .iter()
                    .map(|(x, y)| y * sx + x)
                    .filter(|i| *i < sx * sy)
                    .collect(),
                None => (rect.y0..=rect.y1)
                    .flat_map(|y| (rect.x0..=rect.x1).map(move |x| y * sx + x))
                    .collect(),
            };
            let mut applied = 0usize;
            match op_s {
                "revert" => {
                    for &i in &cellset {
                        if rs.doc.revert_cell(t, i / sx, i % sx) {
                            applied += 1;
                        }
                    }
                }
                "increment" | "decrement" | "increment_raw" | "decrement_raw" => {
                    let dlt = if op_s.starts_with("decrement") {
                        -1.0
                    } else {
                        1.0
                    };
                    let raw_op = op_s.ends_with("_raw");
                    for &i in &cellset {
                        let v = if raw_op { dlt } else { engs[i] + dlt };
                        if !v.is_finite() {
                            continue;
                        }
                        let r = if raw_op {
                            v
                        } else {
                            eval_formula(&t.scaling(si).to_byte, v).map_err(|e| e.to_string())?
                        };
                        rs.doc
                            .edit_cell_raw(t, i / sx, i % sx, r)
                            .map_err(|e| e.to_string())?;
                        applied += 1;
                    }
                }
                _ => {
                    let opv = grid_op.unwrap();
                    let need_v = matches!(op_s, "set" | "add" | "multiply");
                    let v = if need_v {
                        value.ok_or_else(|| format!("value required for op {op_s}"))?
                    } else {
                        0.0
                    };
                    let mut writes = mapops::apply(opv, v, &engs, sx, sy, rect);
                    if pts.is_some() {
                        let keep: std::collections::HashSet<usize> =
                            cellset.iter().copied().collect();
                        writes.retain(|(i, _)| keep.contains(i));
                    }
                    for (i, e) in writes {
                        rs.doc
                            .edit_cell(t, i / sx, i % sx, e, si)
                            .map_err(|er| er.to_string())?;
                        applied += 1;
                    }
                }
            }
            let live_pushed = maybe_live_push(s, &*rs, t);
            let sample: Vec<Value> = rs.doc.decode(t).map(|d| {
                cellset.iter().take(4).map(|&i| json!({
                    "x": i % sx, "y": i / sx,
                    "new": (eval_formula(&t.scaling(si).expr, d.cells[i]).unwrap_or(f64::NAN) * 100.0).round() / 100.0
                })).collect()
            }).unwrap_or_default();
            Ok(json!({"op": op_s, "target": "rom", "table": t.name.trim(),
                      "applied": applied, "live_pushed_to_ram": live_pushed,
                      "sample": sample,
                      "note": "in-memory; call save_rom to persist"}))
        }
        // Single-table RAM -> ROM copy (the per-table counterpart of
        // commit_live_tune_to_rom): fresh pull, bake live bytes into the
        // ROM model, leave every other table alone.
        "copy_ram_table_to_rom" => {
            let want_pull = args.get("pull").and_then(|v| v.as_bool()).unwrap_or(true);
            let wait_ms = args.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(3000);
            let (tname, ecu_addr) = resolve_table_addr(s, args)?;
            let rt = ram_snapshot_for_rom(s, want_pull, wait_ms)?;
            let entry = rt
                .tables
                .iter()
                .find(|x| x.rom_addr == ecu_addr)
                .ok_or_else(|| format!("{tname} is not registered in the RAM live-tune window"))?;
            if !entry.allocated {
                return Err(format!(
                    "{tname} has no RAM slot (ramtune_load_table first)"
                ));
            }
            let live = entry.live.clone().ok_or_else(|| {
                format!("{tname}: no live bytes read from the ECU (ramtune_pull first)")
            })?;
            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(
                &rs.store.roms[rs.rom_def_idx].tables,
                args.get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("name required")?,
            )?;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            if t.sizex * t.sizey * t.st.size() != live.len() {
                return Err(format!(
                    "live bytes {} != table size {}",
                    live.len(),
                    t.sizex * t.sizey * t.st.size()
                ));
            }
            let a = t.addr.ok_or("table has no ROM address to write back to")?;
            let changed = rs.doc.set_bytes(a, &live).map_err(|e| e.to_string())?;
            Ok(
                json!({"table": tname, "bytes_changed": changed, "edited_total": rs.doc.edited.len(),
                      "note": "ECU RAM bytes copied into the ROM model; save_rom to persist"}),
            )
        }
        "save_rom" => {
            let g = s.rom.lock().unwrap();
            let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
            let path: std::path::PathBuf = match args.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.into(),
                None => rs.doc.path.clone().ok_or("ROM has no path; supply one")?,
            };
            if path.to_string_lossy().to_ascii_lowercase().ends_with(".ecu-flash.bin") && path.exists() {
                return Err("Preserve the original ECU backup. Use Save as with a new filename.".into());
            }
            if rs.doc.edited.is_empty() {
                return Err("nothing edited to save".into());
            }
            rs.doc.save_as(&path).map_err(|e| e.to_string())?;
            Ok(json!({"saved": path.display().to_string(), "edited_cells": rs.doc.edited.len()}))
        }
        "edit_map_axis" => {
            let mut g = s.rom.lock().unwrap();
            let rs = g.as_mut().ok_or("no ROM open (use open_rom)")?;
            let ti = find_table(
                &rs.store.roms[rs.rom_def_idx].tables,
                args.get("name")
                    .and_then(|v| v.as_str())
                    .ok_or("name required")?,
            )?;
            let axis_s = args
                .get("axis")
                .and_then(|v| v.as_str())
                .ok_or("axis required")?;
            let is_x = match axis_s.to_ascii_lowercase().as_str() {
                "x" => true,
                "y" => false,
                _ => return Err("axis must be 'x' or 'y'".into()),
            };
            let idx = args
                .get("index")
                .and_then(|v| v.as_u64())
                .ok_or("index required")? as usize;
            let eng = args
                .get("value")
                .and_then(|v| v.as_f64())
                .ok_or("value required")?;
            let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
            let len = if is_x { t.sizex } else { t.sizey };
            if idx >= len {
                return Err(format!("{axis_s}-axis index {idx} outside 0..{len}"));
            }
            rs.doc
                .edit_axis(t, is_x, idx, eng)
                .map_err(|e| e.to_string())?;
            let d = rs.doc.decode(t).map_err(|e| e.to_string())?;
            let (raw_back, expr, units) = if is_x {
                let ax = t.x.as_ref().ok_or("X axis missing")?;
                (
                    d.x[idx],
                    ax.scaling.expr.as_str(),
                    ax.scaling.units.as_str(),
                )
            } else {
                let ax = t.y.as_ref().ok_or("Y axis missing")?;
                (
                    d.y[idx],
                    ax.scaling.expr.as_str(),
                    ax.scaling.units.as_str(),
                )
            };
            let back = eval_formula(expr, raw_back).unwrap_or(f64::NAN);
            Ok(json!({
                "edited": true,
                "name": t.name.trim(),
                "axis": axis_s,
                "index": idx,
                "written_back_as": round2(back),
                "units": units,
                "note": "in-memory; call save_rom to persist",
            }))
        }
        "ramtune_sync" => {
            if !st.connected {
                return Err("no ECU connected (call connect first)".into());
            }
            let expected_rom_id = {
                let g = s.rom.lock().unwrap();
                let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
                let rd = &rs.store.roms[rs.rom_def_idx];
                let (Some(id_addr), Some(id_str)) = (rd.id_addr, rd.id_string.as_deref()) else {
                    return Ok(json!({
                        "status": "rom_mismatch",
                        "reason": "open ROM definition has no internal ID address/string",
                    }));
                };
                if id_str.is_empty() {
                    return Ok(json!({
                        "status": "rom_mismatch",
                        "reason": "open ROM definition has empty internal ID",
                    }));
                }
                (
                    ((rs.doc.origin + id_addr) & 0x00FF_FFFF),
                    id_str.as_bytes().to_vec(),
                )
            };
            let (reply, recv) = std::sync::mpsc::channel();
            s.worker
                .send(WorkerCommand::RamTuneProbe {
                    expected_rom_id: Some(expected_rom_id.clone()),
                    reply,
                })
                .map_err(|e| e.to_string())?;
            let maybe_snap = recv
                .recv_timeout(std::time::Duration::from_secs(15))
                .map_err(|e| format!("ramtune_sync timeout: {e}"))?
                .map_err(|e| e.to_string())?;
            let Some(snap) = maybe_snap else {
                return Ok(json!({
                    "status": "rom_mismatch",
                    "note": "connected ECU ROM does not match the open ROM; no RAM-tuning checks performed",
                }));
            };
            if snap.connection_epoch != st.connection_epoch
                || !snap.for_connection(&s.worker.status.load())
            {
                return Err("ECU connection changed during RAM sync; refresh again".into());
            }
            if !snap.supported {
                return Ok(json!({
                    "status": "unsupported",
                    "note": "connected ECU matches the open ROM, but the RAM-tune firmware profile could not be verified",
                }));
            }
            if !snap.directory_verified() {
                return Err("RAM-tune directory is not valid; no table definitions adopted".into());
            }
            let to_register: Vec<(String, u32, Vec<u8>)> = {
                let g = s.rom.lock().unwrap();
                let rs = g.as_ref().ok_or("no ROM open")?;
                let rd = &rs.store.roms[rs.rom_def_idx];
                let current_addr = rd.id_addr.map(|a| (rs.doc.origin + a) & 0x00FF_FFFF);
                if current_addr != Some(expected_rom_id.0)
                    || rd.id_string.as_deref().map(str::as_bytes)
                        != Some(expected_rom_id.1.as_slice())
                {
                    return Err("open ROM changed during RAM sync; refresh again".into());
                }
                let wanted: std::collections::HashSet<u32> = snap
                    .tables
                    .iter()
                    .filter(|t| t.allocated)
                    .map(|t| t.rom_addr)
                    .collect();
                let mut out = Vec::new();
                let mut matched = std::collections::HashSet::new();
                for t in &rd.tables {
                    if !(t.complete() && t.fits(&rs.doc)) {
                        continue;
                    }
                    let Some(addr) = t.addr else { continue };
                    let ecu_addr = (rs.doc.origin + addr) & 0x00FF_FFFF;
                    if !wanted.contains(&ecu_addr) || !matched.insert(ecu_addr) {
                        continue;
                    }
                    let len = t.sizex * t.sizey * t.st.size();
                    if let Some(bytes) = rs.doc.get(addr, len) {
                        out.push((t.name.trim().to_string(), ecu_addr, bytes.to_vec()));
                    }
                }
                out
            };
            let final_snap = if to_register.is_empty() {
                snap
            } else {
                let (reply, recv) = std::sync::mpsc::channel();
                s.worker
                    .send(WorkerCommand::RamTuneAdopt {
                        connection_epoch: snap.connection_epoch,
                        pull_seq: snap.pull_seq,
                        tables: to_register,
                        reply,
                    })
                    .map_err(|e| e.to_string())?;
                recv.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|e| format!("ramtune_sync adoption timeout: {e}"))?
                    .map_err(|e| e.to_string())?
            };
            let tables: Vec<Value> = final_snap
                .tables
                .iter()
                .filter(|t| t.allocated)
                .map(|t| {
                    json!({
                        "name": t.name,
                        "rom_addr": format!("{:#08x}", t.rom_addr),
                        "ram_addr": t.ram_addr.map(|a| format!("{a:#08x}")),
                        "active": t.active,
                        "adopted": t.live.is_some(),
                    })
                })
                .collect();
            Ok(json!({
                "status": "ready",
                "in_ram": tables.len(),
                "running": final_snap.tables.iter().filter(|t| t.allocated && t.active).count(),
                "tables": tables,
            }))
        }
        "compare_csv_logs" => crate::log_tools::compare_csv_logs(args),
        "read_csv_log" => {
            let p = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or("path required")?;
            let ld = read_log_csv(Path::new(p)).map_err(|e| e.to_string())?;
            let duration_s = ld
                .markers
                .iter()
                .map(|m| m.time_ms)
                .fold(ld.times_ms.last().copied().unwrap_or(0.0), f64::max)
                / 1000.0;
            let start_ms = args
                .get("start_s")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .max(0.0)
                * 1000.0;
            let end_ms = args
                .get("end_s")
                .and_then(|v| v.as_f64())
                .map(|s| s * 1000.0)
                .unwrap_or(f64::INFINITY);
            let max_rows = args
                .get("max_rows")
                .and_then(|v| v.as_u64())
                .unwrap_or(80)
                .clamp(1, 500) as usize;

            let col_indices: Vec<usize> = match args.get("columns").and_then(|v| v.as_array()) {
                Some(req) if !req.is_empty() => {
                    let wanted: Vec<String> = req
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_ascii_lowercase()))
                        .collect();
                    ld.names
                        .iter()
                        .enumerate()
                        .filter(|(_, n)| {
                            let nl = n.to_ascii_lowercase();
                            wanted.iter().any(|w| nl == *w || nl.contains(w))
                        })
                        .map(|(i, _)| i)
                        .collect()
                }
                _ => (0..ld.names.len()).collect(),
            };
            let row_indices: Vec<usize> = ld
                .times_ms
                .iter()
                .enumerate()
                .filter(|&(_, &t)| t >= start_ms && t <= end_ms)
                .map(|(i, _)| i)
                .collect();

            let stats: Vec<Value> = col_indices
                .iter()
                .map(|&ci| {
                    let mut min = f64::INFINITY;
                    let mut max = f64::NEG_INFINITY;
                    let mut sum = 0.0;
                    let mut cnt = 0u64;
                    for &ri in &row_indices {
                        let v = ld.columns[ci][ri];
                        if v.is_finite() {
                            if v < min {
                                min = v;
                            }
                            if v > max {
                                max = v;
                            }
                            sum += v;
                            cnt += 1;
                        }
                    }
                    json!({
                        "name": ld.names[ci],
                        "count": cnt,
                        "min": if cnt > 0 { json!(round2(min)) } else { Value::Null },
                        "max": if cnt > 0 { json!(round2(max)) } else { Value::Null },
                        "mean": if cnt > 0 { json!(round2(sum / cnt as f64)) } else { Value::Null },
                    })
                })
                .collect();

            let stride = (row_indices.len() / max_rows).max(1);
            let sel_names: Vec<&str> = col_indices
                .iter()
                .map(|&ci| ld.names[ci].as_str())
                .collect();
            let rows: Vec<Value> = row_indices
                .iter()
                .step_by(stride)
                .take(max_rows)
                .map(|&ri| {
                    let mut obj = serde_json::Map::new();
                    obj.insert(
                        "time_s".into(),
                        json!((ld.times_ms[ri] / 1000.0 * 1000.0).round() / 1000.0),
                    );
                    for &ci in &col_indices {
                        let v = ld.columns[ci][ri];
                        obj.insert(
                            ld.names[ci].clone(),
                            if v.is_finite() {
                                json!(round2(v))
                            } else {
                                Value::Null
                            },
                        );
                    }
                    Value::Object(obj)
                })
                .collect();
            Ok(json!({
                "path": p,
                "total_samples": ld.times_ms.len(),
                "window_samples": row_indices.len(),
                "duration_s": round2(duration_s),
                "markers": ld.markers.iter().filter(|m| m.time_ms >= start_ms && m.time_ms <= end_ms).collect::<Vec<_>>(),
                "all_columns": ld.names,
                "selected_columns": sel_names,
                "stats": stats,
                "rows": rows,
            }))
        }
        "list_vehicles" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let vehicles: Vec<Value> = store
                .list_vehicles()
                .into_iter()
                .map(|v| {
                    let tunes = store.list_tunes(&v.id).len();
                    let logs = store.list_logs(&v.id).len();
                    json!({
                        "id": v.id, "make": v.make, "model": v.model, "year": v.year,
                        "owner": v.owner, "ecu_id": v.ecu_id, "rom_id": v.rom_id,
                        "vin": v.vin, "mileage": v.mileage, "mods": v.mods,
                        "notes": v.notes, "tunes_count": tunes, "logs_count": logs,
                    })
                })
                .collect();
            Ok(json!({"root": store.root().display().to_string(), "vehicles": vehicles}))
        }
        "get_vehicle" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let vid = args
                .get("vehicle_id")
                .and_then(|v| v.as_str())
                .ok_or("vehicle_id required")?;
            let v = store
                .get_vehicle(vid)
                .ok_or_else(|| format!("no vehicle with id {vid}"))?;
            let tunes: Vec<Value> = store
                .list_tunes(vid)
                .into_iter()
                .map(|r| {
                    let p = store.tune_path(vid, &r);
                    json!({
                        "id": r.id, "label": r.label, "rom_id": r.rom_id,
                        "sha256": r.sha256, "size": r.size, "notes": r.notes,
                        "created": r.created, "path": p.display().to_string(),
                    })
                })
                .collect();
            let logs: Vec<Value> = store
                .list_logs(vid)
                .into_iter()
                .map(|l| {
                    let p = store.log_path(vid, &l);
                    json!({
                        "id": l.id, "file": l.file, "ecu_id": l.ecu_id,
                        "note": l.note, "size": l.size, "created": l.created,
                        "path": p.display().to_string(),
                    })
                })
                .collect();
            Ok(json!({
                "vehicle": {
                    "id": v.id, "make": v.make, "model": v.model, "year": v.year,
                    "owner": v.owner, "ecu_id": v.ecu_id, "rom_id": v.rom_id,
                    "vin": v.vin, "mileage": v.mileage, "mods": v.mods, "notes": v.notes,
                },
                "tunes": tunes,
                "logs": logs,
            }))
        }
        "create_vehicle" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let make = args
                .get("make")
                .and_then(|v| v.as_str())
                .ok_or("make required")?;
            let model = args
                .get("model")
                .and_then(|v| v.as_str())
                .ok_or("model required")?;
            let year = args
                .get("year")
                .and_then(|v| v.as_str())
                .ok_or("year required")?;
            let mut v = store.create_vehicle(make, model, year);
            if let Some(x) = args.get("owner").and_then(|v| v.as_str()) {
                v.owner = x.into();
            }
            if let Some(x) = args.get("ecu_id").and_then(|v| v.as_str()) {
                v.ecu_id = x.into();
            }
            if let Some(x) = args.get("rom_id").and_then(|v| v.as_str()) {
                v.rom_id = x.into();
            }
            if let Some(x) = args.get("vin").and_then(|v| v.as_str()) {
                v.vin = x.trim().to_ascii_uppercase();
            }
            if let Some(x) = args.get("mileage").and_then(|v| v.as_str()) {
                v.mileage = x.into();
            }
            if let Some(x) = args.get("notes").and_then(|v| v.as_str()) {
                v.notes = x.into();
            }
            if let Some(arr) = args.get("mods").and_then(|v| v.as_array()) {
                v.mods = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
            }
            let saved = store.update_vehicle(v).map_err(|e| e.to_string())?;
            Ok(
                json!({"created": true, "id": saved.id, "make": saved.make, "model": saved.model, "year": saved.year}),
            )
        }
        "update_vehicle" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let vid = args
                .get("vehicle_id")
                .and_then(|v| v.as_str())
                .ok_or("vehicle_id required")?;
            let mut v = store
                .get_vehicle(vid)
                .ok_or_else(|| format!("no vehicle with id {vid}"))?;
            if let Some(x) = args.get("make").and_then(|v| v.as_str()) {
                v.make = x.into();
            }
            if let Some(x) = args.get("model").and_then(|v| v.as_str()) {
                v.model = x.into();
            }
            if let Some(x) = args.get("year").and_then(|v| v.as_str()) {
                v.year = x.into();
            }
            if let Some(x) = args.get("owner").and_then(|v| v.as_str()) {
                v.owner = x.into();
            }
            if let Some(x) = args.get("ecu_id").and_then(|v| v.as_str()) {
                v.ecu_id = x.into();
            }
            if let Some(x) = args.get("rom_id").and_then(|v| v.as_str()) {
                v.rom_id = x.into();
            }
            if let Some(x) = args.get("vin").and_then(|v| v.as_str()) {
                v.vin = x.trim().to_ascii_uppercase();
            }
            if let Some(x) = args.get("mileage").and_then(|v| v.as_str()) {
                v.mileage = x.into();
            }
            if let Some(x) = args.get("notes").and_then(|v| v.as_str()) {
                v.notes = x.into();
            }
            if let Some(arr) = args.get("mods").and_then(|v| v.as_array()) {
                v.mods = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
            }
            let saved = store.update_vehicle(v).map_err(|e| e.to_string())?;
            Ok(json!({"updated": true, "id": saved.id}))
        }
        "file_log_to_vehicle" => {
            let store =
                Store::open(s.store_root.lock().unwrap().as_path()).map_err(|e| e.to_string())?;
            let vid = args
                .get("vehicle_id")
                .and_then(|v| v.as_str())
                .ok_or("vehicle_id required")?;
            let csv_path = args
                .get("csv_path")
                .and_then(|v| v.as_str())
                .ok_or("csv_path required")?;
            let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("");
            let status = s.worker.status.load_full();
            if store
                .get_vehicle(vid)
                .is_some_and(|v| status.vin_conflict(&v.vin))
            {
                return Err("ECU-reported VIN differs from the saved vehicle".into());
            }
            let ecu_id = args
                .get("ecu_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| status.ecu_id.clone());
            let entry = store
                .add_log(vid, Path::new(csv_path), note, &ecu_id)
                .map_err(|e| e.to_string())?;
            let dest = store.log_path(vid, &entry);
            Ok(json!({
                "filed": true,
                "id": entry.id,
                "path": dest.display().to_string(),
                "ecu_id": entry.ecu_id,
                "size": entry.size,
            }))
        }
        "list_logcfg_params" => {
            let def = resolve_logger_def(s, args)?;
            let ecu_id = args
                .get("ecu_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| s.worker.status.load().ecu_id.clone());
            let ecu_lower = ecu_id.trim().to_ascii_lowercase();
            let filt = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let inc_calc = args
                .get("include_calc")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let inc_sw = args
                .get("include_switches")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let mut params: Vec<Value> = Vec::new();
            for p in &def.params {
                if p.depends && !inc_calc {
                    continue;
                }
                if !p.ecu_addresses.is_empty()
                    && (ecu_lower.is_empty()
                        || !p
                            .ecu_addresses
                            .iter()
                            .any(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower)))
                {
                    continue;
                }
                if !filt.is_empty()
                    && !p.name.to_ascii_lowercase().contains(&filt)
                    && !p.id.to_ascii_lowercase().contains(&filt)
                {
                    continue;
                }
                let units: Vec<&str> = p.conversions.iter().map(|c| c.units.as_str()).collect();
                params.push(json!({
                    "id": p.id,
                    "name": p.name,
                    "kind": if p.depends { "calc" } else if !p.ecu_addresses.is_empty() { "ecu" } else { "protocol" },
                    "units": units,
                }));
            }
            if inc_sw {
                for sw in &def.switches {
                    if !filt.is_empty()
                        && !sw.name.to_ascii_lowercase().contains(&filt)
                        && !sw.id.to_ascii_lowercase().contains(&filt)
                    {
                        continue;
                    }
                    params.push(json!({
                        "id": sw.id,
                        "name": sw.name,
                        "kind": "switch",
                        "units": [],
                    }));
                }
            }
            Ok(json!({
                "version": def.version,
                "ecu_id": ecu_id,
                "ecu_ids_count": def.ecu_ids().len(),
                "max_params": OP2_MAX_PARAMS,
                "matching": params.len(),
                "params": params,
            }))
        }
        "generate_logcfg" | "save_logcfg" => {
            let def = resolve_logger_def(s, args)?;
            let opts = parse_logcfg_args(s, args)?;
            let out = build_logcfg(&def, &opts);
            if name == "save_logcfg" {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or("path required")?;
                std::fs::write(path, &out.text).map_err(|e| format!("write {path}: {e}"))?;
                Ok(json!({
                    "saved": path,
                    "param_count": out.param_count,
                    "max_params": OP2_MAX_PARAMS,
                    "warnings": out.warnings,
                }))
            } else {
                Ok(json!({
                    "param_count": out.param_count,
                    "max_params": OP2_MAX_PARAMS,
                    "warnings": out.warnings,
                    "text": out.text,
                }))
            }
        }
        other => Err(format!("unimplemented tool: {other}")),
    }
}

/// case-insensitive, whitespace-tolerant table lookup by name
fn find_table(tables: &[rt_core::maps::TableDef], q: &str) -> Result<usize, String> {
    let ql = q.trim().to_lowercase();
    tables
        .iter()
        .position(|t| t.name.trim().to_lowercase() == ql)
        .or_else(|| {
            tables
                .iter()
                .position(|t| t.name.trim().to_lowercase().contains(&ql))
        })
        .ok_or_else(|| format!("no such table: {q}"))
}

/// ECU flash address + byte length of a table's *cell block* (defs store
/// file offsets; the MerpMod header needs the 24-bit flash address).
fn ecu_cell_addr(
    rs: &crate::hub::RomState,
    t: &rt_core::maps::TableDef,
) -> Result<(u32, usize), String> {
    let a = t
        .addr
        .ok_or_else(|| format!("table {} has no address in these defs", t.name.trim()))?;
    Ok((
        (rs.doc.origin + a) & 0x00FF_FFFF,
        t.sizex * t.sizey * t.st.size(),
    ))
}

/// Require this caller's pull to succeed before writing live bytes into ROM.
fn ram_snapshot_for_rom(
    s: &Session,
    want_pull: bool,
    wait_ms: u64,
) -> Result<std::sync::Arc<rt_core::snapshot::RamTuneSnapshot>, String> {
    let rt = if want_pull {
        let (reply, recv) = std::sync::mpsc::channel();
        s.worker
            .send(WorkerCommand::RamTunePullSnapshot { reply })
            .map_err(|e| e.to_string())?;
        let snapshot = recv
            .recv_timeout(std::time::Duration::from_millis(wait_ms))
            .map_err(|e| format!("RAM-tune refresh did not complete: {e}"))?
            .map_err(|e| format!("RAM-tune refresh failed: {e}"))?;
        std::sync::Arc::new(snapshot)
    } else {
        s.worker.ramtune.load_full()
    };
    if !rt.probed || !rt.supported {
        return Err(
            "ECU RAM live-tune not probed/supported (try tune_state or ramtune_pull first)".into(),
        );
    }
    Ok(rt)
}

#[cfg(test)]
#[test]
fn required_ram_refresh_never_uses_a_cached_snapshot() {
    let session = Session::start(20, None);
    session
        .worker
        .ramtune
        .store(std::sync::Arc::new(rt_core::snapshot::RamTuneSnapshot {
            probed: true,
            supported: true,
            pull_seq: 42,
            ..Default::default()
        }));
    assert_eq!(
        ram_snapshot_for_rom(&session, false, 1000)
            .unwrap()
            .pull_seq,
        42
    );
    let failure = ram_snapshot_for_rom(&session, true, 1000).unwrap_err();
    assert!(failure.contains("no adapter connected"), "{failure}");
}

/// Look up the opened ROM's table for a ramtune_* tool call.
fn resolve_table_addr(s: &Session, args: &Value) -> Result<(String, u32), String> {
    let g = s.rom.lock().unwrap();
    let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
    let ti = find_table(
        &rs.store.roms[rs.rom_def_idx].tables,
        args.get("name")
            .and_then(|v| v.as_str())
            .ok_or("name required")?,
    )?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    let (ecu_addr, _) = ecu_cell_addr(rs, t)?;
    Ok((t.name.trim().to_string(), ecu_addr))
}

/// If the table's RAM copy is live on the ECU, push the ROM doc's current
/// cell bytes to it (edit_map_cell / revert_map_table stay in sync with a
/// running table). Returns true when a live push was queued.
fn maybe_live_push(s: &Session, rs: &crate::hub::RomState, t: &rt_core::maps::TableDef) -> bool {
    let Ok((ecu_addr, len)) = ecu_cell_addr(rs, t) else {
        return false;
    };
    let loaded = {
        let rt = s.worker.ramtune.load_full();
        rt.tables
            .iter()
            .any(|x| x.rom_addr == ecu_addr && x.allocated)
    };
    if !loaded {
        return false;
    }
    match rs.doc.get(t.addr.unwrap(), len) {
        Some(bytes) => {
            s.command(WorkerCommand::RamTuneUpdate {
                rom_addr: ecu_addr,
                bytes: bytes.to_vec(),
            });
            true
        }
        None => false,
    }
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        v
    }
}

fn resolve_logger_def(s: &Session, args: &Value) -> Result<std::sync::Arc<LoggerDef>, String> {
    if let Some(p) = args
        .get("logger_xml")
        .and_then(|v| v.as_str())
        .filter(|p| !p.trim().is_empty())
    {
        let def = LoggerDef::load(Path::new(p)).map_err(|e| format!("load logger_xml: {e}"))?;
        return Ok(std::sync::Arc::new(def));
    }
    s.logger_def
        .clone()
        .ok_or_else(|| "no logger definitions loaded in session (pass logger_xml path)".into())
}

fn parse_logcfg_args(s: &Session, args: &Value) -> Result<LogCfgOptions, String> {
    let ecu_id = args
        .get("ecu_id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| s.worker.status.load().ecu_id.clone());
    let protocol = match args
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("ssmcan")
    {
        "ssmcan" => LogCfgProtocol::SsmCan,
        "ssmk" => LogCfgProtocol::SsmK,
        other => {
            return Err(format!(
                "unknown protocol '{other}' (expected ssmcan or ssmk)"
            ));
        }
    };
    let trigger = match args
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("defogger")
    {
        "defogger" => LogCfgTrigger::Defogger,
        "engine_running" => LogCfgTrigger::EngineRunning,
        "always_on" => LogCfgTrigger::AlwaysOn,
        other => {
            return Err(format!(
                "unknown trigger '{other}' (expected defogger, engine_running, or always_on)"
            ));
        }
    };
    let arr = args
        .get("params")
        .and_then(|v| v.as_array())
        .ok_or("params array required")?;
    let mut selected = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or("each params entry requires an 'id'")?
            .trim()
            .to_string();
        let units = item
            .get("units")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|u| !u.is_empty());
        let sampgroup = item
            .get("sampgroup")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(15) as u8;
        selected.push(LogCfgParamSelection {
            id,
            units,
            sampgroup,
        });
    }
    Ok(LogCfgOptions {
        ecu_id,
        protocol,
        trigger,
        zero_sample_count: args
            .get("zero_sample_count")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        zero_time_count: args
            .get("zero_time_count")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        debug_noout: args
            .get("debug_noout")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        selected,
    })
}
