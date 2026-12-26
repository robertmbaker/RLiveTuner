//! MerpMod RAM live-tune (table-scoped only; no raw RAM pokes)
//!
//! These queue commands onto the bus thread; poll tune_state for
//! the confirmed ECU-side state. Ordering is worker-enforced:
//! load (register+allocate) -> enable; enable of an unallocated
//! table is rejected there with an explicit reason.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use rt_comms::worker::WorkerCommand;
use rt_core::rom_identity::RomIdentity;
use rt_core::snapshot::{RamTableStatus, RamTuneSnapshot};

use super::rom::{ecu_cell_addr, rom_table};
use crate::hub::{RomState, Session};

pub(super) fn tune_state(s: &Session) -> Result<Value, String> {
    let st = s.worker.status.load_full();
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

pub(super) fn ramtune_load_table(s: &Session, args: &Value) -> Result<Value, String> {
    let (name, ecu_addr, bytes, rom) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
        let ti = rom_table(rs, args)?;
        let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
        if !(t.complete() && t.fits(&rs.doc)) {
            return Err(format!(
                "table {} is not editable from these defs",
                t.name.trim()
            ));
        }
        if !t.supports_ram() {
            return Err("RAM tuning requires an ECU lookup axis".into());
        }
        let (ecu_addr, len) = ecu_cell_addr(rs, t)?;
        let bytes = rs
            .doc
            .get(t.addr.unwrap(), len)
            .ok_or("table bytes outside ROM image")?
            .to_vec();
        let rom = open_rom_identity(rs)?;
        (t.name.trim().to_string(), ecu_addr, bytes, rom)
    };
    let commands = vec![
        WorkerCommand::RamTuneRegister {
            name: name.clone(),
            rom_addr: ecu_addr,
            rom_bytes: bytes.clone(),
        },
        WorkerCommand::RamTuneAllocate {
            rom_addr: ecu_addr,
            on: true,
        },
    ];
    s.command(WorkerCommand::RamTuneForRom { rom, commands });
    Ok(
        json!({"queued": true, "table": name, "rom_addr": format!("{ecu_addr:#08x}"),
              "len": bytes.len(),
              "note": "poll tune_state; then ramtune_enable to run from RAM"}),
    )
}

/// Run a loaded table from RAM, or go back to its ROM copy.
pub(super) fn ramtune_run(s: &Session, args: &Value, on: bool) -> Result<Value, String> {
    let (tname, ecu_addr, rom) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open (use open_rom)")?;
        let (name, addr) = table_addr(rs, args, on)?;
        (name, addr, open_rom_identity(rs))
    };
    let command = WorkerCommand::RamTuneActivate {
        rom_addr: ecu_addr,
        on,
    };
    // Going back to ROM is safe on any ECU, so it needs no proof.
    s.command(if on {
        WorkerCommand::RamTuneForRom {
            rom: rom?,
            commands: vec![command],
        }
    } else {
        command
    });
    Ok(
        json!({"queued": true, "table": tname, "rom_addr": format!("{ecu_addr:#08x}"),
              "run_from_ram": on, "note": "verify via tune_state"}),
    )
}

pub(super) fn ramtune_release(s: &Session, args: &Value) -> Result<Value, String> {
    let (name, ecu_addr, rom) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or(NO_ROM)?;
        let (name, addr) = table_addr(rs, args, false)?;
        (name, addr, open_rom_identity(rs)?)
    };
    let command = WorkerCommand::RamTuneAllocate {
        rom_addr: ecu_addr,
        on: false,
    };
    // Another ROM's table may have its edits at this address.
    s.command(WorkerCommand::RamTuneForRom {
        rom,
        commands: vec![command],
    });
    Ok(json!({"queued": true, "table": name, "rom_addr": format!("{ecu_addr:#08x}")}))
}

/// Re-read the ECU's RAM-tune window and rebuild the engine's view
/// from the ECU's own allocation table. Tables allocated in an
/// earlier session (RAM_PERSIST) or by another actor become
/// visible with their live bytes.
pub(super) fn ramtune_pull(s: &Session) -> Result<Value, String> {
    let before = s.worker.ramtune.load_full().pull_seq;
    s.command(WorkerCommand::RamTuneInit);
    Ok(json!({"queued": true, "pull_seq_before": before,
              "note": "poll tune_state; pull_seq increments on success"}))
}

const EDITS_LOST: &str = "ROM edits would be lost: ";
const ASK_FIRST: &str = ". Nothing was copied. Ask the user, then repeat with replace_rom_edits=true to replace them with the RAM values";

/// Stop before RAM values replace cells edited only in the ROM, unless the
/// caller has accepted that.
fn check_rom_edits(args: &Value, lost: &[(String, usize)]) -> Result<(), String> {
    if lost.is_empty() || args["replace_rom_edits"].as_bool() == Some(true) {
        return Ok(());
    }
    let tables: Vec<_> = lost
        .iter()
        .map(|(name, n)| format!("{name} ({n} {})", if *n == 1 { "cell" } else { "cells" }))
        .collect();
    Err(format!("{EDITS_LOST}{}{ASK_FIRST}", tables.join(", ")))
}

/// The tables named by an error from `check_rom_edits`.
pub fn rom_edits_at_risk(error: &str) -> Option<&str> {
    error.strip_prefix(EDITS_LOST)?.strip_suffix(ASK_FIRST)
}

/// The end-state of a live tune: bake the ECU's current RAM table
/// bytes into the open ROM image, then save_rom to a NEW file and
/// review the saved image before flashing.
pub(super) fn commit_live_tune_to_rom(s: &Session, args: &Value) -> Result<Value, String> {
    let want_pull = args["pull"].as_bool().unwrap_or(true);
    let wait_ms = args["wait_ms"].as_u64().unwrap_or(3000);
    let rom = open_rom_identity(s.rom.lock().unwrap().as_ref().ok_or(NO_ROM)?)?;
    let rt = ram_snapshot_for_rom(s, &rom, want_pull, wait_ms)?;
    let strict = args["require_complete"].as_bool().unwrap_or(false);
    if strict
        && (!want_pull
            || !rt.for_connection(&s.worker.status.load())
            || !rt.directory_verified()
            || rt.tables.iter().any(|t| t.pending()))
    {
        return Err(
            "Finish pending RAM changes and refresh the live tables before preparing a ROM.".into(),
        );
    }

    let mut g = s.rom.lock().unwrap();
    let rs = same_rom(g.as_mut(), &rt)?;
    let mut updates = Vec::new();
    let mut lost = Vec::new();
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
                && td.supports_ram()
                && td.fits(&rs.doc)
                && (rs.doc.origin.wrapping_add(td.addr.unwrap()) & 0x00FF_FFFF) == st.rom_addr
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
        let n = rs.doc.edits_lost_to_ram(td, &live);
        if n > 0 {
            lost.push((td.name.trim().to_string(), n));
        }
        updates.push((
            td.name.trim().to_string(),
            td.addr.unwrap(),
            st.rom_addr,
            live,
        ));
    }
    if strict && !not_in_defs.is_empty() {
        return Err(format!(
            "{} RAM table(s) could not be matched. Check definitions and refresh before writing.",
            not_in_defs.len()
        ));
    }
    check_rom_edits(args, &lost)?;
    for (name, offset, rom_addr, live) in updates {
        let changed = rs.doc.set_bytes(offset, &live).map_err(|e| e.to_string())?;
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

/// The table's entry in the ECU's RAM-tune window, if it holds a RAM copy.
pub(crate) fn allocated_table<'a>(
    rt: &'a RamTuneSnapshot,
    ecu_addr: u32,
    name: &str,
) -> Result<&'a RamTableStatus, String> {
    let entry = rt.tables.iter().find(|t| t.rom_addr == ecu_addr);
    let entry =
        entry.ok_or_else(|| format!("{name} is not registered in the RAM live-tune window"))?;
    if !entry.allocated {
        return Err(format!("{name} has no RAM slot (ramtune_load_table first)"));
    }
    Ok(entry)
}

/// Single-table RAM -> ROM copy (the per-table counterpart of
/// commit_live_tune_to_rom): fresh pull, bake live bytes into the
/// ROM model, leave every other table alone.
pub(super) fn copy_ram_table_to_rom(s: &Session, args: &Value) -> Result<Value, String> {
    let want_pull = args["pull"].as_bool().unwrap_or(true);
    let wait_ms = args["wait_ms"].as_u64().unwrap_or(3000);
    let (tname, ecu_addr, rom) = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or(NO_ROM)?;
        let (name, addr) = table_addr(rs, args, true)?;
        (name, addr, open_rom_identity(rs)?)
    };
    let rt = ram_snapshot_for_rom(s, &rom, want_pull, wait_ms)?;
    let entry = allocated_table(&rt, ecu_addr, &tname)?;
    let live = entry
        .live
        .clone()
        .ok_or_else(|| format!("{tname}: no live bytes read from the ECU (ramtune_pull first)"))?;
    let mut g = s.rom.lock().unwrap();
    let rs = same_rom(g.as_mut(), &rt)?;
    let ti = rom_table(rs, args)?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    if t.sizex * t.sizey * t.st.size() != live.len() {
        return Err(format!(
            "live bytes {} != table size {}",
            live.len(),
            t.sizex * t.sizey * t.st.size()
        ));
    }
    let a = t.addr.ok_or("table has no ROM address to write back to")?;
    let n = rs.doc.edits_lost_to_ram(t, &live);
    if n > 0 {
        check_rom_edits(args, &[(tname.clone(), n)])?;
    }
    let changed = rs.doc.set_bytes(a, &live).map_err(|e| e.to_string())?;
    Ok(
        json!({"table": tname, "bytes_changed": changed, "edited_total": rs.doc.edited.len(),
              "note": "ECU RAM bytes copied into the ROM model; save_rom to persist"}),
    )
}

/// What the ECU must report to match the open ROM: the internal ID, and the
/// checksum of a revision that this ROM was opened from or saved as. The error
/// says why the definition has no ID.
pub(crate) fn open_rom_identity(rs: &RomState) -> Result<RomIdentity, &'static str> {
    let rd = &rs.store.roms[rs.rom_def_idx];
    let (Some(addr), Some(id)) = (rd.id_addr, rd.id_string.as_deref()) else {
        return Err("open ROM definition has no internal ID address/string");
    };
    if id.is_empty() {
        return Err("open ROM definition has empty internal ID");
    }
    if rd.confirmed_id(&rs.doc).is_none() {
        return Err("the open ROM does not hold the internal ID its definition gives");
    }
    let addr = rs.doc.origin.wrapping_add(addr) & 0x00FF_FFFF;
    Ok(RomIdentity {
        id: (addr, id.as_bytes().to_vec()),
        checksums: rs.doc.ecu_checksums(),
    })
}

/// How the ROM in the ECU compares with an open ROM that has the same ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomCheck {
    /// The checksum is that of the open ROM.
    Checksum(u32),
    /// This kind of ROM has no known checksum. Only the ID was compared.
    IdOnly,
    /// Another revision, which the user chose to use this ROM with.
    Accepted(u32),
    /// Another revision: no RAM tuning.
    OtherRevision { ecu: u32, rom: u32 },
}

impl RomCheck {
    fn key(self) -> &'static str {
        match self {
            Self::Checksum(_) => "checksum",
            Self::IdOnly => "id_only",
            Self::Accepted(_) => "accepted_by_user",
            Self::OtherRevision { .. } => "other_revision",
        }
    }
}

/// `None` if the ECU was not checked, or runs a ROM with another ID.
fn rom_check(rs: &RomState, rt: &RamTuneSnapshot) -> Option<RomCheck> {
    let rom = open_rom_identity(rs).ok()?;
    if let Some(ecu) = rom.other_revision(rt) {
        let rom = rs.doc.checksum()?;
        return Some(RomCheck::OtherRevision { ecu, rom });
    }
    if !rom.runs_on(rt) {
        return None;
    }
    Some(
        match rt.rom_checksum.filter(|_| !rom.checksums.is_empty()) {
            Some(sum) if rs.doc.accepted_by_user(sum) => RomCheck::Accepted(sum),
            Some(sum) => RomCheck::Checksum(sum),
            None => RomCheck::IdOnly,
        },
    )
}

/// [`RomCheck`] of the open ROM and the connected ECU.
pub fn ecu_rom_check(s: &Session) -> Option<RomCheck> {
    let rom = s.rom.lock().unwrap();
    let rt = s.worker.ramtune.load();
    if !rt.for_connection(&s.worker.status.load()) {
        return None;
    }
    rom_check(rom.as_ref()?, &rt)
}

/// The ECU's RAM copies, if that ECU is known to run the open ROM. Addresses
/// alone do not tell: another ROM can have another table there, and another
/// revision other values.
pub fn ram_of_open_rom(s: &Session, rs: &RomState) -> Option<Arc<RamTuneSnapshot>> {
    let rt = s.worker.ramtune.load_full();
    let known = rt.for_connection(&s.worker.status.load())
        && open_rom_identity(rs).is_ok_and(|rom| rom.runs_on(&rt));
    known.then_some(rt)
}

const NO_ROM: &str = "no ROM open (use open_rom)";

/// The open ROM, if it still is the one the RAM values were read for.
fn same_rom<'a>(
    rom: Option<&'a mut RomState>,
    rt: &RamTuneSnapshot,
) -> Result<&'a mut RomState, &'static str> {
    let rs = rom.ok_or(NO_ROM)?;
    if !open_rom_identity(rs)?.runs_on(rt) {
        return Err("The open ROM changed. Nothing was copied");
    }
    Ok(rs)
}

/// The open ROM's tables that have a slot in the ECU's RAM window, with their
/// ECU addresses and ROM bytes.
fn tables_in_ram(rs: &RomState, snap: &RamTuneSnapshot) -> Vec<(String, u32, Vec<u8>)> {
    let wanted: HashSet<u32> = snap
        .tables
        .iter()
        .filter(|t| t.allocated)
        .map(|t| t.rom_addr)
        .collect();
    let mut matched = HashSet::new();
    let mut out = Vec::new();
    for t in &rs.store.roms[rs.rom_def_idx].tables {
        let Some(addr) = t.addr.filter(|_| t.supports_ram() && t.fits(&rs.doc)) else {
            continue;
        };
        let ecu_addr = rs.doc.origin.wrapping_add(addr) & 0x00FF_FFFF;
        if !wanted.contains(&ecu_addr) || !matched.insert(ecu_addr) {
            continue;
        }
        let len = t.sizex * t.sizey * t.st.size();
        if let Some(bytes) = rs.doc.get(addr, len) {
            out.push((t.name.trim().to_string(), ecu_addr, bytes.to_vec()));
        }
    }
    out
}

/// One line for the app log: which file was compared with the ECU, and what
/// was found.
fn sync_log_line(file: &str, rom: &RomIdentity, ecu: Option<u32>, result: &str) -> String {
    let id = String::from_utf8_lossy(&rom.id.1);
    let sums = |sums: &[u32]| match sums {
        [] => "none".into(),
        _ => {
            let sums: Vec<_> = sums.iter().map(|c| format!("{c:08X}")).collect();
            sums.join("/")
        }
    };
    let ecu = ecu.map_or("not compared".into(), |c| format!("{c:08X}"));
    format!(
        "ROM check: {result} | {file} | ID {id} | accepted checksum {} | ECU checksum {ecu}",
        sums(&rom.checksums)
    )
}

pub(super) fn ramtune_sync(s: &Session) -> Result<Value, String> {
    let opened = s.rom.lock().unwrap().as_ref().and_then(|rs| {
        let file = rs.doc.path.as_ref()?.display().to_string();
        Some((file, open_rom_identity(rs).ok()?))
    });
    let mut ecu = None;
    let result = sync_with_ecu(s, &mut ecu);
    if let Some((file, rom)) = opened {
        let outcome = match &result {
            Ok(v) => match (v["status"].as_str(), v["rom_check"].as_str()) {
                (Some(status), Some(check)) => format!("{status}, matched by {check}"),
                (status, _) => status.unwrap_or_default().into(),
            },
            Err(e) => format!("failed: {e}"),
        };
        log::info!("{}", sync_log_line(&file, &rom, ecu, &outcome));
    }
    result
}

/// `ecu_checksum` gets the checksum that was read from the ECU.
fn sync_with_ecu(s: &Session, ecu_checksum: &mut Option<u32>) -> Result<Value, String> {
    let st = s.worker.status.load_full();
    if !st.connected {
        return Err("no ECU connected (call connect first)".into());
    }
    let rom = {
        let g = s.rom.lock().unwrap();
        match open_rom_identity(g.as_ref().ok_or("no ROM open (use open_rom)")?) {
            Ok(rom) => rom,
            Err(reason) => return Ok(json!({"status": "rom_mismatch", "reason": reason})),
        }
    };
    let (reply, recv) = std::sync::mpsc::channel();
    s.worker
        .send(WorkerCommand::RamTuneProbe {
            rom: Some(rom.clone()),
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
    if snap.connection_epoch != st.connection_epoch || !snap.for_connection(&s.worker.status.load())
    {
        return Err("ECU connection changed during RAM sync; refresh again".into());
    }
    *ecu_checksum = snap.rom_checksum;
    let check = {
        let g = s.rom.lock().unwrap();
        g.as_ref().and_then(|rs| rom_check(rs, &snap))
    };
    let check = match check {
        None => return Err("open ROM changed during RAM sync; refresh again".into()),
        Some(RomCheck::OtherRevision { ecu, rom }) => {
            return Ok(json!({
                "status": "revision_mismatch",
                "ecu_checksum": format!("{ecu:08X}"),
                "rom_checksum": format!("{rom:08X}"),
                "note": "the ECU has another revision of the open ROM (same calibration ID, other checksum); RAM tuning is refused. Open the ROM that is in the ECU. Only the user can accept this ROM anyway, in the Editor",
            }));
        }
        Some(check) => check.key(),
    };
    if !snap.supported {
        return Ok(json!({
            "status": "unsupported",
            "rom_check": check,
            "note": "connected ECU matches the open ROM, but the RAM-tune firmware profile could not be verified",
        }));
    }
    if !snap.directory_verified() {
        return Err("RAM-tune directory is not valid; no table definitions adopted".into());
    }
    let to_register = {
        let g = s.rom.lock().unwrap();
        let rs = g.as_ref().ok_or("no ROM open")?;
        if !open_rom_identity(rs).is_ok_and(|rom| rom.runs_on(&snap)) {
            return Err("open ROM changed during RAM sync; refresh again".into());
        }
        tables_in_ram(rs, &snap)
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
        "rom_check": check,
        "in_ram": tables.len(),
        "running": final_snap.tables.iter().filter(|t| t.allocated && t.active).count(),
        "tables": tables,
    }))
}

pub(super) fn read_ram_snapshot(s: &Session, args: &Value) -> Result<Value, String> {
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
        .ok_or("RAM snapshot span must be within on-chip RAM (1–64 bytes)")?;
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

/// Require this caller's pull to succeed before writing live bytes into ROM,
/// and the ECU to run that ROM: another one has other tables at the same
/// addresses.
fn ram_snapshot_for_rom(
    s: &Session,
    rom: &RomIdentity,
    want_pull: bool,
    wait_ms: u64,
) -> Result<std::sync::Arc<rt_core::snapshot::RamTuneSnapshot>, String> {
    let rt = if want_pull {
        let (reply, recv) = std::sync::mpsc::channel();
        s.worker
            .send(WorkerCommand::RamTunePullSnapshot {
                rom: Some(rom.clone()),
                reply,
            })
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
    if !rom.runs_on(&rt) {
        return Err("The stored RAM values are not known to belong to the open ROM. Repeat with a fresh pull".into());
    }
    Ok(rt)
}

#[cfg(test)]
#[test]
fn sync_log_names_the_file_and_both_checksums() {
    let mut rom = RomIdentity {
        id: (0x2000, b"A2TBAM16".to_vec()),
        checksums: vec![0x7935_A8F6, 1],
    };
    assert_eq!(
        sync_log_line("a.bin", &rom, Some(0x4B7C_D275), "revision_mismatch"),
        "ROM check: revision_mismatch | a.bin | ID A2TBAM16 | \
         accepted checksum 7935A8F6/00000001 | ECU checksum 4B7CD275"
    );
    rom.checksums.clear();
    assert!(
        sync_log_line("a.bin", &rom, None, "rom_mismatch")
            .ends_with("accepted checksum none | ECU checksum not compared")
    );
}

#[cfg(test)]
#[test]
fn required_ram_refresh_never_uses_a_cached_snapshot() {
    let session = Session::start(20, None);
    let mut rom = RomIdentity {
        id: (0x2000, b"A2TBAM16".to_vec()),
        checksums: vec![7],
    };
    session
        .worker
        .ramtune
        .store(std::sync::Arc::new(rt_core::snapshot::RamTuneSnapshot {
            probed: true,
            supported: true,
            pull_seq: 42,
            rom_id: Some(rom.id.clone()),
            rom_checksum: Some(7),
            ..Default::default()
        }));
    assert_eq!(
        ram_snapshot_for_rom(&session, &rom, false, 1000)
            .unwrap()
            .pull_seq,
        42
    );
    let failure = ram_snapshot_for_rom(&session, &rom, true, 1000).unwrap_err();
    assert!(failure.contains("no adapter connected"), "{failure}");
    rom.checksums = vec![8];
    assert!(ram_snapshot_for_rom(&session, &rom, false, 1000).is_err());
    rom.checksums.clear();
    rom.id.1 = b"OTHERROM".to_vec();
    assert!(ram_snapshot_for_rom(&session, &rom, false, 1000).is_err());
}

/// Look up the opened ROM's table for a ramtune_* tool call.
fn table_addr(rs: &RomState, args: &Value, require_lookup: bool) -> Result<(String, u32), String> {
    let ti = rom_table(rs, args)?;
    let t = &rs.store.roms[rs.rom_def_idx].tables[ti];
    if require_lookup && !t.supports_ram() {
        return Err("RAM tuning requires an ECU lookup axis".into());
    }
    let (ecu_addr, _) = ecu_cell_addr(rs, t)?;
    Ok((t.name.trim().to_string(), ecu_addr))
}
