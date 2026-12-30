// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! MerpMod RAM live-tune hosting
//!
//! The worker is the single owner of the livatune engine on the bus thread.
//! UI / AI layers only mutate state through WorkerCommands and read the
//! published RamTuneSnapshot — the allocate → load → run-from-RAM ordering
//! is enforced by livatune itself (stage_activation rejects unallocated
//! tables), so no caller can skip a step.

use std::collections::BTreeMap;

use rt_core::error::{Error, Result};
use rt_core::security::KEYMAT_A2TB000N_CAN;
use rt_core::snapshot::{RamTableStatus, RamTuneSnapshot, WorkerStatus};
use rt_core::ssm::{NAK_INVALID_KEY, NAK_SECURITY_DENIED};

use super::CellEdit;
use crate::livatune::{
    ACTIVE_BIT, DEFAULT_END_ADDR, DEFAULT_START_ADDR, LiveTuneState, MerpModLiveTune, RamTable,
};
use crate::ssm_can::SsmCan;

/// B7 MerpMod RAM-tune writer (`write_ramtune`). Bench A2TB000N: the
/// OEM B0 block write is never answered over CAN, so all livatune push
/// traffic goes through the patch's 0xB7 service, which is NOT security
/// gated — it answers or stays silent. The 0x27 seed/key retry loop is
/// kept only as belt-and-braces in case a future ECU NAKs B7 with a
/// security code; B7's own NAKs (0x13 malformed, 0x22 window/verify)
/// fail fast.
pub(super) fn write_ram(client: &mut SsmCan, addr: u32, data: &[u8]) -> Result<()> {
    for attempt in 0..3 {
        match client.write_ramtune(addr, data) {
            Ok(()) => return Ok(()),
            Err(Error::Nak { code, .. })
                if code == NAK_SECURITY_DENIED || code == NAK_INVALID_KEY =>
            {
                if attempt == 2 {
                    return Err(Error::Security("write still denied after 3 unlocks".into()));
                }
                client.unlock(KEYMAT_A2TB000N_CAN)?;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

pub(super) enum RtOp {
    Init,
    Probe,
    Register {
        name: String,
        rom_addr: u32,
        rom_bytes: Vec<u8>,
    },
    Allocate {
        rom_addr: u32,
        on: bool,
    },
    Activate {
        rom_addr: u32,
        on: bool,
    },
    EditCells {
        rom_addr: u32,
        edit: CellEdit,
    },
}

/// Resolve bounds from the running firmware, not the open ROM or SSM ECU ID.
/// Inspect the B7 dispatch entry too: default-off images can share the cal ID.
pub(super) fn ramtune_window(client: &mut SsmCan) -> Result<(u32, u32)> {
    let cal = client.read_consecutive(0x2000, 8)?;
    let (dispatch, handler, expected) = match cal.as_slice() {
        // These two are known without a patch file.
        b"A2TBAM16" => (
            0x93F4C,
            0xEFB00u32,
            // the original window, then the one that ends below the boot code's stack
            &[
                (DEFAULT_START_ADDR, DEFAULT_END_ADDR),
                (DEFAULT_START_ADDR, 0xFFBF00),
            ][..],
        ),
        b"A2UIAM16" => (
            0x8F6BC,
            0xFF9E0u32,
            // the original 908-byte window, then the enlarged one
            &[(0xFFB974, 0xFFBD00), (0xFFAEC4, 0xFFBF00)][..],
        ),
        _ => return learned_window(client),
    };
    if client.read_consecutive(dispatch, 4)? != handler.to_be_bytes() {
        return Err(Error::Other(
            "MerpMod RAM-tune B7 handler is not installed for this profile".into(),
        ));
    }
    // Reviewed B7 layouts store two adjacent big-endian window literals
    // at +0xF8. Refuse a different layout instead of guessing a window.
    let pool = client.read_consecutive(handler + 0xF8, 8)?;
    let bounds = (
        u32::from_be_bytes(pool[..4].try_into().unwrap()),
        u32::from_be_bytes(pool[4..].try_into().unwrap()),
    );
    if !expected.contains(&bounds) {
        return Err(Error::Other(
            "running B7 RAM window does not match the reviewed profile".into(),
        ));
    }
    Ok(bounds)
}

const B7_HOOK: &str = "Dynamic RAM Tuning - B7 direct dispatch";
/// The code of MerpMod's B7 handler, up to its constants. It is the same in
/// all ROMs. Another version may keep the window somewhere else.
const B7_CODE: (usize, &str) = (
    0xE4,
    "bc12bf09e06378fb052d45c164c3bf43fecee32dc08ec3945124f3359b2ce0c1",
);

/// For all other ROMs, a patch file tells where the ECU's B7 dispatch entry
/// is. The window is only taken from a handler with the reviewed code.
fn learned_window(client: &mut SsmCan) -> Result<(u32, u32)> {
    let fail = |why: &str| Err(Error::Other(why.into()));
    let hooks = match &client.ecu_id {
        Some(id) => rt_core::rom_hooks::load(id)?,
        None => None,
    };
    let Some(hook) = hooks.and_then(|h| h.hooks.get(B7_HOOK).copied()) else {
        return fail(
            "no patch file with RAM tuning for this ROM was used on this PC; choose its .patch file once in Patching",
        );
    };
    let word = |b: &[u8]| u32::from_be_bytes(b.try_into().unwrap());
    let handler = word(&client.read_consecutive(hook.address, 4)?);
    if handler == hook.stock {
        return fail("MerpMod RAM-tune B7 handler is not installed");
    }
    if !(0x2000..0xF_FF00).contains(&handler) || !handler.is_multiple_of(4) {
        return fail("the B7 dispatch entry is not valid");
    }
    let (len, sha256) = B7_CODE;
    if !rt_core::matches_sha256(&client.read_consecutive(handler, len)?, sha256) {
        return fail("the ECU has another version of the B7 handler");
    }
    let pool = client.read_consecutive(handler + 0xF8, 8)?;
    let (start, end) = (word(&pool[..4]), word(&pool[4..]));
    let ram = 0xFF_0000..=0xFF_C000;
    if !(ram.contains(&start) && ram.contains(&end) && start < end)
        || !start.is_multiple_of(4)
        || !end.is_multiple_of(4)
    {
        return fail("the RAM window in the B7 handler is not valid");
    }
    Ok((start, end))
}

/// Nothing probed yet, with the default window.
pub(super) fn empty_ramtune() -> RamTuneSnapshot {
    RamTuneSnapshot {
        window_start: DEFAULT_START_ADDR,
        window_end: DEFAULT_END_ADDR,
        ..Default::default()
    }
}

pub(super) fn ramtune_invalidate(
    lt: &mut Option<MerpModLiveTune>,
    names: &mut BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
    last_error: Option<String>,
) {
    *lt = None;
    names.clear();
    *rt = RamTuneSnapshot {
        probed: last_error.is_some(),
        pull_seq: rt.pull_seq,
        connection_epoch: rt.connection_epoch,
        last_error,
        ..Default::default()
    };
}

pub(super) fn ramtune_handle(
    client: &mut Option<SsmCan>,
    st: &mut WorkerStatus,
    lt: &mut Option<MerpModLiveTune>,
    names: &mut BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
    op: RtOp,
) {
    let Some(client) = client.as_mut() else {
        if !matches!(op, RtOp::Probe) {
            rt.last_error = Some("no adapter connected".into());
        }
        return;
    };
    // the bus must be connected before touching the window; `Worker::ramtune`
    // brings the link up for user commands
    if !st.connected {
        return;
    }
    let refresh = matches!(op, RtOp::Init | RtOp::Probe);
    if !refresh {
        // whatever fails below is reported again; an old failure is not
        rt.last_error = None;
    }
    rt.probed = true;
    rt.connection_epoch = st.connection_epoch;

    if !refresh && lt.as_ref().is_some_and(MerpModLiveTune::needs_pull) {
        rt.last_error = Some("previous push could not be verified; refresh the RAM-tune window before editing or activating".into());
        return;
    }

    let writes = !refresh && !matches!(op, RtOp::Register { .. });
    let initialized = lt
        .as_ref()
        .is_some_and(|l| l.state().contains(LiveTuneState::INITIALIZED));
    if refresh || !rt.supported || !initialized {
        if !pull_window(client, lt, names, rt, matches!(op, RtOp::Probe)) {
            return;
        }
    } else if writes && let Err(e) = check_window(client, lt.as_ref().unwrap()) {
        ramtune_invalidate(lt, names, rt, Some(e));
        return;
    }

    let l = lt.as_mut().unwrap();
    if writes && !l.can_write_current_layout() {
        rt.last_error = Some("RAM-tune layout is not verified; register definitions for all allocated tables and refresh before writing".into());
        ramtune_publish(l, names, rt);
        return;
    }
    let outcome = match op {
        RtOp::Init | RtOp::Probe => Ok(false),
        RtOp::Register {
            name,
            rom_addr,
            rom_bytes,
        } => {
            l.register_table(RamTable::new(rom_addr, rom_bytes));
            names.insert(rom_addr, name);
            Ok(false)
        }
        RtOp::Allocate { rom_addr, on } => allocate(client, l, rom_addr, on),
        RtOp::Activate { rom_addr, on } => activate(client, l, rom_addr, on),
        RtOp::EditCells { rom_addr, edit } => edit_cells(client, l, rom_addr, edit),
    };
    match outcome {
        Ok(written) => st.security_unlocked |= written,
        Err(msg) => {
            log::warn!("ramtune: {msg}");
            rt.last_error = Some(msg);
        }
    }
    ramtune_publish(l, names, rt);
}

/// Read the ECU's RAM-tune window: on first use, and for RamTuneInit and
/// RamTuneProbe. False when that failed, with the reason in `rt`.
fn pull_window(
    client: &mut SsmCan,
    lt: &mut Option<MerpModLiveTune>,
    names: &mut BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
    probing: bool,
) -> bool {
    let (start, end) = match ramtune_window(client) {
        Ok(window) => window,
        Err(e) => {
            // a probe asks whether the firmware is there: "no" is an answer
            let error = (!probing).then(|| format!("RAM-tune firmware profile: {e}"));
            ramtune_invalidate(lt, names, rt, error);
            rt.probed = true;
            return false;
        }
    };
    if lt
        .as_ref()
        .is_none_or(|l| (l.start_address(), l.end_address()) != (start, end))
    {
        *lt = Some(MerpModLiveTune::new(start, end));
        names.clear();
    }
    let l = lt.as_mut().unwrap();
    // A8 (read_addresses) — bench ECU 52125A5007 never answers A0
    let mut read = |addr: u32, len: usize| client.read_consecutive(addr, len);
    match l.pull_directory_first(&mut read) {
        Ok(()) => {
            rt.supported = true;
            rt.last_error = None;
            rt.pull_seq += 1;
            true
        }
        Err(e) => {
            rt.supported = false;
            rt.last_error = Some(format!("window pull: {e}"));
            log::warn!("RAM-tune window unavailable: {e}");
            ramtune_publish(l, names, rt);
            false
        }
    }
}

/// Check that the ECU still runs the profile `l` was read from. No command
/// runs concurrently on this worker, so this goes before the staged model is
/// touched, not after staging.
fn check_window(client: &mut SsmCan, l: &MerpModLiveTune) -> std::result::Result<(), String> {
    match ramtune_window(client) {
        Ok(window) if window == (l.start_address(), l.end_address()) => Ok(()),
        Ok(_) => Err("RAM-tune profile changed; refresh the window before writing".into()),
        Err(e) => Err(format!("RAM-tune firmware profile: {e}")),
    }
}

/// What an operation did: whether it wrote to the ECU, or why it failed.
type Outcome = std::result::Result<bool, String>;

fn not_registered(rom_addr: u32) -> String {
    format!("table 0x{rom_addr:X} is not registered")
}

/// Give a table a slot in the RAM window, or release it.
fn allocate(client: &mut SsmCan, l: &mut MerpModLiveTune, rom_addr: u32, on: bool) -> Outcome {
    let allocated = |l: &MerpModLiveTune| l.rom_addresses().contains(&rom_addr);
    if allocated(l) == on {
        // already there; staging is a toggle and would undo it
        return Ok(false);
    }
    let table = l.table(rom_addr).ok_or_else(|| not_registered(rom_addr))?;
    // livatune silently vetoes (un)allocation of active tables
    // (merpmod.py veto); surface the reason instead of a no-op
    if table.is_active() {
        return Err(format!(
            "table 0x{rom_addr:X} is running from RAM — stop it before releasing its slot"
        ));
    }
    l.stage_allocation(rom_addr)
        .map_err(|e| format!("stage allocation: {e}"))?;
    push(client, l)?;
    if allocated(l) != on {
        return Err(format!(
            "table 0x{rom_addr:X} does not fit in the remaining RAM-tune window"
        ));
    }
    Ok(true)
}

/// Make the ECU run a table from RAM, or from ROM again.
fn activate(client: &mut SsmCan, l: &mut MerpModLiveTune, rom_addr: u32, on: bool) -> Outcome {
    let allocated = l.rom_addresses().contains(&rom_addr);
    let table = l.table(rom_addr).ok_or_else(|| not_registered(rom_addr))?;
    if table.is_active() == on && (!on || allocated) {
        // already there; staging is a toggle and would undo it
        return Ok(false);
    }
    // stage_activation silently refuses unallocated tables: the
    // allocate step can never be skipped, and we say why
    if !allocated {
        return Err(format!(
            "table 0x{rom_addr:X} has no RAM slot yet — allocate it first"
        ));
    }
    l.stage_activation(rom_addr)
        .map_err(|e| format!("stage activation: {e}"))?;
    push(client, l)
}

/// Change cells in a table's RAM copy.
fn edit_cells(
    client: &mut SsmCan,
    l: &mut MerpModLiveTune,
    rom_addr: u32,
    edit: CellEdit,
) -> Outcome {
    // computed from the CURRENT staged copy (not a stale caller
    // snapshot): read-modify-write on the bus thread
    let mut bytes = l
        .table_bytes(rom_addr)
        .ok_or_else(|| not_registered(rom_addr))?
        .to_vec();
    let patches = edit(&bytes).map_err(|e| format!("edit cells: {e}"))?;
    for (off, patch) in patches {
        bytes
            .get_mut(off..off + patch.len())
            .ok_or("edit cells: a cell lies past the end of the RAM copy")?
            .copy_from_slice(&patch);
    }
    l.set_table_bytes(rom_addr, &bytes)
        .map_err(|e| format!("stage bytes: {e}"))?;
    push(client, l)
}

fn push(client: &mut SsmCan, l: &mut MerpModLiveTune) -> Outcome {
    ramtune_push(client, l)
        .map(|_| true)
        .map_err(|e| format!("push: {e}"))
}

/// Push staged RAM-table changes, with firmware-qualified A8 batching.
fn ramtune_push(client: &mut SsmCan, l: &mut MerpModLiveTune) -> Result<usize> {
    let cell = std::cell::RefCell::new(&mut *client);
    let mut write =
        |addr: u32, data: &[u8]| -> Result<()> { write_ram(&mut cell.borrow_mut(), addr, data) };
    // This is the original A2TBAM16 window. Newer builds use the per-write readback.
    // 64 saves an A8 on a 64-byte sparse edit without needing the full
    // 68-byte response capacity. Other firmware keeps per-write readback.
    let mut read = |addr: u32, len: usize| -> Result<Vec<u8>> {
        // verify-read also goes through A8: the bench ECU's app handler
        // never answers A0, and A8 covers the same contiguous bytes
        cell.borrow_mut().read_consecutive(addr, len)
    };
    l.hydrate_staged_tail(&mut read)?;
    if !l.pending_allocations().is_empty() {
        l.confirm_allocation_baseline(&mut read)?;
    }
    if (l.start_address(), l.end_address()) == (DEFAULT_START_ADDR, DEFAULT_END_ADDR) {
        return l.push_batched(
            64,
            &mut write,
            &mut |addresses| cell.borrow_mut().read_addresses_raw(addresses),
            &mut read,
        );
    }
    l.push(&mut write, &mut read)
}

/// Rebuild the published view from the engine + name map.
pub(super) fn ramtune_publish(
    l: &MerpModLiveTune,
    names: &BTreeMap<u32, String>,
    rt: &mut RamTuneSnapshot,
) {
    use std::collections::BTreeSet;
    rt.state_bits = l.state().0;
    rt.window_start = l.start_address();
    rt.window_end = l.end_address();
    rt.requires_refresh = l.needs_pull();
    rt.directory_valid = l.directory_valid();
    rt.remaining_bytes = if rt.directory_verified() {
        l.remaining_bytes()
    } else {
        None
    };
    let rom_addrs = l.rom_addresses();
    let ecu_ram_headers: BTreeMap<u32, u32> =
        rom_addrs.iter().copied().zip(l.ram_addresses()).collect();
    let allocated: BTreeSet<u32> = rom_addrs.into_iter().collect();
    let pend_alloc: BTreeSet<u32> = l
        .pending_allocations()
        .iter()
        .map(|t| t.rom_address())
        .collect();
    let pend_act: BTreeSet<u32> = l
        .pending_activations()
        .iter()
        .map(|t| t.rom_address())
        .collect();
    let mut addrs: Vec<u32> = names.keys().chain(allocated.iter()).copied().collect();
    addrs.sort_unstable();
    addrs.dedup();
    rt.tables = addrs
        .iter()
        .map(|a| {
            let t = l.table(*a);
            RamTableStatus {
                name: names.get(a).cloned().unwrap_or_else(|| format!("{a:#08X}")),
                rom_addr: *a,
                num_bytes: t.map(|t| t.num_bytes()).unwrap_or(0),
                ram_addr: ecu_ram_headers.get(a).copied(),
                allocated: allocated.contains(a),
                active: ecu_ram_headers
                    .get(a)
                    .is_some_and(|w| (w & ACTIVE_BIT) != 0),
                modified: t.map(|t| t.is_modified()).unwrap_or(false),
                pending_alloc: pend_alloc.contains(a),
                pending_activate: pend_act.contains(a),
                live: (rt.supported && !l.needs_pull())
                    .then(|| t.and_then(|t| t.live_bytes().map(|b| b.to_vec())))
                    .flatten(),
                staged: l.table_bytes(*a).map(|b| b.to_vec()),
            }
        })
        .collect();
}
