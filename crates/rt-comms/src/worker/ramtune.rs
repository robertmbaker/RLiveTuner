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
use super::link::{probe_merpmod, record_identity};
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
    },
    Activate {
        rom_addr: u32,
    },
    Update {
        rom_addr: u32,
        bytes: Vec<u8>,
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
        b"A2TBAM16" => (0x93F4C, 0xEFB00u32, (DEFAULT_START_ADDR, DEFAULT_END_ADDR)),
        b"A2UIAM16" => (0x8F6BC, 0xFF9E0u32, (0xFFB974, 0xFFBD00)),
        _ => {
            return Err(Error::Other(
                "unsupported MerpMod RAM-tune calibration ID".into(),
            ));
        }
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
    if bounds != expected {
        return Err(Error::Other(
            "running B7 RAM window does not match the reviewed profile".into(),
        ));
    }
    Ok(bounds)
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
    // the bus must be connected before touching the window
    if !st.connected {
        if matches!(op, RtOp::Probe) {
            return;
        }
        ramtune_invalidate(lt, names, rt, None);
        match client.ecu_init() {
            Ok(_) => {
                st.connected = true;
                st.connection_epoch += 1;
                record_identity(st, client);
                st.vehicle_info = client.vehicle_info();
                if st.ecu_id == "52125A5007" && !st.simulated_diagnostics {
                    let cal = client.read_consecutive(0x2000, 8).ok();
                    probe_merpmod(
                        client,
                        st,
                        cal.as_deref().and_then(|b| std::str::from_utf8(b).ok()),
                    );
                }
            }
            Err(e) => {
                rt.last_error = Some(format!("connect: {e}"));
                st.denso_backup = None;
                return;
            }
        }
    }
    rt.probed = true;
    rt.connection_epoch = st.connection_epoch;

    if !matches!(op, RtOp::Init | RtOp::Probe)
        && lt.as_ref().is_some_and(MerpModLiveTune::needs_pull)
    {
        rt.last_error = Some("previous push could not be verified; refresh the RAM-tune window before editing or activating".into());
        return;
    }

    // probe (first use) or refresh (RamTuneInit / RamTuneProbe) the ECU window
    let need_pull = !rt.supported
        || lt
            .as_ref()
            .is_none_or(|l| !l.state().contains(LiveTuneState::INITIALIZED))
        || matches!(op, RtOp::Init | RtOp::Probe);
    if need_pull {
        let (start, end) = match ramtune_window(client) {
            Ok(window) => window,
            Err(e) => {
                if matches!(op, RtOp::Probe) {
                    ramtune_invalidate(lt, names, rt, None);
                    rt.probed = true;
                    rt.connection_epoch = st.connection_epoch;
                } else {
                    ramtune_invalidate(
                        lt,
                        names,
                        rt,
                        Some(format!("RAM-tune firmware profile: {e}")),
                    );
                }
                return;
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
        let cell = std::cell::RefCell::new(&mut *client);
        let mut read = |addr: u32, len: usize| -> Result<Vec<u8>> {
            // A8 (read_addresses) — bench ECU 52125A5007 never answers A0
            cell.borrow_mut().read_consecutive(addr, len)
        };
        match l.pull_directory_first(&mut read) {
            Ok(()) => {
                rt.supported = true;
                rt.last_error = None;
                rt.pull_seq += 1;
            }
            Err(e) => {
                rt.supported = false;
                rt.last_error = Some(format!("window pull: {e}"));
                log::warn!("RAM-tune window unavailable: {e}");
                ramtune_publish(l, names, rt);
                return;
            }
        }
    } else if !matches!(op, RtOp::Register { .. }) {
        // No command runs concurrently on this worker. Verify the running
        // profile before touching the staged model, not after staging.
        let l = lt.as_ref().unwrap();
        let error = match ramtune_window(client) {
            Ok(window) if window == (l.start_address(), l.end_address()) => None,
            Ok(_) => Some("RAM-tune profile changed; refresh the window before writing".into()),
            Err(e) => Some(format!("RAM-tune firmware profile: {e}")),
        };
        if error.is_some() {
            ramtune_invalidate(lt, names, rt, error);
            return;
        }
    }

    let l = lt.as_mut().unwrap();
    if !matches!(op, RtOp::Init | RtOp::Probe | RtOp::Register { .. })
        && !l.can_write_current_layout()
    {
        rt.last_error = Some("RAM-tune layout is not verified; register definitions for all allocated tables and refresh before writing".into());
        ramtune_publish(l, names, rt);
        return;
    }
    match op {
        RtOp::Init | RtOp::Probe => {}
        RtOp::Register {
            name,
            rom_addr,
            rom_bytes,
        } => {
            l.register_table(RamTable::new(rom_addr, rom_bytes));
            names.insert(rom_addr, name);
        }
        RtOp::Allocate { rom_addr } => {
            // livatune silently vetoes (un)allocation of active tables
            // (merpmod.py veto); surface the reason instead of a no-op
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if l.table(rom_addr).map(|t| t.is_active()).unwrap_or(false) {
                rt.last_error = Some(format!(
                    "table 0x{rom_addr:X} is running from RAM — stop it before releasing its slot"
                ));
            } else if let Err(e) = l.stage_allocation(rom_addr) {
                rt.last_error = Some(format!("stage allocation: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::Activate { rom_addr } => {
            // stage_activation silently refuses unallocated tables: the
            // allocate step can never be skipped, and we say why
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if !l.rom_addresses().contains(&rom_addr) {
                rt.last_error = Some(format!(
                    "table 0x{rom_addr:X} has no RAM slot yet — allocate it first"
                ));
            } else if let Err(e) = l.stage_activation(rom_addr) {
                rt.last_error = Some(format!("stage activation: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::Update { rom_addr, bytes } => {
            if l.table(rom_addr).is_none() {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
            } else if let Err(e) = l.set_table_bytes(rom_addr, &bytes) {
                rt.last_error = Some(format!("stage bytes: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
        RtOp::EditCells { rom_addr, edit } => {
            // computed from the CURRENT staged copy (not a stale caller
            // snapshot): read-modify-write on the bus thread
            let Some(mut base) = l.table_bytes(rom_addr).map(|b| b.to_vec()) else {
                rt.last_error = Some(format!("table 0x{rom_addr:X} is not registered"));
                ramtune_publish(l, names, rt);
                return;
            };
            let edited = edit(&base).map(|patches| {
                for (off, bytes) in patches {
                    if off + bytes.len() <= base.len() {
                        base[off..off + bytes.len()].copy_from_slice(&bytes);
                    }
                }
            });
            if let Err(e) = edited {
                rt.last_error = Some(format!("edit cells: {e}"));
            } else if let Err(e) = l.set_table_bytes(rom_addr, &base) {
                rt.last_error = Some(format!("stage bytes: {e}"));
            } else if let Err(e) = ramtune_push(client, l) {
                rt.last_error = Some(format!("push: {e}"));
            } else {
                st.security_unlocked = true;
            }
        }
    }
    if let Some(msg) = rt.last_error.as_ref() {
        log::warn!("ramtune: {msg}");
    }
    ramtune_publish(l, names, rt);
}

/// Push staged RAM-table changes, with firmware-qualified A8 batching.
pub(super) fn ramtune_push(client: &mut SsmCan, l: &mut MerpModLiveTune) -> Result<usize> {
    let cell = std::cell::RefCell::new(&mut *client);
    let mut write =
        |addr: u32, data: &[u8]| -> Result<()> { write_ram(&mut cell.borrow_mut(), addr, data) };
    // The preceding profile check uniquely identifies this window as A2TBAM16.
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
