// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! MerpMod RAM live-tune engine — faithful port of PyRRhic
//! `pyrrhic/livetune/merpmod.py` (+ the write-sequencing state machine of
//! `pyrrhic/comms/protocol/ssm.py` `SSMTranslator`, lines 429-430 and
//! 562-619, and the ack/verify retry policy of `pyrrhic/comms/worker.py`
//! lines 504-563).
//!
//! The engine keeps the Python split between object state and
//! worker-driven I/O: [`MerpModLiveTune`] owns only the in-RAM model
//! (window bytes, staged model, table registry, staging sets) and never
//! touches a bus. All ECU access happens through caller-supplied
//! closures. [`MerpModLiveTune::pull`] and [`MerpModLiveTune::push`] are
//! thin drivers that mirror the translator `generate_* / validate_*`
//! loop plus worker retry; the caller may also drive the pure logic
//! directly via `stage_allocation` / `stage_activation` /
//! `get_modified_bytes` / `verify_write` exactly like the Python.
//!
//! # Public API
//!
//! - [`MerpModLiveTune::check_livetune_support`] — detect the RAM-tune
//!   window from `LoggerDef` parameters (merpmod.py:22-42)
//! - [`MerpModLiveTune::new`] — construct with `start_addr`/`end_addr`
//!   window parameters (defaults [`DEFAULT_START_ADDR`]..[`DEFAULT_END_ADDR`],
//!   E1969 layout)
//! - `initialize(raw)` — set/clear the ECU ground-truth image
//!   (base.py:39-52)
//! - `pull(read_block)` / `push(write_block, read_block)` — bus-driven
//!   helpers taking `FnMut` closures (`Phy` stays outside the engine;
//!   any transport can back them)
//! - `check_allocatable(table)` (merpmod.py:53-54)
//! - `register_table(table)` — analogue of the `Rom` object owning
//!   `RamTable`s (`get_ram_table_by_address`)
//! - `stage_allocation(rom_addr)` / `stage_activation(rom_addr)`
//!   (merpmod.py:124-172; both toggle their staging)
//! - `get_modified_bytes(force_deactivate)` (merpmod.py:174-205)
//! - `verify_write(bytes_map)` (merpmod.py:207-214)
//! - `write_chunks(modified)` — pure chunker mirroring
//!   `generate_livetune_write` contiguous-run grouping (<=246 B/write)
//! - properties: `start_address`, `end_address`, `total_size`,
//!   `rom_addresses`, `ram_addresses`, `num_tables`,
//!   `allocated_tables`, `active_tables`, `allocated_size`,
//!   `pending_allocations`, `pending_activations`, `pending_size`,
//!   `state`, `staged_bytes`, `ram_mirror_bytes`
//! - table editing: `table`, `table_bytes`, `set_cell`,
//!   `set_table_bytes`, `table_is_modified`
//! - header helpers: `decode_livetune_header`, `decode_rom_headers`,
//!   `decode_ram_headers`

use std::collections::{BTreeMap, BTreeSet};

use rt_core::error::{Error, Result};

/// State bits, mirroring `LiveTuneState(IntFlag)` in
/// `pyrrhic/livetune/base.py:18-22` (`auto()` => 1, 2, 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveTuneState(pub u32);

impl LiveTuneState {
    /// `LiveTuneState.UNINITIALIZED` (base.py:19)
    pub const UNINITIALIZED: LiveTuneState = LiveTuneState(0);
    /// `LiveTuneState.INITIALIZED` (base.py:20)
    pub const INITIALIZED: LiveTuneState = LiveTuneState(1);
    /// `LiveTuneState.WRITE_PENDING` (base.py:21)
    pub const WRITE_PENDING: LiveTuneState = LiveTuneState(2);
    /// `LiveTuneState.FINALIZE_WRITE` (base.py:22)
    pub const FINALIZE_WRITE: LiveTuneState = LiveTuneState(4);

    pub fn contains(self, other: LiveTuneState) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for LiveTuneState {
    type Output = LiveTuneState;
    fn bitor(self, rhs: Self) -> Self {
        LiveTuneState(self.0 | rhs.0)
    }
}

/// Top byte set on RAM-header words of *active* tables
/// (merpmod.py:107, 287, 346).
pub const ACTIVE_BIT: u32 = 0xFF00_0000;
/// 24-bit address mask used for window addressing
/// (merpmod.py:107, 201, 209; ssm.py:566-567).
pub const ADDR_MASK: u32 = 0x00FF_FFFF;

/// E1969 `MerpMod RAM Tune Max Tables` window start (default
/// `start_addr` parameter; cf. can_livetune_smoketest.py:45).
pub const DEFAULT_START_ADDR: u32 = 0xFFB1_24;
/// E1969 `MerpMod RAM Tune End` window end (default `end_addr`
/// parameter; exclusive bound, matching `range(start, end)` in
/// ssm.py:569 and `ram_size = end - start` in merpmod.py:45).
pub const DEFAULT_END_ADDR: u32 = 0xFFBF_90;

/// Max bytes per ramtune (B7) write chunk. PyRRhic's 0xF6=246
/// (`SSMTranslator._max_write_payload`, ssm.py:430) was for the B0
/// UART-kernel era; on bench A2TB000N over CAN-SSM the ECU SSM message
/// buffer is 0x44 (68 B — same cap that auto-shrinks A8 responses), and
/// oversized write requests are DROPPED SILENTLY at the transport (no
/// NAK, no dispatch: bench 2026-11-13 B7 timeouts at 246 B chunks).
/// Keep svc+addr3+cnt+data (+CAN-SSM header) under 68: 56 B payload.
pub const MAX_WRITE_PAYLOAD: usize = 0x38;
/// Legacy upper bound for general SSM reads (`SSMTranslator._max_read_payload`, 0x52).
pub const MAX_READ_PAYLOAD: usize = 0x52;
/// Max A8 addresses per full RAM-window pull. The 82-address legacy
/// request can time out without a short response on CAN/OpenPort.
const RAM_WINDOW_READ_PAYLOAD: usize = 56;
/// Verify retry budget before giving up a chunk — `CommsWorker`
/// `_write_attempts > 3` (worker.py:549).
pub const MAX_WRITE_ATTEMPTS: u32 = 3;

/// A `LoggerDef` parameter, the subset `check_livetune_support` uses
/// (`Name`, `Valid`, `Addresses[0]` — merpmod.py:27-40).
#[derive(Debug, Clone, PartialEq)]
pub struct LoggerParamDef {
    pub name: String,
    pub valid: bool,
    pub addresses: Vec<u32>,
}

/// A RAM-tunable table — port of `RamTable` (structures.py:629-761).
///
/// Deviation from Python: the Python `RamTable.Bytes` is a
/// `memoryview` aliasing the `LiveTuneData._bytes` staging buffer. Rust
/// keeps an owned copy (`live_bytes`) and the engine mirrors every edit
/// into the staging buffer (`set_cell` / `set_table_bytes`), preserving
/// the aliasing semantics (edits show up in `get_modified_bytes`
/// diffs; `refresh_bytes` re-snapshots `orig_bytes`).
#[derive(Debug, Clone, PartialEq)]
pub struct RamTable {
    rom_address: u32,
    rom_bytes: Vec<u8>,
    /// Mutable live data when allocated/frozen, `None` when never
    /// initialized (`_bytes is None`).
    live_bytes: Option<Vec<u8>>,
    /// Snapshot taken at the last `initialize_bytes` — `IsModified`
    /// compares against this (structures.py:696-711, 756-757).
    orig_bytes: Option<Vec<u8>>,
    /// Full RAM-header word incl. the `0xFF000000` active bit, or
    /// `None` when unallocated (structures.py:741-746, merpmod.py:108,
    /// 144, 150).
    ram_address: Option<u32>,
    /// Offset of this table's data inside the engine staging buffer;
    /// porting bookkeeping only (Python derives it from the memoryview).
    data_off: Option<usize>,
    /// `activate()` flag (structures.py:713-714, 759-761).
    active: bool,
}

impl RamTable {
    /// `rom_bytes` is the ROM image data (`rom_table.Bytes`); its length
    /// is `NumBytes` (structures.py:698 uses the definition length).
    pub fn new(rom_address: u32, rom_bytes: Vec<u8>) -> Self {
        Self {
            rom_address,
            rom_bytes,
            live_bytes: None,
            orig_bytes: None,
            ram_address: None,
            data_off: None,
            active: false,
        }
    }

    pub fn rom_address(&self) -> u32 {
        self.rom_address
    }

    /// `RamTable.NumBytes` — table data length (fixed by the ROM
    /// definition; structures.py:698).
    pub fn num_bytes(&self) -> usize {
        self.rom_bytes.len()
    }

    /// `RamTable.Bytes` getter (structures.py:729-734): live bytes when
    /// initialized, ROM image otherwise.
    pub fn bytes(&self) -> &[u8] {
        self.live_bytes.as_deref().unwrap_or(&self.rom_bytes)
    }

    /// `RamTable.RamAddress` (full header word incl. active bit).
    pub fn ram_address(&self) -> Option<u32> {
        self.ram_address
    }

    /// `RamTable.Active` (structures.py:759-761).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// `RamTable.IsModified` (structures.py:756-757, comparing the raw
    /// `_orig_bytes` / `_bytes` attributes, both `None` while never
    /// initialized).
    pub fn is_modified(&self) -> bool {
        self.orig_bytes != self.live_bytes
    }

    /// The ECU-ground-truth copy ONLY (`None` until the table has been
    /// initialized/pulled) — unlike `bytes()`, never falls back to the
    /// ROM image. Feeds commit_live_tune_to_rom.
    pub fn live_bytes(&self) -> Option<&[u8]> {
        self.live_bytes.as_deref()
    }
}

/// Decode the 8-byte MerpMod RAM-tune header:
/// `[0:4]` = byte offset of the last table (`(num-1)*4`, merpmod.py:87-88),
/// `[4:8]` = number of allocated tables (merpmod.py:89).
pub fn decode_livetune_header(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 8 {
        return None;
    }
    Some((be_u32(buf, 0), be_u32(buf, 4)))
}

/// ROM header array at `[8 .. 8+4*num]` (merpmod.py:92-95).
pub fn decode_rom_headers(buf: &[u8]) -> Vec<u32> {
    let (_, num) = decode_livetune_header(buf).unwrap_or((0, 0));
    (0..(num as usize).min(buf.len().saturating_sub(8) / 4))
        .filter_map(|i| {
            let off = 8 + 4 * i;
            (off + 4 <= buf.len()).then(|| be_u32(buf, off))
        })
        .collect()
}

/// RAM header array at `[8+4*num .. 8+8*num]` (merpmod.py:98, 254-257).
pub fn decode_ram_headers(buf: &[u8]) -> Vec<u32> {
    let (_, num) = decode_livetune_header(buf).unwrap_or((0, 0));
    let n = num as usize;
    if n > buf.len().saturating_sub(8) / 8 {
        return Vec::new();
    }
    (0..n)
        .filter_map(|i| {
            let off = 8 + 4 * n + 4 * i;
            (off + 4 <= buf.len()).then(|| be_u32(buf, off))
        })
        .collect()
}

fn be_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Group a `get_modified_bytes` map into per-B0-write chunks: maximal
/// ascending-contiguous runs capped at [`MAX_WRITE_PAYLOAD`] (246)
/// bytes — mirrors the `groupby(enumerate(addrs), idx - addr)` +
/// `[:self._max_write_payload]` selection in ssm.py:594-601, applied
/// to every run (the Python loop reaches later runs after earlier ones
/// are verified away, with the same result).
pub fn write_chunks(modified: &BTreeMap<u32, u8>) -> Vec<(u32, Vec<u8>)> {
    let mut chunks: Vec<(u32, Vec<u8>)> = Vec::new();
    for (&addr, &b) in modified {
        match chunks.last_mut() {
            Some((base, data))
                if data.len() < MAX_WRITE_PAYLOAD && addr == *base + data.len() as u32 =>
            {
                data.push(b);
            }
            _ => chunks.push((addr, vec![b])),
        }
    }
    chunks
}

/// MerpMod RAM live-tune model — port of `MerpModLiveTune`
/// (merpmod.py:20-413).
#[derive(Debug, Clone)]
pub struct MerpModLiveTune {
    /// All known RAM tables keyed by ROM address — the analogue of the
    /// `Rom` object behind `get_ram_table_by_address` (merpmod.py:275).
    tables: BTreeMap<u32, RamTable>,
    start_addr: u32,
    end_addr: u32,
    ram_size: usize,
    /// Verified prefix of the window. Addresses past its length are unknown,
    /// not zero; an allocation must read them before diffing a larger image.
    ram_bytes: Option<Vec<u8>>,
    /// Staged model (`_bytes`, base.py:29).
    bytes: Option<Vec<u8>>,
    /// merpmod.py:49 `_temp_allocations` (set of staged (un)allocations).
    temp_allocations: BTreeSet<u32>,
    /// merpmod.py:50 `_temp_activations`.
    temp_activations: BTreeSet<u32>,
    // A failed transaction may have changed RAM without updating our mirror.
    needs_pull: bool,
}

impl MerpModLiveTune {
    /// Detect live-tune support from LoggerDef parameters
    /// (merpmod.py:22-42): finds `MerpMod RAM Tune Max Tables` and
    /// `MerpMod RAM Tune End`, and when both are valid returns the
    /// window bounds OR-ed with `0xFF000000`.
    pub fn check_livetune_support(params: &[LoggerParamDef]) -> Option<(u32, u32)> {
        let find = |name: &str| params.iter().find(|p| p.name == name);
        let begin = find("MerpMod RAM Tune Max Tables")?;
        let end = find("MerpMod RAM Tune End")?;
        if begin.valid && end.valid {
            let b = *begin.addresses.first()?;
            let e = *end.addresses.first()?;
            Some((ACTIVE_BIT | b, ACTIVE_BIT | e))
        } else {
            None
        }
    }

    /// merpmod.py:44-51: window parameters default to the E1969 layout
    /// ([`DEFAULT_START_ADDR`]..[`DEFAULT_END_ADDR`]). Fresh instances
    /// are uninitialized (`initialize()` with no bytes, merpmod.py:51).
    pub fn new(start_addr: u32, end_addr: u32) -> Self {
        let ram_size = (end_addr - start_addr) as usize; // merpmod.py:45
        Self {
            tables: BTreeMap::new(),
            start_addr,
            end_addr,
            ram_size,
            ram_bytes: None,
            bytes: None,
            temp_allocations: BTreeSet::new(),
            temp_activations: BTreeSet::new(),
            needs_pull: false,
        }
    }

    /// Register/replace a table — the analogue of the `Rom` owning
    /// `RamTable`s. Python passes table *objects* to
    /// `stage_allocation`; here they must be registered first, and
    /// staging/editing is by ROM address (documented deviation).
    pub fn register_table(&mut self, table: RamTable) {
        let already_allocated = self.rom_addresses().contains(&table.rom_address);
        self.tables.insert(table.rom_address, table);
        if already_allocated && !self.state().contains(LiveTuneState::WRITE_PENDING) {
            self.adopt_pulled_window();
        }
    }

    pub fn start_address(&self) -> u32 {
        self.start_addr
    }

    pub fn end_address(&self) -> u32 {
        self.end_addr
    }

    /// `LiveTuneData.TotalSize` (base.py:62-64).
    pub fn total_size(&self) -> usize {
        self.ram_size
    }

    pub(crate) fn needs_pull(&self) -> bool {
        self.needs_pull
    }

    /// `LiveTuneData.initialize` (base.py:39-52): `Some(raw)` sets the
    /// ECU ground truth and copies it into the staged model; `None`
    /// un-initializes.
    pub fn initialize(&mut self, raw: Option<Vec<u8>>) {
        match raw {
            Some(b) => {
                self.ram_bytes = Some(b.clone());
                self.bytes = Some(b);
                self.adopt_pulled_window();
            }
            None => {
                self.ram_bytes = None;
                self.bytes = None;
            }
        }
    }

    /// Re-attach registered tables to the homes the ECU actually gave
    /// them in a freshly pulled window: data regions follow the header
    /// arrays in order (data starts at 8+8*num), region length comes
    /// from the registered table. Tables the ECU allocated that we have
    /// not registered cannot be sized, so association stops there —
    /// callers surface their ROM addresses via `rom_addresses()`.
    fn adopt_pulled_window(&mut self) {
        let buf = match self.bytes.clone() {
            Some(b) => b,
            None => return,
        };
        if !self
            .canonical_used_end(&buf)
            .is_some_and(|end| end <= buf.len())
        {
            return; // raw diagnostic bytes are not validated table data
        }
        let n = match decode_livetune_header(&buf) {
            Some((_, num)) => num as usize,
            None => return,
        };
        if n == 0 {
            return;
        }
        let roms = decode_rom_headers(&buf);
        let rams = decode_ram_headers(&buf);
        if roms.len() != n || rams.len() != n {
            return;
        }
        let mut off = 8 + 8 * n;
        for i in 0..n {
            let rom = roms[i];
            let len = match self.tables.get(&rom) {
                Some(t) => t.num_bytes(),
                None => return,
            };
            if off + len > buf.len()
                || rams[i] & ADDR_MASK != (self.start_addr & ADDR_MASK) + off as u32
                || !matches!(rams[i] >> 24, 0 | 0xff)
            {
                return;
            }
            if let Some(t) = self.tables.get_mut(&rom) {
                t.ram_address = Some(rams[i]);
                t.data_off = Some(off);
                t.active = (rams[i] & ACTIVE_BIT) != 0;
                let live = buf[off..off + len].to_vec();
                t.live_bytes = Some(live.clone());
                t.orig_bytes = Some(live);
            }
            off += len;
        }
    }

    /// `check_allocatable` (merpmod.py:53-54).
    pub fn check_allocatable(&self, table: &RamTable) -> bool {
        self.pending_size() + table.num_bytes() + 8 <= self.ram_size
    }

    /// `LiveTuneState` snapshot (merpmod.py:379-413).
    pub fn state(&self) -> LiveTuneState {
        let mut state = LiveTuneState::UNINITIALIZED;
        if self.ram_bytes.is_some() {
            state = state | LiveTuneState::INITIALIZED;
        }
        let (ram, cur) = match (&self.ram_bytes, &self.bytes) {
            (Some(r), Some(c)) => (r.clone(), c.clone()),
            _ => return state,
        };
        if ram != cur {
            state = state | LiveTuneState::WRITE_PENDING;

            // merpmod.py:389-411: if the only difference between the
            // ECU image and the staged model is table activations,
            // flag FINALIZE_WRITE (the last pass re-activates tables).
            let num = be_u32(&cur, 4) as usize;
            let start = 8 + num * 4;
            let end = start + num * 4;
            if end <= ram.len() && end <= cur.len() {
                let mod_addrs: Vec<u32> = (0..num)
                    .map(|i| ADDR_MASK & be_u32(&cur, start + 4 * i))
                    .collect();
                let mod_activations: Vec<bool> = (0..num)
                    .map(|i| ACTIVE_BIT & be_u32(&cur, start + 4 * i) != 0)
                    .collect();
                let ram_addrs: Vec<u32> = (0..num)
                    .map(|i| ADDR_MASK & be_u32(&ram, start + 4 * i))
                    .collect();
                let ram_activations: Vec<bool> = (0..num)
                    .map(|i| ACTIVE_BIT & be_u32(&ram, start + 4 * i) != 0)
                    .collect();

                if mod_addrs == ram_addrs
                    && ram[..start] == cur[..start]
                    && ram[end..] == cur[end..]
                    && mod_activations != ram_activations
                {
                    state = state | LiveTuneState::FINALIZE_WRITE;
                }
            }
        }
        state
    }

    /// `MerpModLiveTune._refresh_bytes` (merpmod.py:56-122).
    fn refresh_bytes(&mut self) {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return;
        }

        // merpmod.py:62-80: current allocations minus pending toggles,
        // plus pending additions, sorted by ROM address.
        let current: BTreeSet<u32> = self.rom_addresses().into_iter().collect();
        let mut allocations: BTreeSet<u32> = current
            .iter()
            .cloned()
            .filter(|k| !self.temp_allocations.contains(k))
            .collect();
        allocations.extend(
            self.temp_allocations
                .iter()
                .cloned()
                .filter(|k| !current.contains(k)),
        );

        // gather table data (ROM image when never initialized,
        // merpmod.py:103 via the Bytes property)
        struct Item {
            rom: u32,
            data: Vec<u8>,
            active: bool,
        }
        let items: Vec<Item> = allocations
            .iter()
            .filter_map(|k| self.tables.get(k))
            .map(|t| Item {
                rom: t.rom_address,
                data: t.bytes().to_vec(),
                active: t.active,
            })
            .collect();

        // merpmod.py:83-89: header
        let num_tables = items.len();
        let offs: u32 = if num_tables > 0 {
            ((num_tables - 1) * 4) as u32
        } else {
            0
        };

        let data_total: usize = items.iter().map(|i| i.data.len()).sum();
        let need = 8 + 8 * num_tables + data_total;
        // Keep the same known extent unless the staged allocation grows.
        // A growing tail is desired data, not a verified ECU baseline.
        let size = self.ram_bytes.as_ref().unwrap().len().max(need);
        let mut new_bytes = vec![0u8; size];
        let ram = self.ram_bytes.as_ref().unwrap();
        if let Some(old_end) = self.canonical_used_end(ram) {
            let free_start = old_end.max(need);
            if free_start < ram.len() {
                new_bytes[free_start..ram.len()].copy_from_slice(&ram[free_start..]);
            }
        }
        new_bytes[0..4].copy_from_slice(&offs.to_be_bytes());
        new_bytes[4..8].copy_from_slice(&(num_tables as u32).to_be_bytes());

        // merpmod.py:91-95: ROM header array
        for (i, item) in items.iter().enumerate() {
            let off = 8 + 4 * i;
            new_bytes[off..off + 4].copy_from_slice(&item.rom.to_be_bytes());
        }

        // merpmod.py:97-120: RAM header array + concatenated table data
        let mut ram_addrs = Vec::with_capacity(num_tables);
        let mut data_offs = Vec::with_capacity(num_tables);
        let mut data_ptr = 8 + 8 * num_tables;
        for (i, item) in items.iter().enumerate() {
            // merpmod.py:98: RAM headers start at `end` = 8 + 4*num_tables
            let header_ptr = 8 + 4 * num_tables + 4 * i;
            let raw = self.start_addr.wrapping_add(data_ptr as u32);
            // merpmod.py:107: 0xFF000000 | addr when active,
            // 0x00FFFFFF & addr when not
            let addr = if item.active {
                ACTIVE_BIT | raw
            } else {
                ADDR_MASK & raw
            };
            new_bytes[header_ptr..header_ptr + 4].copy_from_slice(&addr.to_be_bytes());
            new_bytes[data_ptr..data_ptr + item.data.len()].copy_from_slice(&item.data);
            ram_addrs.push(addr);
            data_offs.push(data_ptr);
            data_ptr += item.data.len();
        }

        // merpmod.py:108 + 115-117: point each table at its new home
        // and re-snapshot orig/live bytes.
        for (i, item) in items.iter().enumerate() {
            if let Some(t) = self.tables.get_mut(&item.rom) {
                t.ram_address = Some(ram_addrs[i]);
                t.data_off = Some(data_offs[i]);
                t.live_bytes = Some(item.data.clone());
                t.orig_bytes = Some(item.data.clone());
            }
        }

        self.bytes = Some(new_bytes);
    }

    /// `stage_allocation` (merpmod.py:124-153) — toggles staging of an
    /// (un)allocation for the registered table at `rom_address`.
    pub fn stage_allocation(&mut self, rom_address: u32) -> Result<()> {
        let table = self
            .tables
            .get(&rom_address)
            .ok_or_else(|| Error::Config(format!("unknown RAM table at {rom_address:#08x}")))?;
        let can_allocate = self.check_allocatable(table);
        let pending = self.temp_allocations.contains(&rom_address);
        let allocated = self.rom_addresses().contains(&rom_address);
        let table_active = table.active;

        // merpmod.py:130-132: veto (un)allocation of active or
        // pending-activation tables.
        if table_active || self.temp_activations.contains(&rom_address) {
            return Ok(());
        }

        if !pending {
            // merpmod.py:134-146
            if (!allocated && can_allocate) || allocated {
                self.temp_allocations.insert(rom_address);
                if allocated {
                    // mark for un-allocation: clear the RAM address and
                    // freeze any modified data (merpmod.py:141-146)
                    if let Some(t) = self.tables.get_mut(&rom_address) {
                        let frozen = t.bytes().to_vec();
                        t.live_bytes = Some(frozen.clone());
                        t.orig_bytes = Some(frozen);
                        t.ram_address = None;
                        t.data_off = None;
                    }
                }
            }
        } else {
            // merpmod.py:148-151: un-stage; RAM address gets re-set by
            // the refresh since the table stays allocated.
            if let Some(t) = self.tables.get_mut(&rom_address) {
                t.ram_address = None;
            }
            self.temp_allocations.remove(&rom_address);
        }

        self.refresh_bytes();
        Ok(())
    }

    /// `stage_activation` (merpmod.py:155-172) — toggles staged
    /// activation of an allocated, non-pending-unalloc table.
    pub fn stage_activation(&mut self, rom_address: u32) -> Result<()> {
        let allocated = self.rom_addresses().contains(&rom_address);
        // merpmod.py:161-163: veto activation of unallocated tables or
        // tables pending un-allocation (silent no-op in Python).
        if !allocated || self.temp_allocations.contains(&rom_address) {
            return Ok(());
        }

        let table = self
            .tables
            .get_mut(&rom_address)
            .ok_or_else(|| Error::Config(format!("unknown RAM table at {rom_address:#08x}")))?;
        if !table.active {
            self.temp_activations.insert(rom_address);
            table.active = true; // table.activate(True), merpmod.py:167
        } else {
            self.temp_activations.remove(&rom_address);
            table.active = false; // table.activate(False), merpmod.py:170
        }

        self.refresh_bytes();
        Ok(())
    }

    /// `get_modified_bytes` (merpmod.py:174-205): diff of the staged
    /// model against the ECU image, keyed by 24-bit ECU address.
    /// `force_deactivate` zeroes the MSB (active bit) of every staged
    /// RAM-header word in the *diff copy*, so tables never get pulled
    /// from RAM mid-write (merpmod.py:187-197).
    pub fn get_modified_bytes(&self, force_deactivate: bool) -> BTreeMap<u32, u8> {
        let mut out = BTreeMap::new();
        let (ram, cur) = match (&self.ram_bytes, &self.bytes) {
            (Some(r), Some(c)) => (r.clone(), c.clone()),
            _ => return out, // both None -> equal -> {} (merpmod.py:182-183)
        };
        if ram == cur {
            return out;
        }

        let mut mod_bytes = cur;
        if force_deactivate {
            let num = be_u32(&mod_bytes, 4) as usize;
            if num > 0 && 8 + 8 * num <= mod_bytes.len() {
                let start = 8 + num * 4;
                for i in 0..num {
                    mod_bytes[start + i * 4] = 0; // merpmod.py:194-196
                }
            }
        }

        for (idx, (orig, cur_b)) in ram.iter().zip(mod_bytes.iter()).enumerate() {
            if orig != cur_b {
                let addr = ADDR_MASK & (self.start_addr + idx as u32); // merpmod.py:201
                out.insert(addr, *cur_b);
            }
        }
        out
    }

    /// `verify_write` (merpmod.py:207-214): apply verified bytes to the
    /// ECU image; when no write remains pending, commit the staged
    /// allocations and rebuild.
    pub fn verify_write(&mut self, bytes_map: &BTreeMap<u32, u8>) {
        if let Some(ram) = self.ram_bytes.as_mut() {
            let base = ADDR_MASK & self.start_addr; // merpmod.py:209
            for (&addr, &b) in bytes_map {
                let offs = (addr - base) as usize;
                if offs < ram.len() {
                    ram[offs] = b;
                }
            }
        }
        if !self.state().contains(LiveTuneState::WRITE_PENDING) {
            // merpmod.py:212-214
            self.temp_allocations.clear();
            self.refresh_bytes();
        }
    }

    /// `MerpModLiveTune.RomAddresses` (merpmod.py:226-243) — ROM
    /// headers of the tables currently allocated on the ECU.
    pub fn rom_addresses(&self) -> Vec<u32> {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return Vec::new();
        }
        decode_rom_headers(self.ram_bytes.as_ref().unwrap())
    }

    /// `MerpModLiveTune.RamAddresses` (merpmod.py:244-260) — RAM
    /// headers (incl. the `0xFF000000` active bit) of the tables
    /// currently allocated on the ECU.
    pub fn ram_addresses(&self) -> Vec<u32> {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return Vec::new();
        }
        decode_ram_headers(self.ram_bytes.as_ref().unwrap())
    }

    /// `MerpModLiveTune.NumTables` (merpmod.py:262-269).
    pub fn num_tables(&self) -> Option<u32> {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return None;
        }
        Some(be_u32(self.ram_bytes.as_ref().unwrap(), 4))
    }

    /// `AllocatedTables` (merpmod.py:271-279) — registered tables for
    /// each ECU ROM header (unknown headers are skipped instead of
    /// raising `KeyError`, documented deviation).
    pub fn allocated_tables(&self) -> Vec<&RamTable> {
        self.rom_addresses()
            .iter()
            .filter_map(|a| self.tables.get(&a))
            .collect()
    }

    /// `ActiveTables` (merpmod.py:281-290) — allocated tables whose ECU
    /// RAM header carries the `0xFF000000` bit.
    pub fn active_tables(&self) -> Vec<&RamTable> {
        self.rom_addresses()
            .into_iter()
            .zip(self.ram_addresses())
            .filter(|(_, ram)| ACTIVE_BIT & ram != 0)
            .filter_map(|(rom, _)| self.tables.get(&rom))
            .collect()
    }

    /// `AllocatedSize` (merpmod.py:292-305): 8 (offset + num tables,
    /// 2 unsigned longs) + 8*tables (headers) + sum(table NumBytes).
    pub fn allocated_size(&self) -> Option<usize> {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return None;
        }
        let tables = self.allocated_tables();
        let table_size: usize = tables.iter().map(|t| t.num_bytes()).sum();
        Some(8 + 8 * tables.len() + table_size)
    }

    /// `PendingAllocations` (merpmod.py:308-326) — tables added/removed
    /// by the staged model vs the ECU, keyed (sorted) by ROM address.
    pub fn pending_allocations(&self) -> Vec<&RamTable> {
        self.pending_allocation_addrs()
            .into_iter()
            .filter_map(|a| self.tables.get(&a))
            .collect()
    }

    fn pending_allocation_addrs(&self) -> Vec<u32> {
        if !self.state().contains(LiveTuneState::WRITE_PENDING) {
            return Vec::new();
        }
        let cur: BTreeSet<u32> = self.rom_addresses().into_iter().collect();
        let staged = self.bytes.as_ref().unwrap();
        let staged_headers: BTreeSet<u32> = decode_rom_headers(staged).into_iter().collect();
        let add: BTreeSet<u32> = staged_headers.difference(&cur).cloned().collect();
        let remove: BTreeSet<u32> = cur.difference(&staged_headers).cloned().collect();
        add.union(&remove).cloned().collect() // sorted (merpmod.py:324)
    }

    /// `PendingActivations` (merpmod.py:328-353) — tables whose staged
    /// active state differs from the ECU.
    pub fn pending_activations(&self) -> Vec<&RamTable> {
        if !self.state().contains(LiveTuneState::WRITE_PENDING) {
            return Vec::new();
        }
        let current_activations: BTreeSet<u32> = self
            .rom_addresses()
            .into_iter()
            .zip(self.ram_addresses())
            .filter(|(_, ram)| ACTIVE_BIT & ram != 0)
            .map(|(rom, _)| rom)
            .collect();

        let staged = self.bytes.as_ref().unwrap();
        let staged_rom = decode_rom_headers(staged);
        let staged_ram = decode_ram_headers(staged);
        let pending_activations: BTreeSet<u32> = staged_rom
            .iter()
            .zip(staged_ram.iter())
            .filter(|(_, ram)| ACTIVE_BIT & **ram != 0)
            .map(|(rom, _)| *rom)
            .collect();

        let add: BTreeSet<u32> = pending_activations
            .difference(&current_activations)
            .cloned()
            .collect();
        let remove: BTreeSet<u32> = current_activations
            .difference(&pending_activations)
            .cloned()
            .collect();
        add.union(&remove)
            .cloned()
            .into_iter()
            .filter_map(|k| self.tables.get(&k))
            .collect()
    }

    /// `PendingSize` (merpmod.py:355-377): projected model size after
    /// the staged allocations commit.
    pub fn pending_size(&self) -> usize {
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return 0;
        }
        let allocated = self.allocated_size().unwrap_or(0) as i64;
        let mut header_offs: i64 = 0;
        let mut table_offs: i64 = 0;
        for k in self.pending_allocation_addrs() {
            if let Some(t) = self.tables.get(&k) {
                // merpmod.py:358-372: +8 / +NumBytes when the table
                // will be allocated (RamAddress set post-staging),
                // -8 / -NumBytes when it is being removed.
                if t.ram_address.is_some() {
                    header_offs += 8;
                    table_offs += t.num_bytes() as i64;
                } else {
                    header_offs -= 8;
                    table_offs -= t.num_bytes() as i64;
                }
            }
        }
        (allocated + header_offs + table_offs).max(0) as usize
    }

    /// The staged model buffer (`_bytes`), for drivers/tests.
    pub fn staged_bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    /// The ECU mirror image (`_ram_bytes`), for drivers/tests.
    pub fn ram_mirror_bytes(&self) -> Option<&[u8]> {
        self.ram_bytes.as_deref()
    }

    pub fn table(&self, rom_address: u32) -> Option<&RamTable> {
        self.tables.get(&rom_address)
    }

    /// `RamTable.Bytes` (structures.py:729-734).
    pub fn table_bytes(&self, rom_address: u32) -> Option<&[u8]> {
        self.tables.get(&rom_address).map(|t| t.bytes())
    }

    /// `ram_table.Bytes[index] = value` (cf. can_ramtune_apptest.py:132).
    /// Edits the table copy and, when allocated, mirrors the write into
    /// the staged buffer — the aliasing Python gets for free.
    pub fn set_cell(&mut self, rom_address: u32, index: usize, value: u8) -> Result<()> {
        let data_off = {
            let t = self
                .tables
                .get_mut(&rom_address)
                .ok_or_else(|| Error::Config(format!("unknown RAM table at {rom_address:#08x}")))?;
            if index >= t.num_bytes() {
                return Err(Error::Parse(format!(
                    "cell index {index} out of range for {}-byte table",
                    t.num_bytes()
                )));
            }
            if t.live_bytes.is_none() {
                let cur = t.bytes().to_vec();
                t.live_bytes = Some(cur.clone());
                t.orig_bytes = Some(cur);
            }
            t.live_bytes.as_mut().unwrap()[index] = value;
            t.data_off
        };
        if let Some(off) = data_off {
            if let Some(buf) = self.bytes.as_mut() {
                let pos = off + index;
                if pos < buf.len() {
                    buf[pos] = value;
                }
            }
        }
        Ok(())
    }

    /// Bulk variant of `set_cell` (e.g. "populate from ROM",
    /// structures.py:720-727). Length must equal `NumBytes`
    /// (structures.py:698-704 raises on mismatch).
    pub fn set_table_bytes(&mut self, rom_address: u32, data: &[u8]) -> Result<()> {
        let data_off = {
            let t = self
                .tables
                .get_mut(&rom_address)
                .ok_or_else(|| Error::Config(format!("unknown RAM table at {rom_address:#08x}")))?;
            if data.len() != t.num_bytes() {
                return Err(Error::Parse(format!(
                    "data length {} invalid, expecting length {}",
                    data.len(),
                    t.num_bytes()
                )));
            }
            t.live_bytes = Some(data.to_vec());
            if t.orig_bytes.is_none() {
                t.orig_bytes = Some(t.rom_bytes.clone());
            }
            t.data_off
        };
        if let Some(off) = data_off {
            if let Some(buf) = self.bytes.as_mut() {
                if off + data.len() <= buf.len() {
                    buf[off..off + data.len()].copy_from_slice(data);
                }
            }
        }
        Ok(())
    }

    /// `ram_table.IsModified` (structures.py:756-757).
    pub fn table_is_modified(&self, rom_address: u32) -> bool {
        self.tables
            .get(&rom_address)
            .is_some_and(|t| t.is_modified())
    }

    /// Read the full RAM window from the ECU and initialize the model —
    /// mirrors the `generate_livetune_query` / `extract_livetune_state`
    /// loop (ssm.py:562-575, 620-632): contiguous reads of at most
    /// [`RAM_WINDOW_READ_PAYLOAD`] bytes over `range(start, end)`.
    ///
    /// `read_block(addr, len)` receives the 24-bit ECU address.
    pub fn pull<R>(&mut self, read_block: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        let mut data = Vec::with_capacity(self.ram_size);
        self.read_window_to(&mut data, self.ram_size, read_block)?;
        self.confirm_directory(&data, read_block)?;
        self.accept_pull(data)
    }

    /// Pull only the registry and the contiguous, validated allocation prefix.
    /// A recovery pull or a layout we cannot size gets the entire window.
    pub(crate) fn pull_directory_first<R>(&mut self, read: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        if self.needs_pull {
            return self.pull(read);
        }
        let mut data = Vec::new();
        self.read_window_to(&mut data, 8, read)?;
        if let Some(directory_end) = self.directory_end(&data) {
            self.read_window_to(&mut data, directory_end, read)?;
        }
        // Never extend a speculative directory capture as if it were a
        // coherent full image. Restart and validate the full capture.
        let Some(end) = self.canonical_used_end(&data) else {
            return self.pull(read);
        };
        self.read_window_to(&mut data, end, read)?;
        if end > 8 {
            self.confirm_directory(&data, read)?;
        }
        self.accept_pull(data)
    }

    fn confirm_directory<R>(&self, data: &[u8], read: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        let len = self
            .directory_end(data)
            .filter(|&len| len <= data.len())
            .ok_or_else(|| Error::BadResponse("invalid RAM-tune directory".into()))?;
        let mut confirmed = Vec::new();
        self.read_window_to(&mut confirmed, len, read)?;
        if confirmed != data[..len] {
            return Err(Error::BadResponse(
                "RAM-tune directory changed during read".into(),
            ));
        }
        Ok(())
    }

    /// Last check before an allocation write, including an empty registry.
    pub(crate) fn confirm_allocation_baseline<R>(&mut self, read: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        let data = self
            .ram_bytes
            .as_deref()
            .ok_or_else(|| Error::Config("livetune state not initialized".into()))?;
        let result = self.confirm_directory(data, read);
        if result.is_err() {
            self.needs_pull = true;
        }
        result
    }

    fn directory_end(&self, data: &[u8]) -> Option<usize> {
        let (last, count) = decode_livetune_header(data)?;
        let count = count as usize;
        if count > self.ram_size.saturating_sub(8) / 8 {
            return None;
        }
        // MerpMod can encode the empty last-entry offset as (0 - 1) * 4.
        // The host also emits zero for an empty registry. Do not accept -4
        // with any nonzero table count.
        let valid_last = if count == 0 {
            matches!(last, 0 | 0xffff_fffc)
        } else {
            last as usize == (count - 1) * 4
        };
        valid_last.then_some(8 + 8 * count)
    }

    fn canonical_used_end(&self, data: &[u8]) -> Option<usize> {
        let mut end = self.directory_end(data)?;
        if end > data.len() {
            return None;
        }
        let base = self.start_addr & ADDR_MASK;
        let mut seen = BTreeSet::new();
        for (rom, ram) in decode_rom_headers(data)
            .into_iter()
            .zip(decode_ram_headers(data))
        {
            let len = self.table(rom)?.num_bytes();
            if len == 0
                || !seen.insert(rom)
                || !matches!(ram >> 24, 0 | 0xff)
                || ram & ADDR_MASK != base + end as u32
            {
                return None;
            }
            end = end.checked_add(len)?;
            if end > self.ram_size {
                return None;
            }
        }
        Some(end)
    }

    pub(crate) fn can_write_current_layout(&self) -> bool {
        self.ram_bytes.as_ref().is_some_and(|data| {
            self.canonical_used_end(data)
                .is_some_and(|end| end <= data.len())
        })
    }

    /// Validate the directory even if no definitions are present to size its slots.
    pub(crate) fn directory_valid(&self) -> bool {
        let Some(data) = self.ram_bytes.as_deref() else {
            return false;
        };
        let Some(header_end) = self.directory_end(data).filter(|&end| end <= data.len()) else {
            return false;
        };
        let mut next_min = (self.start_addr & ADDR_MASK) + header_end as u32;
        let window_end = self.end_addr & ADDR_MASK;
        let mut seen = BTreeSet::new();
        for (i, (rom, ram)) in decode_rom_headers(data)
            .into_iter()
            .zip(decode_ram_headers(data))
            .enumerate()
        {
            let addr = ram & ADDR_MASK;
            if rom > ADDR_MASK
                || !seen.insert(rom)
                || !matches!(ram >> 24, 0 | 0xff)
                || addr < next_min
                || addr >= window_end
                || (i == 0 && addr != next_min)
            {
                return false;
            }
            next_min = addr + 1;
        }
        true
    }

    /// Unoccupied bytes in the last verified, packed directory/data image.
    pub(crate) fn remaining_bytes(&self) -> Option<usize> {
        if self.needs_pull {
            return None;
        }
        let data = self.ram_bytes.as_deref()?;
        let end = self.canonical_used_end(data)?;
        (end <= data.len()).then(|| self.ram_size - end)
    }

    /// Allocation can extend a staged image past the last observed byte.
    /// Fetch just that destination tail before using it as a diff baseline.
    pub(crate) fn hydrate_staged_tail<R>(&mut self, read: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        if self.needs_pull {
            return Err(Error::Config(
                "refresh the RAM-tune window before another push".into(),
            ));
        }
        let (Some(ram), Some(staged)) = (&self.ram_bytes, &self.bytes) else {
            return Err(Error::Config("livetune state not initialized".into()));
        };
        if staged.len() > ram.len() {
            let mut expanded = ram.clone();
            if let Err(e) = self.read_window_to(&mut expanded, staged.len(), read) {
                self.needs_pull = true;
                return Err(e);
            }
            self.ram_bytes = Some(expanded);
        }
        Ok(())
    }

    fn read_window_to<R>(&self, data: &mut Vec<u8>, end: usize, read: &mut R) -> Result<()>
    where
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        if end > self.ram_size {
            return Err(Error::Config(
                "RAM-tune read exceeds the verified window".into(),
            ));
        }
        let base = ADDR_MASK & self.start_addr;
        while data.len() < end {
            let off = data.len();
            let n = (end - off).min(RAM_WINDOW_READ_PAYLOAD);
            let addr = base + off as u32;
            let chunk = read(addr, n).inspect_err(|e| {
                log::debug!("RAM-window read at {addr:#08x} ({n} bytes): {e}");
            })?;
            if chunk.len() != n {
                return Err(Error::BadResponse(format!(
                    "read_block at {:#08x} returned {} of {n} bytes",
                    addr,
                    chunk.len()
                )));
            }
            data.extend_from_slice(&chunk);
        }
        Ok(())
    }

    fn accept_pull(&mut self, data: Vec<u8>) -> Result<()> {
        self.temp_allocations.clear();
        self.temp_activations.clear();
        for table in self.tables.values_mut() {
            if self.needs_pull || table.ram_address.is_some() {
                table.ram_address = None;
                table.data_off = None;
                table.active = false;
                table.live_bytes = None;
                table.orig_bytes = None;
            }
        }
        self.initialize(Some(data));
        self.needs_pull = false;
        Ok(())
    }

    /// Drive staged changes to the ECU and verify — mirrors
    /// `generate_livetune_write` / `validate_livetune_write`
    /// (ssm.py:582-619) plus the worker ack-then-verify retry
    /// (worker.py:504-563, [`MAX_WRITE_ATTEMPTS`]).
    ///
    /// Each write session takes `get_modified_bytes(force_deactivate =
    /// not FINALIZE_WRITE)`, writes its contiguous runs (<=246 B) one
    /// chunk at a time, re-reads each chunk and feeds verified bytes
    /// back via `verify_write`; when the session drains and the state
    /// still reports `FINALIZE_WRITE`, a final non-forced session
    /// re-activates the tables (ssm.py:602-603).
    ///
    /// Returns the number of committed write chunks.
    pub fn push<W, R>(&mut self, write_block: &mut W, read_block: &mut R) -> Result<usize>
    where
        W: FnMut(u32, &[u8]) -> Result<()>,
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        self.guard_push(|this| this.push_contiguous(write_block, read_block))
    }

    fn guard_push(&mut self, push: impl FnOnce(&mut Self) -> Result<usize>) -> Result<usize> {
        if self.needs_pull {
            return Err(Error::Config(
                "refresh the RAM-tune window before another push".into(),
            ));
        }
        if !self.state().contains(LiveTuneState::INITIALIZED) {
            return Err(Error::Config("livetune state not initialized".to_string()));
        }
        if self.ram_bytes.as_ref().unwrap().len() != self.bytes.as_ref().unwrap().len() {
            return Err(Error::Config(
                "read the allocation destination before pushing".into(),
            ));
        }
        let result = push(self);
        self.needs_pull = result.is_err();
        result
    }

    fn push_contiguous<W, R>(&mut self, write_block: &mut W, read_block: &mut R) -> Result<usize>
    where
        W: FnMut(u32, &[u8]) -> Result<()>,
        R: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        let mut total_chunks = 0usize;
        // convergence guard; real sessions terminate because each pass
        // strictly shrinks the diff (activation-only diffs flip to the
        // FINALIZE_WRITE finalize pass).
        for _session in 0..16 {
            let state = self.state();
            if !state.contains(LiveTuneState::WRITE_PENDING) {
                return Ok(total_chunks);
            }
            let final_session = state.contains(LiveTuneState::FINALIZE_WRITE);
            let mut remaining = self.get_modified_bytes(!final_session); // ssm.py:587-588

            while let Some((&first, _)) = remaining.first_key_value() {
                // first contiguous ascending run, capped at 246 (ssm.py:597-599)
                let mut addrs = vec![first];
                let mut expect = first + 1;
                while addrs.len() < MAX_WRITE_PAYLOAD {
                    match remaining.range(expect..).next() {
                        Some((&a, _)) if a == expect => {
                            addrs.push(a);
                            expect += 1;
                        }
                        _ => break,
                    }
                }
                let data: Vec<u8> = addrs.iter().map(|a| remaining[a]).collect();
                let base = addrs[0];

                // write, ack, verify-read, compare (worker.py:504-563;
                // on mismatch the chunk is rewritten, retry budget 3)
                let mut attempts = 0u32;
                loop {
                    match write_block(base, &data) {
                        Ok(()) => {}
                        // worker.py:508-522: securityDenied NAK (0x33/0x35)
                        // means the ECU dropped the unlocked state; the
                        // caller's closure re-arms security, and we
                        // re-issue the same chunk (budget 3).
                        Err(Error::Nak {
                            service: 0xB0 | 0xB7,
                            code: 0x33 | 0x35,
                        }) if attempts < MAX_WRITE_ATTEMPTS => {
                            attempts += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                    let back = read_block(base, data.len())?;
                    if back == data {
                        break;
                    }
                    attempts += 1;
                    if attempts > MAX_WRITE_ATTEMPTS {
                        return Err(Error::BadResponse(format!(
                            "write verify mismatch at {base:#08x} after {MAX_WRITE_ATTEMPTS} retries"
                        )));
                    }
                }

                let verified: BTreeMap<u32, u8> =
                    addrs.iter().cloned().zip(data.iter().cloned()).collect();
                self.verify_write(&verified); // ssm.py:616
                for a in addrs {
                    remaining.remove(&a); // ssm.py:617
                }
                total_chunks += 1;
            }
        }
        Err(Error::Other(
            "livetune push did not converge in 16 write sessions".to_string(),
        ))
    }

    /// Batch verification of data edits to an existing allocation. Registry
    /// layout changes and activation-only pushes keep their original ordering.
    pub(crate) fn push_batched<W, R, C>(
        &mut self,
        cap: usize,
        write: &mut W,
        read: &mut R,
        read_contiguous: &mut C,
    ) -> Result<usize>
    where
        W: FnMut(u32, &[u8]) -> Result<()>,
        R: FnMut(&[u32]) -> Result<Vec<u8>>,
        C: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        self.guard_push(|this| this.push_batched_inner(cap, write, read, read_contiguous))
    }

    fn push_batched_inner<W, R, C>(
        &mut self,
        cap: usize,
        write: &mut W,
        read: &mut R,
        read_contiguous: &mut C,
    ) -> Result<usize>
    where
        W: FnMut(u32, &[u8]) -> Result<()>,
        R: FnMut(&[u32]) -> Result<Vec<u8>>,
        C: FnMut(u32, usize) -> Result<Vec<u8>>,
    {
        debug_assert!((MAX_WRITE_PAYLOAD..=MAX_READ_PAYLOAD).contains(&cap));
        let state = self.state();
        let mut total = 0;
        if state.contains(LiveTuneState::WRITE_PENDING)
            && !state.contains(LiveTuneState::FINALIZE_WRITE)
        {
            let base = self.start_addr & ADDR_MASK;
            let num = be_u32(self.bytes.as_ref().unwrap(), 4) as usize;
            let ram_headers = base + 8 + 4 * num as u32;
            let data_start = ram_headers + 4 * num as u32;
            let mut diff = self.get_modified_bytes(true);
            let stable_layout = num != 0
                && diff.range(..data_start).all(|(&addr, &value)| {
                    addr >= ram_headers && (addr - ram_headers) % 4 == 0 && value == 0
                });
            if stable_layout {
                let data = diff.split_off(&data_start);
                // Verify the inactive bits before touching data; do not
                // reactivate until the last data batch has verified.
                for (stage, limit) in [(&diff, None), (&data, Some(cap))] {
                    for batch in verification_batches(&write_chunks(stage), limit) {
                        self.verify_write(&write_verified_batch(batch, write, read)?);
                        total += batch.len();
                    }
                }
            }
        }
        Ok(total + self.push_contiguous(write, read_contiguous)?)
    }
}

/// Pack whole B7 chunks into bounded A8 reads, without reading gaps.
pub(crate) fn verification_batches(
    chunks: &[(u32, Vec<u8>)],
    cap: Option<usize>,
) -> impl Iterator<Item = &[(u32, Vec<u8>)]> {
    let mut rest = chunks;
    std::iter::from_fn(move || {
        let (_, first) = rest.first()?;
        let mut count = 1;
        let mut size = first.len();
        if let Some(cap) = cap {
            for (_, next) in &rest[1..] {
                size += next.len();
                if size > cap {
                    break;
                }
                count += 1;
            }
        }
        let (batch, tail) = rest.split_at(count);
        rest = tail;
        Some(batch)
    })
}

pub(crate) fn write_verified_batch<W, R>(
    chunks: &[(u32, Vec<u8>)],
    write: &mut W,
    read: &mut R,
) -> Result<BTreeMap<u32, u8>>
where
    W: FnMut(u32, &[u8]) -> Result<()>,
    R: FnMut(&[u32]) -> Result<Vec<u8>>,
{
    let (addresses, expected): (Vec<_>, Vec<_>) = chunks
        .iter()
        .flat_map(|(base, data)| data.iter().enumerate().map(|(i, &b)| (*base + i as u32, b)))
        .unzip();
    // The write closure owns any transport-level retry. An ambiguous batch
    // must be reconciled from RAM, not blindly replayed.
    for (addr, data) in chunks {
        write(*addr, data)?;
    }
    let reply = read(&addresses)?;
    if reply.len() != expected.len() {
        return Err(Error::BadResponse(format!(
            "write verify at {:#08x} expected {} bytes, got {}",
            addresses[0],
            expected.len(),
            reply.len()
        )));
    }
    if reply != expected {
        return Err(Error::BadResponse(format!(
            "write verify mismatch at {:#08x}",
            addresses[0]
        )));
    }
    Ok(addresses.into_iter().zip(expected).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROM_A: u32 = 0x004A_10;
    const ROM_B: u32 = 0x009C_00;

    /// A pull must re-attach registered tables to the homes the ECU
    /// handed them (order/positions are the ECU's choice), adopt the
    /// window's data bytes as the live baseline, and read the active
    /// bit back. This is what makes a table tuned in an earlier session
    /// committable after a fresh connect.
    #[test]
    fn pull_adopts_ecu_assigned_table_homes() {
        let mut l = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        l.register_table(RamTable::new(ROM_A, vec![0x11u8; 16]));
        l.register_table(RamTable::new(ROM_B, vec![0x22u8; 32]));

        // window as the ECU presents it: ROM_B first (active), ROM_A after
        let items: [(u32, &[u8]); 2] = [(ROM_B, &[0xEEu8; 32]), (ROM_A, &[0x77u8; 16])];
        let n = items.len();
        let data_len: usize = items.iter().map(|(_, d)| d.len()).sum();
        let mut win = vec![0u8; 8 + 8 * n + data_len];
        win[0..4].copy_from_slice(&(((n - 1) * 4) as u32).to_be_bytes());
        win[4..8].copy_from_slice(&(n as u32).to_be_bytes());
        for (i, (rom, _)) in items.iter().enumerate() {
            win[8 + 4 * i..12 + 4 * i].copy_from_slice(&rom.to_be_bytes());
        }
        let base = ADDR_MASK & DEFAULT_START_ADDR;
        let mut off = 8 + 8 * n;
        for (i, (_, data)) in items.iter().enumerate() {
            let word = if i == 0 {
                ACTIVE_BIT | (base + off as u32)
            } else {
                ADDR_MASK & (base + off as u32)
            };
            win[8 + 4 * n + 4 * i..12 + 4 * n + 4 * i].copy_from_slice(&word.to_be_bytes());
            win[off..off + data.len()].copy_from_slice(data);
            off += data.len();
        }

        l.initialize(Some(win));

        let ta = l.tables.get(&ROM_A).unwrap();
        assert_eq!(
            ta.live_bytes(),
            Some(&[0x77u8; 16][..]),
            "live bytes come from the ECU window"
        );
        assert!(!ta.active, "active bit off for ROM_A");
        let tb = l.tables.get(&ROM_B).unwrap();
        assert_eq!(tb.live_bytes(), Some(&[0xEEu8; 32][..]));
        assert!(tb.active, "active bit read back for ROM_B");
        assert!(!tb.is_modified(), "pulled bytes become the baseline");
        assert_eq!(
            tb.bytes(),
            tb.live_bytes().unwrap(),
            "bytes() reflects adopted live copy"
        );
    }

    fn tables() -> (RamTable, RamTable) {
        (
            RamTable::new(ROM_A, vec![0x11u8; 16]),
            RamTable::new(ROM_B, vec![0x22u8; 8]),
        )
    }

    fn fresh_model() -> MerpModLiveTune {
        let (a, b) = tables();
        let mut lt = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        lt.register_table(a);
        lt.register_table(b);
        let zeros = vec![0u8; lt.total_size()];
        lt.initialize(Some(zeros));
        lt
    }

    /// In-memory fake ECU: a flat RAM window at `ADDR_MASK & start`.
    struct FakeEcu {
        base: u32,
        mem: std::cell::RefCell<Vec<u8>>,
        reads: std::cell::Cell<usize>,
        writes: std::cell::Cell<usize>,
    }

    impl FakeEcu {
        fn new(start: u32, size: usize) -> Self {
            Self {
                base: ADDR_MASK & start,
                mem: std::cell::RefCell::new(vec![0u8; size]),
                reads: std::cell::Cell::new(0),
                writes: std::cell::Cell::new(0),
            }
        }
        // &self throughout: push() hands the read and write closures the
        // same ecu, so both borrows must be shared, not exclusive
        fn read(&self, addr: u32, len: usize) -> Result<Vec<u8>> {
            self.reads.set(self.reads.get() + 1);
            let mem = self.mem.borrow();
            let off = addr
                .checked_sub(self.base)
                .and_then(|o| usize::try_from(o).ok())
                .filter(|o| o + len <= mem.len())
                .ok_or_else(|| Error::BadResponse(format!("read {addr:#08x} out of window")))?;
            Ok(mem[off..off + len].to_vec())
        }
        fn write(&self, addr: u32, data: &[u8]) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            let mut mem = self.mem.borrow_mut();
            let off = addr
                .checked_sub(self.base)
                .and_then(|o| usize::try_from(o).ok())
                .filter(|o| o + data.len() <= mem.len())
                .ok_or_else(|| Error::BadResponse(format!("write {addr:#08x} out of window")))?;
            mem[off..off + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn uninit_state_and_defaults() {
        let lt = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        assert!(!lt.state().contains(LiveTuneState::INITIALIZED));
        assert_eq!(lt.state(), LiveTuneState::UNINITIALIZED);
        assert_eq!(
            lt.total_size(),
            (DEFAULT_END_ADDR - DEFAULT_START_ADDR) as usize
        );
        assert_eq!(lt.num_tables(), None);
        assert!(lt.rom_addresses().is_empty());
        assert_eq!(lt.pending_size(), 0);
    }

    #[test]
    fn check_livetune_support_ports_merpmod_22_42() {
        let params = vec![
            LoggerParamDef {
                name: "MerpMod RAM Tune Max Tables".into(),
                valid: true,
                addresses: vec![0x00FF_B124],
            },
            LoggerParamDef {
                name: "MerpMod RAM Tune End".into(),
                valid: true,
                addresses: vec![0x00FF_BF90],
            },
        ];
        // merpmod.py:37-38 ORs the LoggerDef address with 0xFF000000; the
        // bus address is recovered by ADDR_MASK in get_modified_bytes/
        // verify_write (merpmod.py:201, 209) and ssm.py:566-567.
        assert_eq!(
            MerpModLiveTune::check_livetune_support(&params),
            Some((0xFFFF_B124, 0xFFFF_BF90))
        );
        // invalid param -> False equivalent (merpmod.py:36-42)
        let mut bad = params.clone();
        bad[1].valid = false;
        assert_eq!(MerpModLiveTune::check_livetune_support(&bad), None);
        // missing param -> False (merpmod.py:33-34)
        assert_eq!(MerpModLiveTune::check_livetune_support(&params[..1]), None);
    }

    #[test]
    fn header_encode_decode_roundtrip() {
        let mut lt = fresh_model();
        lt.stage_allocation(ROM_A).unwrap();
        lt.stage_allocation(ROM_B).unwrap();
        // activation is vetoed while allocation is staged (merpmod.py:159)
        lt.stage_activation(ROM_B).unwrap();

        let staged = lt.staged_bytes().unwrap();
        // merpmod.py:86-89: offs = (num-1)*4, num
        assert_eq!(decode_livetune_header(staged), Some((4, 2)));
        // ROM headers sorted by ROM address (merpmod.py:77-95)
        assert_eq!(decode_rom_headers(staged), vec![ROM_A, ROM_B]);

        let base = lt.start_address();
        // merpmod.py:101-111: freshly staged tables are inactive, so both
        // RAM headers keep the 0x00FFFFFF mask (the ACTIVE bit case is
        // covered by full_apply_cycle_over_fake_ecu)
        let offs_b = 8 + 8 * 2 + 16;
        assert_eq!(
            decode_ram_headers(staged),
            vec![
                ADDR_MASK & (base + (8 + 8 * 2) as u32),
                ADDR_MASK & (base + offs_b as u32),
            ]
        );
        // table metadata mirrors the headers
        assert_eq!(
            lt.table(ROM_B).unwrap().ram_address(),
            Some(ADDR_MASK & (base + offs_b as u32))
        );
        // ECU side is still empty (nothing committed yet)
        assert!(lt.rom_addresses().is_empty());
        assert_eq!(
            lt.active_tables().len(),
            0,
            "active_tables reads ECU headers, not staged state"
        );
    }

    #[test]
    fn stage_allocation_changes_staged_model() {
        let mut lt = fresh_model();
        assert!(lt.check_allocatable(lt.table(ROM_A).unwrap()));

        lt.stage_allocation(ROM_A).unwrap();
        assert_eq!(lt.pending_allocations().len(), 1);
        assert_eq!(
            lt.pending_size(),
            8 + 8 + 16, // empty AllocatedSize (8) + header + table
            "merpmod.py:355-377"
        );
        assert!(lt.state().contains(LiveTuneState::WRITE_PENDING));
        assert!(lt.state().contains(LiveTuneState::INITIALIZED));
        assert_eq!(decode_rom_headers(lt.staged_bytes().unwrap()), vec![ROM_A]);
        let off = 8 + 8;
        assert_eq!(&lt.staged_bytes().unwrap()[off..off + 16], &[0x11u8; 16]);
        // ECU image untouched until pushed
        assert!(lt.ram_mirror_bytes().unwrap().iter().all(|&b| b == 0));
        assert_eq!(lt.num_tables(), Some(0));

        // toggling off (merpmod.py:148-151) restores the empty model
        lt.stage_allocation(ROM_A).unwrap();
        assert!(lt.pending_allocations().is_empty());
        assert_eq!(lt.get_modified_bytes(true).len(), 0);
        assert_eq!(lt.state(), LiveTuneState::INITIALIZED);
    }

    #[test]
    fn check_allocatable_rejects_oversized_table() {
        let lt = fresh_model();
        let big = RamTable::new(0x0010_00, vec![0u8; lt.total_size()]);
        assert!(!lt.check_allocatable(&big));
        let fits = RamTable::new(0x0010_00, vec![0u8; lt.total_size() - 8]);
        // PendingSize on a clean ECU is AllocatedSize = 8, so
        // 8 + (size-8) + 8 > size: even that is rejected (merpmod.py:54
        // charges 8 header bytes on top of PendingSize).
        assert!(!lt.check_allocatable(&fits));
        let roomy = RamTable::new(0x0010_00, vec![0u8; lt.total_size() - 16]);
        assert!(lt.check_allocatable(&roomy));
    }

    #[test]
    fn get_modified_bytes_force_deactivate_zeroes_active_bits() {
        let mut lt = fresh_model();
        // commit an inactive allocation through a fake ECU
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.stage_allocation(ROM_A).unwrap();
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert_eq!(lt.num_tables(), Some(1));

        // stage activation: only the header MSB (0xFF) now differs
        lt.stage_activation(ROM_A).unwrap();
        assert!(
            lt.state().contains(LiveTuneState::FINALIZE_WRITE),
            "merpmod.py:402-411"
        );
        assert_eq!(lt.pending_activations().len(), 1);

        let base = ADDR_MASK & lt.start_address();
        let header_msb = base + 12; // RAM header word 0 at offset 8+4=12
        let forced = lt.get_modified_bytes(true);
        let plain = lt.get_modified_bytes(false);
        // force_deactivate zeroes the staged header MSB, so no diff at
        // that byte (merpmod.py:187-197)
        assert!(!forced.contains_key(&header_msb));
        assert_eq!(plain.get(&header_msb), Some(&0xFF));
        assert_eq!(forced.len(), 0, "the only diff was the activation bit");
    }

    #[test]
    fn write_chunks_splits_over_max_payload() {
        // cf. can_livetune_smoketest.py:244-266 (300-byte blob -> chunks
        // capped at MAX_WRITE_PAYLOAD; the cap is bench-derived: CAN-SSM
        // silently drops requests over the 0x44 SSM buffer)
        let mut m = BTreeMap::new();
        for i in 0..300u32 {
            m.insert(0x1000 + i, (i % 251) as u8);
        }
        let chunks = write_chunks(&m);
        assert_eq!(chunks.len(), 300usize.div_ceil(MAX_WRITE_PAYLOAD));
        assert_eq!(chunks[0].0, 0x1000);
        assert_eq!(chunks[0].1.len(), MAX_WRITE_PAYLOAD);
        assert_eq!(chunks[1].0, 0x1000 + MAX_WRITE_PAYLOAD as u32);
        assert_eq!(chunks[1].1.len(), MAX_WRITE_PAYLOAD);
        assert_eq!(chunks.last().unwrap().1.len(), 300 % MAX_WRITE_PAYLOAD);
        assert!(chunks.iter().all(|(_, d)| d.len() <= MAX_WRITE_PAYLOAD));
        assert_eq!(chunks.iter().map(|(_, d)| d.len()).sum::<usize>(), 300);

        // non-contiguous runs stay separate
        let mut m2 = BTreeMap::new();
        for i in 0..10u32 {
            m2.insert(0x200 + i, i as u8);
        }
        m2.insert(0x900, 7);
        let chunks2 = write_chunks(&m2);
        assert_eq!(chunks2.len(), 2);
        assert_eq!(chunks2[1], (0x900, vec![7]));
    }

    #[test]
    fn stage_activation_vetoes_and_toggles() {
        let mut lt = fresh_model();
        // cannot activate an unallocated table (merpmod.py:161-163)
        lt.stage_activation(ROM_A).unwrap();
        assert!(!lt.table(ROM_A).unwrap().is_active());

        // activation is also vetoed while the allocation is still staged:
        // the `pending_unalloc` check (merpmod.py:159) covers pending
        // additions too, so activation must follow the commit cycle.
        lt.stage_allocation(ROM_A).unwrap();
        lt.stage_activation(ROM_A).unwrap();
        assert!(!lt.table(ROM_A).unwrap().is_active());

        // after committing the allocation, activation toggles live
        // (table.activate(True), merpmod.py:167)
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        lt.stage_activation(ROM_A).unwrap();
        assert!(lt.table(ROM_A).unwrap().is_active());
        // cannot un-allocate an active table (merpmod.py:130-132)
        lt.stage_allocation(ROM_A).unwrap();
        assert_eq!(
            decode_rom_headers(lt.staged_bytes().unwrap()),
            vec![ROM_A],
            "un-allocation vetoed for active table"
        );
        // activation toggle-off (merpmod.py:170)
        lt.stage_activation(ROM_A).unwrap();
        assert!(!lt.table(ROM_A).unwrap().is_active());
    }

    #[test]
    fn directory_first_reads_only_used_bytes_and_hydrates_growth() {
        let mut lt = fresh_model();
        let base = lt.start_address() & ADDR_MASK;
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        // Unallocated is not necessarily zero. Pick ROM_A's first byte
        // as zero so falsely assuming a zero baseline would skip it.
        ecu.mem.borrow_mut()[8..].fill(0xA5);
        let data = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        lt.register_table(RamTable::new(ROM_A, data.to_vec()));
        let mut reads = Vec::new();
        let mut read = |a, n| {
            reads.push((a, n));
            ecu.read(a, n)
        };
        lt.pull_directory_first(&mut read).unwrap();
        assert_eq!(reads, [(base, 8)]);
        lt.stage_allocation(ROM_A).unwrap();
        assert!(
            lt.push(&mut |_, _| panic!("unread destination"), &mut |a, n| ecu
                .read(a, n))
                .is_err()
        );

        let mut reads = Vec::new();
        lt.hydrate_staged_tail(&mut |a, n| {
            reads.push((a, n));
            ecu.read(a, n)
        })
        .unwrap();
        assert_eq!(reads, [(base + 8, 24)]);
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, n| ecu.read(a, n))
            .unwrap();
        assert_eq!(&ecu.mem.borrow()[16..32], &data);
        assert!(ecu.mem.borrow()[32..].iter().all(|&b| b == 0xA5));

        let mut reads = Vec::new();
        lt.pull_directory_first(&mut |a, n| {
            reads.push((a, n));
            ecu.read(a, n)
        })
        .unwrap();
        assert_eq!(
            reads,
            [(base, 8), (base + 8, 8), (base + 16, 16), (base, 16)]
        );
        assert_eq!(lt.table(ROM_A).unwrap().live_bytes(), Some(data.as_slice()));
    }

    #[test]
    fn directory_first_accepts_bench_empty_header_without_relaxing_nonempty_validation() {
        let mut lt = fresh_model();
        let base = lt.start_address() & ADDR_MASK;
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        // Captured on A2TB000N: last index times four is -4 for zero tables.
        ecu.mem.borrow_mut()[..4].copy_from_slice(&0xffff_fffcu32.to_be_bytes());
        lt.pull_directory_first(&mut |a, n| {
            assert_eq!((a, n), (base, 8));
            ecu.read(a, n)
        })
        .unwrap();
        assert!(lt.directory_valid());
        assert_eq!(lt.remaining_bytes(), Some(lt.total_size() - 8));
        assert!(lt.can_write_current_layout());
        lt.pull(&mut |a, n| ecu.read(a, n)).unwrap();

        ecu.mem.borrow_mut()[4..8].copy_from_slice(&1u32.to_be_bytes());
        let err = lt.pull(&mut |a, n| ecu.read(a, n)).unwrap_err();
        assert!(err.to_string().contains("invalid RAM-tune directory"));
    }

    #[test]
    fn changed_empty_directory_blocks_allocation_after_tail_read() {
        let mut lt = fresh_model();
        let base = lt.start_address() & ADDR_MASK;
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull_directory_first(&mut |a, n| ecu.read(a, n)).unwrap();
        lt.stage_allocation(ROM_A).unwrap();
        ecu.mem.borrow_mut()[4..8].copy_from_slice(&1u32.to_be_bytes());
        lt.hydrate_staged_tail(&mut |a, n| ecu.read(a, n)).unwrap();
        assert!(
            lt.confirm_allocation_baseline(&mut |a, n| {
                assert_eq!((a, n), (base, 8));
                ecu.read(a, n)
            })
            .is_err()
        );
        assert!(lt.needs_pull());
        assert!(
            lt.push(&mut |a, d| ecu.write(a, d), &mut |a, n| ecu.read(a, n))
                .is_err()
        );
        assert_eq!(ecu.writes.get(), 0);
    }

    #[test]
    fn directory_first_ve_fallback_and_consistency() {
        const VE: usize = 24 * 24 * 2;
        let mut lt = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
        let base = lt.start_address() & ADDR_MASK;
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        let data: Vec<_> = (0..VE).map(|i| (i % 251) as u8).collect();
        {
            let mut mem = ecu.mem.borrow_mut();
            mem[4..8].copy_from_slice(&1u32.to_be_bytes());
            mem[8..12].copy_from_slice(&ROM_A.to_be_bytes());
            mem[12..16].copy_from_slice(&(ACTIVE_BIT | (base + 16)).to_be_bytes());
            mem[16..16 + VE].copy_from_slice(&data);
        }

        assert!(
            lt.pull_directory_first(&mut |a, n| {
                let mut reply = ecu.read(a, n)?;
                if (a, n) == (base, 16) {
                    reply[12] = 0;
                }
                Ok(reply)
            })
            .is_err(),
            "fallback must reject a directory that changed during its full capture"
        );
        assert!(lt.ram_mirror_bytes().is_none());
        ecu.mem.borrow_mut()[16 + VE..].fill(0xA5);
        lt.pull_directory_first(&mut |a, n| ecu.read(a, n)).unwrap();
        assert_eq!(lt.ram_mirror_bytes().unwrap().len(), lt.total_size());
        assert!(
            !lt.can_write_current_layout(),
            "an unknown allocation blocks writes"
        );
        lt.register_table(RamTable::new(ROM_A, vec![0; VE]));
        assert!(lt.can_write_current_layout());
        assert_eq!(lt.table(ROM_A).unwrap().live_bytes(), Some(data.as_slice()));
        lt.stage_activation(ROM_A).unwrap();
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, n| ecu.read(a, n))
            .unwrap();
        assert!(ecu.mem.borrow()[16 + VE..].iter().all(|&b| b == 0xA5));
        lt.stage_activation(ROM_A).unwrap();
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, n| ecu.read(a, n))
            .unwrap();

        ecu.reads.set(0);
        lt.pull_directory_first(&mut |a, n| ecu.read(a, n)).unwrap();
        assert_eq!(ecu.reads.get(), 24); // header, directory, 21 cell reads, recheck
        assert_eq!(lt.ram_mirror_bytes().unwrap().len(), 16 + VE);
        assert!(lt.table(ROM_A).unwrap().is_active());
        let image = lt.ram_mirror_bytes().unwrap().to_vec();
        assert!(
            lt.pull_directory_first(&mut |a, n| {
                let mut reply = ecu.read(a, n)?;
                if (a, n) == (base, 16) {
                    reply[12] = 0; // active flag changed during the capture
                }
                Ok(reply)
            })
            .is_err()
        );
        assert_eq!(lt.ram_mirror_bytes().unwrap(), image);

        ecu.mem.borrow_mut()[12..16].copy_from_slice(&(base + 17).to_be_bytes());
        lt.pull_directory_first(&mut |a, n| ecu.read(a, n)).unwrap();
        assert_eq!(lt.ram_mirror_bytes().unwrap().len(), lt.total_size());
        assert!(!lt.can_write_current_layout());
        assert_eq!(lt.table(ROM_A).unwrap().live_bytes(), None);

        ecu.mem.borrow_mut()[..8].fill(0);
        lt.pull_directory_first(&mut |a, n| ecu.read(a, n)).unwrap();
        assert_eq!(lt.ram_mirror_bytes().unwrap().len(), 8);
        assert!(lt.table(ROM_A).unwrap().ram_address().is_none());
        assert!(!lt.table(ROM_A).unwrap().is_active());
    }

    #[test]
    fn full_apply_cycle_over_fake_ecu() {
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());

        // A silent ECU/adapter cannot negotiate the size via a short reply.
        lt.pull(&mut |a, l| {
            if l > 56 {
                return Err(Error::Other("OpenPort error 9 (ERR_TIMEOUT)".into()));
            }
            ecu.read(a, l)
        })
        .unwrap();
        assert!(lt.state().contains(LiveTuneState::INITIALIZED));
        assert_eq!(ecu.reads.get(), lt.total_size().div_ceil(56) + 1);
        assert_eq!(lt.allocated_tables().len(), 0);

        // allocate + commit (can_ramtune_apptest.py steps 4-5)
        lt.stage_allocation(ROM_A).unwrap();
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert!(lt.rom_addresses().contains(&ROM_A));
        assert_eq!(lt.active_tables().len(), 0);
        assert_eq!(lt.get_modified_bytes(true).len(), 0);

        // stage activation -> finalize write (step 6)
        lt.stage_activation(ROM_A).unwrap();
        assert!(lt.state().contains(LiveTuneState::FINALIZE_WRITE));
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert_eq!(lt.active_tables().len(), 1);
        // ECU ground truth matches the staged model byte-for-byte
        assert_eq!(*ecu.mem.borrow(), lt.staged_bytes().unwrap());

        // cell edit + commit (step 7)
        let rom0 = 0x11u8;
        let poke = rom0 ^ 0x3F;
        assert!(!lt.table_is_modified(ROM_A));
        lt.set_cell(ROM_A, 0, poke).unwrap();
        assert!(lt.table_is_modified(ROM_A));
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert!(
            !lt.table_is_modified(ROM_A),
            "orig re-snapshotted after commit"
        );

        // re-pull and verify (step 8)
        lt.initialize(None);
        assert!(!lt.state().contains(LiveTuneState::INITIALIZED));
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();
        assert!(lt.rom_addresses().contains(&ROM_A));
        assert!(lt.active_tables().iter().any(|t| t.rom_address() == ROM_A));
        let data_off = 8 + 8;
        let mem = ecu.mem.borrow();
        assert_eq!(mem[data_off], poke, "poked byte read back from ECU RAM");
        assert_eq!(&mem[data_off + 1..data_off + 4], &[rom0; 3]);
        assert_eq!(lt.get_modified_bytes(true).len(), 0);
    }

    #[test]
    fn unallocation_freezes_and_drops_table() {
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();

        lt.set_table_bytes(ROM_A, &[0xABu8; 16]).unwrap(); // pre-allocation edit
        lt.stage_allocation(ROM_A).unwrap();
        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert_eq!(lt.num_tables(), Some(1));

        lt.stage_allocation(ROM_A).unwrap(); // toggle off (inactive)
        assert!(lt.table(ROM_A).unwrap().ram_address().is_none());
        assert_eq!(
            decode_rom_headers(lt.staged_bytes().unwrap()),
            Vec::<u32>::new(),
            "table dropped from staged model"
        );
        // frozen edited data survives un-allocation (merpmod.py:141-146)
        assert_eq!(lt.table_bytes(ROM_A).unwrap(), &[0xABu8; 16]);
        assert!(
            !lt.table_is_modified(ROM_A),
            "freeze snapshots current bytes"
        );

        lt.push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert_eq!(lt.num_tables(), Some(0));
        assert!(lt.allocated_tables().is_empty());
        assert!(ecu.mem.borrow()[..8].iter().all(|&b| b == 0));
    }

    #[test]
    fn push_verify_mismatch_exhausts_retries() {
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();
        lt.stage_allocation(ROM_A).unwrap();
        // ECU "accepts" writes but corrupts the read-back
        let err = lt
            .push(&mut |a, d| ecu.write(a, d), &mut |a, l| {
                let mut v = ecu.read(a, l)?;
                if let Some(x) = v.first_mut() {
                    *x ^= 0xFF;
                }
                Ok(v)
            })
            .unwrap_err();
        assert!(matches!(err, Error::BadResponse(_)));
        assert_eq!(ecu.writes.get(), (MAX_WRITE_ATTEMPTS + 1) as usize);
    }

    #[test]
    fn batched_ve_data_respects_activation_and_exact_readback() {
        use std::cell::{Cell, RefCell};

        // A2TBAM16 Volumetric Efficiency Table 1: 24 x 24 big-endian u16.
        const LEN: usize = 24 * 24 * 2;
        const ROM: u32 = 0xE54FC;
        // Use an already allocated and active table with an untouched second
        // byte in each cell between edits, plus values that distinguish order.
        for fault in [
            "none",
            "short",
            "late-short",
            "reordered",
            "write",
            "read",
            "deactivate",
        ] {
            let mut lt = MerpModLiveTune::new(DEFAULT_START_ADDR, DEFAULT_END_ADDR);
            let base = ADDR_MASK & lt.start_address();
            let mut original = vec![0; lt.total_size()];
            original[4..8].copy_from_slice(&1u32.to_be_bytes());
            original[8..12].copy_from_slice(&ROM.to_be_bytes());
            original[12..16].copy_from_slice(&(ACTIVE_BIT | (base + 16)).to_be_bytes());
            lt.register_table(RamTable::new(ROM, vec![0; LEN]));
            lt.initialize(Some(original.clone()));
            let mut edited = vec![0; LEN];
            for (i, byte) in edited.iter_mut().step_by(2).take(100).enumerate() {
                *byte = i as u8 + 1;
            }
            lt.set_table_bytes(ROM, &edited).unwrap();
            let mem = RefCell::new(original.clone());
            let deactivation_verified = Cell::new(false);
            let data_reads = Cell::new(0);
            let writes = Cell::new(0);
            let result = lt.push_batched(
                64,
                &mut |addr, data| {
                    let off = (addr - base) as usize;
                    let mut ram = mem.borrow_mut();
                    if off >= 16 {
                        assert!(deactivation_verified.get() && ram[12] == 0);
                        assert!(data.len() <= MAX_WRITE_PAYLOAD);
                        writes.set(writes.get() + 1);
                        if fault == "write" && writes.get() == 2 {
                            return Err(Error::Other("injected write failure".into()));
                        }
                    } else if data == [0xFF] {
                        assert_eq!(fault, "none", "reactivated after failed verification");
                        assert_eq!(data_reads.get(), 2);
                        assert_eq!(&ram[16..16 + LEN], &edited);
                    }
                    ram[off..off + data.len()].copy_from_slice(data);
                    Ok(())
                },
                &mut |addrs| {
                    let ram = mem.borrow();
                    let mut reply: Vec<_> =
                        addrs.iter().map(|&a| ram[(a - base) as usize]).collect();
                    if addrs == [base + 12] && fault == "deactivate" {
                        reply.clear();
                    } else if addrs == [base + 12] && reply == [0] {
                        deactivation_verified.set(true);
                    } else if addrs[0] >= base + 16 {
                        let first = if data_reads.get() == 0 || fault == "reordered" {
                            0
                        } else {
                            64
                        };
                        let expected: Vec<_> = (first..(first + 64).min(100))
                            .map(|i| base + 16 + i * 2)
                            .collect();
                        assert_eq!(addrs, expected);
                        data_reads.set(data_reads.get() + 1);
                        match fault {
                            "short" => {
                                reply.pop();
                            }
                            "late-short" if data_reads.get() == 2 => {
                                reply.pop();
                            }
                            "reordered" => reply.swap(0, 1),
                            "read" => return Err(Error::Other("injected read failure".into())),
                            _ => {}
                        }
                    }
                    Ok(reply)
                },
                &mut |addr, len| {
                    assert_eq!((addr, len), (base + 12, 1));
                    Ok(vec![mem.borrow()[12]])
                },
            );
            if fault == "none" {
                assert_eq!(result.unwrap(), 102);
                assert_eq!(mem.borrow()[12], 0xFF);
                assert!(!lt.state().contains(LiveTuneState::WRITE_PENDING));
            } else {
                assert!(result.is_err(), "fault not caught: {fault}");
                assert_eq!(mem.borrow()[12], 0);
                assert!(lt.state().contains(LiveTuneState::WRITE_PENDING));
                let mut verified = [0; LEN];
                if fault == "late-short" {
                    verified[..128].copy_from_slice(&edited[..128]);
                }
                assert_eq!(&lt.ram_bytes.as_ref().unwrap()[16..16 + LEN], &verified);
                if fault == "reordered" {
                    assert_eq!(writes.get(), 64, "do not rewrite an ambiguous batch");
                }
                if fault == "deactivate" {
                    assert_eq!(writes.get(), 0);
                }
                if fault == "short" {
                    // The B7 data landed, but the mirror still has the old
                    // bytes. A follow-up revert must not publish activation
                    // based on what now looks like an activation-only diff.
                    lt.set_table_bytes(ROM, &[0; LEN]).unwrap();
                    let writes = Cell::new(0);
                    assert!(
                        lt.push(
                            &mut |_, _| {
                                writes.set(writes.get() + 1);
                                Ok(())
                            },
                            &mut |_, len| Ok(vec![0xff; len]),
                        )
                        .is_err()
                    );
                    assert_eq!(writes.get(), 0);
                    assert!(
                        lt.pull_directory_first(&mut |_, _| Err(Error::Other(
                            "pull failed".into()
                        )))
                        .is_err()
                    );
                    assert!(
                        lt.push(
                            &mut |_, _| panic!("write after failed pull"),
                            &mut |_, _| panic!("read after failed pull"),
                        )
                        .is_err()
                    );
                    lt.pull_directory_first(&mut |addr, len| {
                        let off = (addr - base) as usize;
                        Ok(mem.borrow()[off..off + len].to_vec())
                    })
                    .unwrap();
                    assert_eq!(lt.ram_mirror_bytes().unwrap().len(), lt.total_size());
                    assert!(!lt.table(ROM).unwrap().is_active());
                    assert_eq!(lt.table_bytes(ROM).unwrap()[0], 1);
                    assert_eq!(
                        lt.push(
                            &mut |_, _| panic!("write with no staged edits"),
                            &mut |_, _| panic!("read with no staged edits"),
                        )
                        .unwrap(),
                        0
                    );
                }
            }
        }
    }

    #[test]
    fn verification_batches_keep_whole_writes_at_limit() {
        let chunks = [
            (10, vec![1; 56]),
            (100, vec![2; 8]),
            (200, vec![3; 4]),
            (300, vec![4; 56]),
        ];
        let batches: Vec<_> = verification_batches(&chunks, Some(64)).collect();
        assert_eq!(batches, [&chunks[..2], &chunks[2..]]);
    }

    #[test]
    fn batched_push_uses_contiguous_readback_for_allocation() {
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();
        lt.stage_allocation(ROM_A).unwrap();
        let writes = lt
            .push_batched(
                64,
                &mut |a, d| ecu.write(a, d),
                &mut |_| panic!("registry changes must not use raw batch readback"),
                &mut |a, l| ecu.read(a, l),
            )
            .unwrap();
        assert!(writes > 0);
        assert_eq!(lt.rom_addresses(), [ROM_A]);
    }

    #[test]
    fn push_retries_security_denied_nak() {
        // worker.py:508-522: a securityDenied NAK (0x33/0x35) re-arms the
        // security handshake and re-issues the same chunk, up to 3 times.
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();
        lt.stage_allocation(ROM_A).unwrap();
        let naks = std::cell::Cell::new(2u32);
        let writes = std::cell::Cell::new(0u32);
        let chunks = lt
            .push(
                &mut |a, d| {
                    writes.set(writes.get() + 1);
                    if naks.get() > 0 {
                        naks.set(naks.get() - 1);
                        return Err(Error::Nak {
                            service: 0xB0,
                            code: 0x33,
                        });
                    }
                    ecu.write(a, d)
                },
                &mut |a, l| ecu.read(a, l),
            )
            .unwrap();
        assert!(chunks > 0);
        assert_eq!(naks.get(), 0, "every NAK was retried");
        assert!(writes.get() > chunks as u32, "NAKed chunks re-issued");
        assert_eq!(*ecu.mem.borrow(), lt.staged_bytes().unwrap());

        // a NAK past the budget aborts (worker.py:523-534)
        let mut lt2 = fresh_model();
        let ecu2 = FakeEcu::new(lt2.start_address(), lt2.total_size());
        lt2.pull(&mut |a, l| ecu2.read(a, l)).unwrap();
        lt2.stage_allocation(ROM_A).unwrap();
        let err = lt2
            .push(
                &mut |_a, _d| {
                    Err(Error::Nak {
                        service: 0xB0,
                        code: 0x35,
                    })
                },
                &mut |a, l| ecu2.read(a, l),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Nak { code: 0x35, .. }));
    }

    #[test]
    fn large_blob_write_splits_over_two_b0_chunks() {
        // mirrors the can_livetune_smoketest.py worker write loop: a
        // 300-byte payload spans two verified B0 chunks (verify_msgs==2)
        let mut lt = fresh_model();
        let ecu = FakeEcu::new(lt.start_address(), lt.total_size());
        lt.pull(&mut |a, l| ecu.read(a, l)).unwrap();

        let big = RamTable::new(0x0020_00, (0u8..=255u8).cycle().take(300).collect());
        lt.register_table(big);
        lt.stage_allocation(0x0020_00).unwrap();
        let chunks = lt
            .push(&mut |a, d| ecu.write(a, d), &mut |a, l| ecu.read(a, l))
            .unwrap();
        assert!(chunks >= 2, "expected >1 verified chunks, got {chunks}");
        let staged = lt.staged_bytes().unwrap();
        assert_eq!(*ecu.mem.borrow(), staged);
    }
}
