//! Names, descriptions and argument schemas of every tool.

use serde_json::{Value, json};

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
            desc: "decoded axes, static row labels, engineering cells, switch choices [name, value] and RAM eligibility",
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
            desc: "Read the ENTIRE physical ECU flash with a kernel in ECU RAM (read-only), over CAN or K-Line. Works in the car and on a bench: parked, ignition on, engine off (checked), good battery. RLiveTuner detects the kernel: use the flash_kernel profile, ECU ID and connection_epoch reported by worker_status; flash_method says why an ECU has none. The SSM application is suspended during the read: stop logging first, and leave the ignition on until it finishes. Creates a new absolute *.ecu-flash.bin file; never writes the ECU. The application resumes only after an ignition power-cycle.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"profile":{"type":"string","enum":rt_comms::ssm_can::denso_backup::BackupProfile::writable_names()},"path":{"type":"string"},"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0}},"required":["profile","path","expected_ecu_id","connection_epoch"]}),
        },
        T {
            name: crate::flash_write::TOOL,
            desc: "PHYSICAL FLASH WRITE with a kernel in ECU RAM, over CAN or K-Line (SPEC §14). Works in the car and on a bench: parked, ignition on, engine off (checked), battery charger or maintainer connected, ignition left on until the write is verified. K-Line writes have only been tested against a simulated ECU: tell the user. Refuses unless: identified ECU + epoch match worker_status, the profile is writable, the image is exactly the profile size with a caller-echoed SHA-256, the image boot code equals the ECU's (checked before any erase: a ROM for another ECU type is refused), and every checksum matches or is CORRECTED IN MEMORY (edited ROMs: on by default — the result carries checksum_repair {stored,required} and image_sha256 becomes the sha256 of the bytes actually written; fix_checksum:false restores the hard refusal). A prior READ is NOT required: writing works with no backup on record (the result then warns there is no on-bus recovery source); a RECORDED backup's file integrity is still verified when present, and restore_ecu_flash still requires one. dry_run defaults true (kernel DISABLE mode: full pipeline, flash untouched). ALWAYS requires explicit user confirmation, even under Unattended policy. Real writes verify every byte via the resident kernel before restart. Power-cycle only after success to start the application.  Real writes gate ONLY on the adapter-measured VBATT supply (OpenPort VBAT pin, >= 11.5 V, re-checked before FLASH_ENABLE and before every block write); a real write is also refused when the adapter cannot read VBATT. The kernel's 0x04 reading is an ECU-side sense point (apparently post-regulator) and NEVER gates — logged for forensics only.  voltage_floor_override=true only when the operator has verified supply at the ECU pins.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"profile":{"type":"string","enum":rt_comms::ssm_can::denso_backup::BackupProfile::writable_names()},"path":{"type":"string"},"expected_image_sha256":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"expected_ecu_id":{"type":"string"},"connection_epoch":{"type":"integer","minimum":0},"dry_run":{"type":"boolean"},"voltage_floor_override":{"type":"boolean"},"fix_checksum":{"type":"boolean"}},"required":["profile","path","expected_image_sha256","expected_ecu_id","connection_epoch"]}),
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
            desc: "Read a 1–64 byte block of on-chip RAM over the existing ECU connection. Works on A2TB000N and on any ECU whose dynamic_ram_tuning is verified in ecu_patch_catalog (run ramtune_sync first). Read-only bus operation; no MMIO, flash, unlock or writes. Returns hex in address order; multi-request reads are not atomic.",
            action: true,
            schema: json!({"type":"object","properties":{"address":{"type":"string","description":"0x-prefixed 24-bit or full RAM address, e.g. 0xFFFF3B00"},"length":{"type":"integer","minimum":1,"maximum":rt_comms::worker::RAM_SNAPSHOT_MAX_BYTES},"expected_ecu_id":{"type":"string","minLength":1,"description":"ecu_id from worker_status"}},"required":["address","length","expected_ecu_id"],"additionalProperties":false}),
        },
        T {
            name: "open_rom",
            desc: "open a ROM image + MeRp/RomRaider defs XML (local files only, never touches the ECU); refuses while the open ROM has unsaved edits unless discard_unsaved is true",
            action: false,
            schema: json!({"type":"object","properties":{"rom_path":{"type":"string"},"defs_path":{"type":"string"},"discard_unsaved":{"type":"boolean"}},"required":["rom_path","defs_path"]}),
        },
        T {
            name: "edit_map_cell",
            desc: "edit one ROM table cell (engineering value or exact switch value from get_rom_table choices, in-memory until save_rom)",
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
            desc: "batch op on selected cells: set/add/multiply/increment/decrement/increment_raw/decrement_raw/increment_finest/decrement_finest (smallest storable change of the engineering value)/revert/interp_horizontal/interp_vertical/interp_2d; target rom (default) or ram",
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
            desc: "single-op RAM->ROM copy: pull the ECU window and bake ONE table's live bytes into the ROM model; save_rom to persist. Refuses when it would lose cells edited only in the ROM, unless replace_rom_edits is true (ask the user first)",
            action: true,
            schema: json!({"type":"object","properties":{"name":{"type":"string"},"pull":{"type":"boolean"},"wait_ms":{"type":"integer"},"replace_rom_edits":{"type":"boolean"}},"required":["name"]}),
        },
        T {
            name: "save_rom",
            desc: "write the edited ROM to disk (original path unless path given)",
            action: true,
            schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        },
        T {
            name: "close_rom",
            desc: "close the opened ROM image; refuses while it has unsaved edits unless discard_unsaved is true",
            action: true,
            schema: json!({"type":"object","properties":{"discard_unsaved":{"type":"boolean"}}}),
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
            desc: "copy a ROM table with an ECU lookup axis into an ECU RAM slot (register + allocate; prerequisite for running it from RAM)",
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
            desc: "bake the ECU's live RAM table bytes into the open ROM image (the live-tune end step); then save_rom to a NEW file for flashing. Refuses when it would lose cells edited only in the ROM, unless replace_rom_edits is true (ask the user first)",
            action: true,
            schema: json!({"type":"object","properties":{"pull":{"type":"boolean"},"wait_ms":{"type":"integer"},"replace_rom_edits":{"type":"boolean"}}}),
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
            desc: "Read the Logger gauge limits, currently logged channel and unit choices, and fresh readings (index-aligned with gauges; null when unavailable). The Logger always shows a gauge for every selected channel; an entry here only adds its limits.",
            action: false,
            schema: json!({"type":"object","properties":{}}),
        },
        T {
            name: "set_gauge_dashboard",
            desc: "Replace all Logger gauge limits and the mute setting (to show other gauges, change the selected channels instead); use exact channel/unit pairs from get_gauge_dashboard. Thresholds are in those units and ordered low critical < low warning < high warning < high critical. Critical alerts are optional and one-shot.",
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
            desc: "Set the Logger Push rates for exact catalog-matched ordinary parameters (max 48 at 20 Hz; the 100 Hz limit is max_fast in get_dynamic_push_v2, 12 or 18). Empty clears Push. Polling remains available.",
            action: true,
            schema: json!({"type":"object","additionalProperties":false,"properties":{"channels":{"type":"array","maxItems":rt_core::dynamic_push_v2::MAX_CHANNELS,"items":{"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"hz":{"enum":[20,100]}},"required":["name","hz"]}}},"required":["channels"]}),
        },
        T {
            name: "list_logging_profiles",
            desc: "personal and built-in stage profiles, matched logger channels and unavailable signals",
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
            desc: "select a logging profile by exact name. Built-in Poll stages clear Push. Push variants require a compatible connected ECU and prioritize 100 Hz over 20 Hz.",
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
            desc: "verify the connected ECU's ROM matches the open ROM by internal ID and, where the ROM has a known one, checksum (status revision_mismatch: same ID, other checksum); if it matches, probe dynamic RAM tuning and register/adopt every table already in ECU RAM",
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
            schema: logcfg_schema(),
        },
        T {
            name: "save_logcfg",
            desc: "generate an OpenPort 2.0 standalone logcfg.txt and write it to disk (e.g. root of the OpenPort 2.0 microSD card)",
            action: true,
            schema: {
                let mut schema = logcfg_schema();
                schema["properties"]["path"] = json!({"type":"string"});
                schema["required"] = json!(["path", "params"]);
                schema
            },
        },
    ];
    tools.extend(crate::diagnostics::tools());
    tools.extend(crate::tune_assist::tools());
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

/// What both LogCfg tools take.
fn logcfg_schema() -> Value {
    json!({"type":"object","properties":{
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
    },"required":["params"]})
}
