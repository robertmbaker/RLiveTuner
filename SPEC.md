# RLiveTuner — Application Specification

**Status:** AIClosedLoop branch snapshot (2026-12-19) · **Language:** Rust (64-bit, x86_64-pc-windows-msvc) · **Origin:** feature-for-feature rewrite of PyRRhic (AGPL-3.0, Shamit Som) — protocol logic carried over deliberately; keep the resulting code AGPL-3.0-clean-room friendly (see §11).

---

## 1. What it is

**Bench coverage (2026-12-21).** Two ROMs have passed bench testing, `A2TB000N` (ECU `52125A5007`) and `A2UI001L` (ECU `4B12785207`). See the [application table](docs/guide/bench.md#bench-tested-roms). Feature-specific evidence below applies to the ROM and build named in each test.

RLiveTuner is a Subaru ECU live-logging and live-tuning workstation for
SH7058-era Denso ECUs (live SSM over CAN), rebuilt from the
ground up in Rust with **AI as a first-class citizen**:

1. **In-app AI chat panel** — a persistent conversational agent inside the
   app, connected to any OpenAI-compatible model API. It can read live
   telemetry, analyze logged sessions, explain DTCs, and propose/apply ROM
   & RAM tune changes through a *guarded tool registry* (same tools the
   external agents use).
2. **MCP server** — external clients use the same tool registry as chat over
   localhost TCP. See §7 for transport and approval limits.
3. **AI-assisted configuration** — the copilot can inspect interfaces,
   propose logging profiles, open ROMs with definitions and request RAM
   operations. Logger definition selection and guided setup remain open.

The live path implements SSM CAN, ISO-TP, security access, MerpMod RAM
tuning, CSV logging, diagnostics, switch parsing and native OpenPort COM.
Standalone SD configuration also supports K-Line. See §12 for milestones,
§13 for feature status and §14 for physical flash acceptance criteria.

### MerpMod is the foundation
RLiveTuner's advanced side is a **paired product**: host software + our
modified build of the MerpMod ECU patch set. A vehicle whose ECU does not
carry our patched firmware degrades gracefully — logging, ROM editing and
the DTC/vehicle store all work, but RAM live-tuning refuses to engage
(the profile probe finds no DYN_RAMTUNING support and reports
`unsupported`). Conversely, a patched ECU unlocks the feature set that
differentiates the product from ECUFlash/RomRaider/Cobb:

| ECU-side feature (patched firmware) | What it gives the tuner |
|---|---|
| DYN_RAMTUNING + RAM_PERSIST | live table tuning without reflashing; tune survives key cycles until committed |
| **Flex fuel** | ethanol-content input feeding fuel/ignition interpolation; live AFR trim visible in the log stream |
| **Si-Drive-style map selection** | multiple calibration maps switched live (per-gear/throttle/switch logic); map choice becomes a logged, live-tunable dimension |
| **Speed density (VE-based fueling)** | full VE table tuning path (24×24-class) replacing narrowband-learned fueling; the primary live-tune target table |
| Extended table space / window | larger axes and extra tables beyond stock limits |
| broadcast telemetry (host ingestion done; wider fork-side layouts per roadmap §13.2), per-cylinder knock logging, tune-select inputs | see roadmap — the firmware and host halves co-evolve |

The patch build itself is a fork of MerpMod (Switch.h feature set) and is
tracked outside this repo; **every host feature in §13 that touches
ECU-side behavior assumes our patch build**, and the def files, RAM
window profiles and tool registry must be updated in lockstep with each
patch release.

### Non-goals for v1
- OBD/DS2/NCS protocols (extension points only, same as PyRRhic)
- Cobb AccessPORT keymat support (stock + sh705x_alt keymats only)

Physical backup, differential writing and in-memory checksum correction
ship for the supported SH7058 DensoCAN profile. See §§13–14 for scope,
verification limits and recovery requirements. This is not universal ECU support.

---

## 2. Top-level architecture

```
                       ┌─────────────────────────────────────────────┐
                       │                rt-app (bin)                 │
                       │  egui UI ── 60 fps, never blocks comms     │
                       │  ├─ Logger+Telemetry tabs (params/graphs) │
                       │  ├─ Editor tab (ROM tables + live tune,  │
                       │  │   maps→windows, RAM-view toggle)      │
                       │  ├─ Vehicles tab (ROM/tune/log store)    │
                       │  └─ AI chat pane (collapsible left)      │
                       └───┬─────────────┬──────────────┬───────────┘
             snapshots (ArcSwap)   commands (mpsc)  samples (chan)
                           │             │              │
      ┌────────────────────┴──┐   ┌──────┴───────────────┴─────────┐
      │ MCP server (thread)   │   │   CommsWorker (dedicated OS    │
      │ JSON-RPC 2.0          │◄──┤   thread): init → poll loop →  │
      │ TCP 127.0.0.1         │   │   decode → publish             │
      ├───────────────────────┤   ├────────────────────────────────┤
      │ AI agent loop (thread)│   │ PHY layer:                     │
      │ OpenAI-compatible API │   │  MockDriver │ OpenportCOM │    │
      │ tool-use loop         │   │  (J2534 later, optional)       │
      └───────────────────────┘   ├────────────────────────────────┤
                                  │ CSV writer (dedicated thread)  │
                                  └────────────────────────────────┘
```

Crate layout (Cargo workspace `C:\Users\rbaker\source\repos\RLiveTuner`):

| crate | contents |
|---|---|
| `rt-core` | config, parameter/dtype model, definitions loading, DTC/switch model, formulas, security (seed/key), SSM framing, ISO-TP deframe/frame, translator |
| `rt-comms` | `Phy` trait, MockDriver (in-proc ECU emulator), OpenportCOM AT engine + ISO15765 CAN transport, CommsWorker thread state machine, live-tune (MerpMod) engine |
| `rt-agent` | tool registry (single source of truth), MCP server (JSON-RPC 2.0 over localhost TCP), AI client (OpenAI-compatible chat + tool-use loop) |
| `rt-app` | eframe/egui application: layout, tabs, widgets, windows, status bar; binary entry |

Dependency direction: `rt-app → rt-agent → rt-comms → rt-core`. Tests live
per crate; integration tests in `rt-comms/tests`.

---

## 3. Threading & data-flow model (hard requirement)

**Invariant: UI never slows logging; logging never slows UI. Neither shares
a lock on the hot path.**

Threads (all OS threads; no async runtime — the bus is synchronous I/O and
async would add latency without concurrency benefit):

1. **CommsWorker thread** — ports PyRRhic's `CommsWorker` state machine:
   `INITIALIZED → LOG_QUERY ⇄ WAIT_FOR_RESP` with continuous software
   polling, staged query re-config, 2 s response watchdog + self-heal,
   live-tune query/write/verify sub-states, lazy 0x27 security gate with
   re-unlock on `7F xx 33/35` NAKs.
   Hot path: send `A8 00 <addrs>` → read frames → deframe ISO-TP → decode
   bytes → **publish**:
   - push one `SampleFrame` (one `f64` per column + monotonic timestamp)
     and its column layout into a bounded channel (8192 frames),
   - atomically swap a latest-values `ArcSwap<ParamSnapshot>` (current
     decoded values + freshness) for gauges/chat/MCP reads.
   The comms thread **never blocks on UI, MCP, or disk.** When the
   channel is full the new frame is dropped (counted, surfaced in status bar as `drops: N`).
2. **UI thread (eframe)** — every repaint (~16 ms): `ArcSwap::load` for
   gauges/param table. The strip chart reads the shared in-memory history
   under a short lock that the comms thread never takes, so a UI stall
   (window drag, resize, huge repaint) has no effect on the bus.
3. **Fan-out and CSV writer threads** — the fan-out thread is the only
   consumer of the sample channel. It appends to the history and forwards
   frames to the active CSV take, whose own thread writes the rows.
4. **MCP server thread** — JSON-RPC 2.0. Read-only tools serve from
   snapshots/ring (no bus round-trip). Action tools enqueue a `Command` on
   a bounded mpsc consumed by CommsWorker; completion results return on a
   per-command oneshot or via events. Server never blocks the bus beyond
   enqueue.
5. **AI agent thread** — owns the chat conversation. Calls the configured
   model over HTTPS; executes returned tool calls against the **same tool
   registry** the MCP server uses (in-proc), then loops until the model
   stops calling tools. HTTP latency is isolated on this thread.
6. **LiveTuneEngine** — not a thread; a state object owned by
   CommsWorker (ports `MerpModLiveTune`: 8-byte header + ROM/RAM header
   arrays + table data, `get_modified_bytes` diff, force-deactivate write
   sequencing, chunked `B0` writes ≤ 246 bytes with read-back verify and
   3-retry policy). UI/agents send `TuneMsg` (stage alloc/activate, edit
   cell, apply) over the command channel.

Channel inventory:
- `mpsc<Command>` → CommsWorker (bounded, 256)
- bounded `SchemaSample` channel → fan-out thread → shared history (UI,
  MCP `read_log_window`) and the active CSV take
- `ArcSwap<ParamSnapshot>`, `ArcSwap<WorkerStatus>`, `ArcSwap<TuneSnapshot>`
- `mpsc<ChatEvent>` ← AI thread → UI

Performance budgets: bus poll cycle ≤ 35 ms per cycle (idle 850–4300 rpm
drive cycle @ 30 Hz); UI paint < 16 ms with 600 s replay; CSV write
decoupled (never on comms thread); no `Mutex` held across I/O.

Live OpenPort polling has no fixed Hz cap: the worker sends one request
at a time as replies arrive. On Windows the OpenPort transport uses
overlapped serial I/O by default. Set `RLIVETUNER_OPENPORT_LEGACY=1` before
launching to use the original timed-polling transport instead. The worker
requests 1 ms timer resolution while logging with OpenPort and releases it
when logging stops, the adapter detaches, or the worker exits. After ECU identification, the
first fast poll waits for a 100 ms settle interval if needed; steady-state
polls do not use that delay. Throughput depends on the selected parameters
and the ECU. Use the opt-in `live_polling_speed` bench test to measure
decoded sample rate and inter-sample gaps rather than relying on UI refresh.

---

## 4. Communication stack (carried from PyRRhic, verified on bench + mock)

### 4.1 PHY trait
```rust
pub trait Phy: Send {
    fn initialize(&mut self) -> Result<()>;
    fn terminate(&mut self);
    /// CAN-style: returns frames (id + payload). Raw K-Line streaming is a proposed extension.
    fn read(&mut self, num_msgs: usize, timeout_ms: u32) -> Vec<CanFrame>;
    fn write(&mut self, can_id: u32, payload: &[u8], timeout_ms: u32) -> Result<()>;
    fn clear_buffers(&mut self);
}
```

### 4.2 SSM over CAN (`SSM_CAN`)
- physical IDs: request `0x7E0`, ECU resp `0x7E8`, TCU resp `0x7E9`
- services: `0xAA` identify (45-byte caps), `0xA8 00` read-addresses
  (sub-func always 00 — RomRaider-proven), `0xA0 00` read-block (resp
  `E0 <addr:3> <data>`), `0xB0` write-block (`B0 addr3 count-1 data`,
  ack `F0 addr3 len`), `0xB8` write-address (ack `F8`), `0x27` security
- ISO-TP deframe handles all three shapes seen in the wild: SF-with-PCI
  (zero-padded), raw FF/CF with 4-byte CAN ID prefix (mock PHYs), and
  driver-reassembled PCI-stripped payloads; CF seq wraps mod 16; service
  bytes ≥ 0x40 / 0x7F never collide with PCI nibbles (unambiguous)
- `check_receive_buffer` normalizes: data-only payload; NAKs and F0/F8
  write-acks keep their service byte for the worker's state machine

### 4.3 SSM over K-Line (`SSM_ISO9141`) — proposed

Only the SD LogCfg generator offers `ssmk`. The desktop has no live
K-Line connection path. The proposed transport would use the following.

- header `80 <dest> F0 <len> <cmd> <data> <sum>`; resp validate
  `req_cmd ^ resp_cmd == 0x40`; interrupt = 8×FF + flush.

### 4.4 Security access (service 0x27)
- 16-round Feistel-style Denso transform (`calculate_key_from_seed` /
  inverse for round-trip tests); historical `a2tb000n_app` material at
  `0x61298` is retained for compatibility, but is NOT the native CAN table.
- A2TB000N CAN worker uses `KEYMAT_A2TB000N_CAN` (same values as
  `KEYMAT_SH705X_ALT`), matched to the flashed table at `0x63208` and
  verified by `67 02` plus an A8 read of unlock flag `FFFFAABE=1`.
- handshake: `27 01` → `67 01 seed[4]` → key → `27 02 key[4]` → `67 02`.
  On seed-request NRC `0x22` only, enter `10 43` (require exact `50 43`),
  then retry the seed ONCE. Never session-retry a key rejection or seed
  lockout/invalid-key codes. Session gates remain ECU-enforced.
- Opt-in hardware test: `RLIVETUNER_BENCH_UNLOCK=1 cargo test -p rt-comms
  --test live_unlock_only -- --ignored --nocapture`; requires exclusive
  stationary bench access, performs no calibration-RAM/flash writes.
- worker policy: unlock lazily once per session; on write NAK code 0x33
  (securityAccessDenied)/0x35 re-arm and retry the same chunk ≤ 3×

### 4.5 OpenportCOM phy (native, no DLL) — port of the Python module
This is the entire OpenPort 2.0 workstream carried over:
- USB CDC-ACM COM port, VID `0x0403` PID `0xCC4D` discovery
  (`serialport` crate enumerates; match on `VID_0403&PID_CC4D`), env
  override `RLIVETUNER_OPENPORT_PORT="COM8"` or `"Name|COM8"`
- AT command engine: `at<verb><proto> args <seq>\r\n [binary]` →
  `ar<type> … <seq>\r\n`; seq matched as suffix, stale seqs dropped
- verbs implemented: `ati` (must be CRLF-terminated — bare `ati` gloms
  onto next command: bench finding), `ato/atc/ata` (channel), `ats/atg`
  (SET/GET_CONFIG), `atf/atk` (filters), `att` (transmit with
  `budget_us` ≥ 100000 and host timeout `budget+0.7 s` — empty bus takes
  ~1.2 s to expire budget, host must out-wait it), `atm/atn` (periodic),
  `atr` (analog pin read: pin 16 = VBAT)
- RX binary records: `'a' 'r' <proto-digit> <len> <RxStatus> <ts:4BE>
  <id:4BE> <data>`; `len` counts bytes after itself; status `& 0x30`
  (tx-indication / loopback echo, lands on ch5 even when configured on
  ch6) filtered out
- parser desync resync: drop-one-byte until `ar` magic (bisak §9.1)
- channel state persists across serial reconnects: `ato` → ERR 20 →
  `ata` + retry
- `ERR_INVALID_MSG` (10) on write → one-shot recovery: CRLF flush +
  clear bufs + `atz` + channel/filter rebuild + retry
- ISO15765 (ch6) class: `ato6 0 500000 0`, `ats6 30 0`, `ats6 31 0`
  (BS/STMIN, matching the genuine DLL's measured command stream),
  flow-control filter `atf6 3 64 4` + `[mask FFFFFFFF, pattern 0x7E8,
  flow 0x7E0]`, `att6 <len> 64 <budget>` — firmware owns ISO-TP framing,
  byte-identical to the `op20pt32.dll` reflash path
- Proposed ISO9141 channel: raw stream read, PASS filter `[00][00]`
- unit tests run against a scripted fake serial (port of the Python
  openport selftests incl. channel-in-use recovery and ERR_INVALID_MSG
  recovery) + optional live-cable bench test gated behind an env var

### 4.6 MockDriver (in-process ECU emulator)
Faithful port of `MockSSMECUCan` + `MockCANDevice` (raw ISO-TP frames):
- ecu_id `52125a5007` + 45-byte capabilities block
- RAM-tune window `0xFFB124..0xFFBF90` (MeRpMoD E1969 layout), writable
  only there; security-gated writes with optional TTL lockout
- dynamic drive-cycle physics model (idle → WOT → boost cruise → lift
  → idle on a 36 s cycle, 100 ms sim tick, ±1 LSB noise, deterministic
  seed 0xC0BB): P-addr base-log bytes (CLT, MAP, RPM×4, SPEED, IAT,
  TPS, VOLTS, VVT, OCV, throttle motor) + 4-byte big-endian float RAM
  variables (IAM, AF learning, boost error, target boost, inj pw, wgt
  duty, …)
- slow "adaptation drift" in the tune window (3 bytes / 0.5 s) suppressed
  2.5 s after any tuner write so verify cycles stay race-free
- DTC bit injection hook, fixed seed `1337c0de` for reproducible
  security tests

---

## 5. Data & definitions model

- **DataType:** bit0..bit7 (switch/DTC bits), u8/u16/u32, i8/i16/i32,
  f32 (big-endian on the wire), sizes as PyRRhic `_dtype_size_map`
- **Parameter:** id, name, `Addresses` (byte-index in the 0x00–0xFF log
  window for base-log params, or full ECU address for RAM floats),
  dtype, units, scale/offset/formula (`x*0.0193`, `x-40`, …), user level
- **Switch:** addr + bit → boolean; **DTC:** identifier, name,
  `TempAddr`/`MemAddr`/`Bit`, current/stored active, console-style
  transition logging
- **Definitions source:** subset of RomRaider/EcuFlash XML logger defs
  (`quick-xml`): `<definition>` per parameter with `byte`/`bit`,
  `url`-style address, units + formula; plus a **built-in default set**
  matching the simulator's P_*/E_* addresses so the app is useful out of
  the box with the mock driver (52125A5007-flavored)
- **ROM defs (editor/tune):** ECUFlash/RomRaider table defs. Source of
  truth is the **defs repo folder** (eg MerpMod
  `SubaruDefs\ECUFlash\subaru standard`), not a single XML:
  `load_defs(path)` accepts a directory (recursive `*.xml` scan) or one
  file. `<rom base=… include=…>` chains are merged ancestor→descendant,
  last-wins per node key; base defs for each ROM live in its own
  `rombase/` XML, MeRp overrides reference them via `base=`.
  `DefStore::match_rom(rom)` then scores candidate blocks against the
  ROM's internal id token (eg `A2TB000N`, found past the XML header) and
  prefers the block with the most complete+fitting tables (A2TB000N:
  355/1371 editable).
  - **Table node:** kind D1/D2/D3, `storagetype` dtype, size `sizex`×
    `sizey` (override `elements=` on an axis child wins over the base),
    1..4 named scalings (`expr` engineering + `to_byte` inverse),
    category, address.
  - **Axis children** are identified by `type="X Axis"/"Y Axis"` **or**
    — ECU-file override form, which carries `address=`/`elements=`
    instead of `type=` — by name-matching the base def's axis
    (`<table name="Engine Speed" …/>`), with X-then-Y position fallback.
  - **Static Y axes** supply row labels and cell counts. Static labels do
    not qualify a table for RAM redirection. Named switches use their full
    encoded width. Non-finite edits and invalid inverse conversions are rejected.
  - **Implicit axis layout:** ECUFlash physical order is
    `[X axis][Y axis][cells]`; when a def omits axis addresses the axis
    arrays are anchored *backwards* from the table address (axes
    immediately before the cells), never after them. Single-row /
    vertical D2 lists get one axis array directly before the cells.
  - **RomDoc:** loads Intel-HEX or binary (origin-tracked), keeps a
    pristine `orig` snapshot at load (revert = byte-restore of a
    table's cells+axes span; re-snapshot via `after_load()` only after
    bank-window rebasing), tracks edited cell offsets, saves back in
    the source format (`save_as`).

## 6. Live tune (MerpMod RAM tune)

The comms worker selects the RAM window from the running image, not the open
ECUFlash definition or the SSM logger ID. It uses A8 to verify the calibration
ID, B7 dispatch pointer and the writer's two linked window bounds. Supported
profiles are A2TBAM16 `[0xFFB124, 0xFFBF90)` or, in newer builds,
`[0xFFB124, 0xFFBF00)`, and A2UIAM16
`[0xFFB974, 0xFFBD00)` or, in newer builds, `[0xFFAEC4, 0xFFBF00)`. For any
other ROM, the B7 dispatch entry comes from the hooks of a patch file used on
this PC, and the window from the handler, whose code must have the reviewed
SHA-256. Unknown or default-off images do not fall back to an
A2TB window. The profile check is repeated before a B7 push.
Before RAM commands, RAM-to-ROM copies and Tune Assist proposals, the ECU must
also be known to run the open ROM. One A8 request reads the internal ID and the
OEM checksum at `0xFFB88`. The checksum is compared with the value computed
from the open image as it was opened or saved in this session, not the value
stored in the file: edited files keep an old one until a write corrects it.
The same ID with another checksum is another revision and is refused; only the
user can accept it, in the Editor, until the ROM is closed. Images without the
record `00002000 000FFAF7` at `0xFFB80`, or not loaded at address 0, are
matched by ID alone, and the Editor says so. Each check when an ECU connects
or a ROM opens writes the file, both checksums and the result to the app log.
The checksum is a 32-bit sum over `0x2000..=0xFFAF7`: it tells revisions apart
but proves no byte-for-byte match.
`ramtune_disable` needs no match, since going back to ROM is safe on any ECU.
Initial, refresh, and recovery pulls all request at most 56 addresses per
A8 transaction. On CAN/OpenPort the legacy 82-address request can time out
without returning a short reply to adapt to.
Initial and refresh pulls read the directory first, then only the allocated
prefix when registered table sizes and RAM pointers validate. A populated
directory is checked again before publishing the snapshot, including after
full fallback and recovery reads. Unrecognized or noncanonical layouts
are not writable and do not expose live table data until validated. The
unread tail is unknown, not zero. A new allocation reads only the additional
destination bytes it needs and rechecks the existing directory before B7.
Free bytes beyond the old and new table layouts are left untouched.
RAM-to-ROM copy and commit require their own refresh to succeed unless
the caller explicitly opts in to using a cached snapshot.

Port of `MerpModLiveTune`: header layout (u32 offset-of-last-header,
u32 num_tables, ROM-header array, RAM-header array with `0xFF000000`
active bit, concatenated table data), `stage_allocation` /
`stage_activation` (pending model), `get_modified_bytes` diffing with
force-deactivate during non-final writes, FINALIZE_WRITE detection,
chunking (≤ 56 B per contiguous `B7` write), `A8` readback, and
`verify_write` state advance. For the verified A2TBAM16 profile, edits
to tables whose allocation layout is unchanged can verify multiple
acknowledged B7 writes with one A8 request (up to 64 exact changed byte
addresses, no gaps). Deactivation verifies before data writes, and
reactivation waits for all data to verify. Registry changes, activation-only
pushes and other profiles keep per-write verification. A failed push
requires a fresh window pull before another edit or activation; the pull
replaces the unverified staged state rather than replaying it. The
Editor tab shows live-tune state per table (loaded-to-RAM spinner,
in-RAM/running indicators, `ramtune_status`
ready/unsupported/other_revision/mismatch per connected ECU). Its ECU patch catalog & RAM window panel shows the
allocated/active/pending table tree and verified remaining space. An
unknown extent or uncertain write makes remaining space unknown, not
zero. Select an adopted table to use the existing table-scoped controls.

---

## 7. AI-first design

### 7.1 Tool registry (single source of truth)
One `ToolRegistry` in `rt-agent`; every tool is a typed
(name, JSON-schema args, handler) triple. **Read tools** (snapshot/ring
backed, always allowed): `list_interfaces`, `worker_status`,
`list_parameters`, `get_parameter(name)`, `read_log_window(seconds)`,
`log_stats`, `list_dtcs`, `ecu_patch_catalog`, `tune_state`, `session_summary`,
`open_rom(rom_path, defs_path)` (defs path = repo folder or single XML;
local files only), `list_rom_tables`, `get_rom_table(name, scale_idx)`
(decoded axes + engineering cells).
**Action tools** (policy-gated, audited): `edit_map_cell(name, x, y,
value)` + `revert_map_table(name)` + `save_rom(path?)` +
`close_rom` (ROM edits are in-memory until saved; `open_rom` and `close_rom`
refuse to drop unsaved ones without `discard_unsaved`), `start_logging`,
`stop_logging`, `set_param_enabled`, `security_unlock`,
`set_recording`; MerpMod RAM live-tune: `ramtune_load_table(name)`
(register + allocate a defs table into an ECU RAM slot),
`ramtune_enable/disable(name)` (run from RAM / back to ROM),
`ramtune_release(name)`, `ramtune_pull` (re-read the window; adopts
tables the ECU still holds from earlier sessions — RAM_PERSIST),
`edit_map_cells(name, op, target, rect|cells, value?, scale_idx?)` —
batch op over a selection (set/add/multiply/increment/decrement/
increment_raw/decrement_raw/revert/interp_horizontal/interp_vertical/
interp_2d); target "rom" (default; a copy loaded in ECU RAM is not
changed) or "ram" (patches only the ECU staged copy). Except for
`ramtune_disable`, RAM copies count as the open ROM's only if the ECU is
known to run that ROM; the map windows show no others,
`copy_ram_table_to_rom(name, pull?, wait_ms?)` — single-op per-table
RAM→ROM bake (counterpart of `commit_live_tune_to_rom`), and
`connect(driver)` — attach a comms adapter/PHY (mock | openport) and
open the ECU link; only one adapter is ever attached (connecting swaps
any live one out, dropping its security + RAM-tune state) — and
`disconnect()` — detach it again (PHY closed, polling pauses even if
Start was on).
**Additional registry tools** — beyond the tools named above, the
registry also carries: logging-profile tools (`list_logging_params`,
`list/save/apply/delete_logging_profile`), `edit_map_axis` (edit one X/Y
breakpoint), `ramtune_sync` (compare the ECU's ROM ID and checksum with the
open ROM, status `revision_mismatch` if only the checksum differs, then probe +
adopt every table already in ECU RAM), `read_csv_log` (OpenPort-shaped
CSV: duration, per-column min/max/mean, windowed downsampled rows), the
vehicle-store tools (`list_vehicles`, `get_vehicle`, `create_vehicle`,
`update_vehicle`, `file_log_to_vehicle` — identity gates enforced the
same as the UI), and the OpenPort SD tools (`list_logcfg_params`,
`generate_logcfg`, `save_logcfg`). All follow the same
schema-generated policy: `action: false` read-only, `action: true`
policy-gated + audited.
Physical image reads use `backup_ecu_flash`. Planned: `set_log_definition` plus tools per
roadmap feature in §13 as it ships (per §7.1 policy, AI/MCP parity is
part of "done").
**Policy:** `ReadOnly` | `Confirm` (default: every action tool requires a
user confirmation card in the UI before execution) | `Unattended` (opt-in
per-session). Every action-tool execution appends an audit record
(jsonl, timestamp, caller=agent|ui, args, result) to
`%APPDATA%/RLiveTuner/audit.jsonl`.

### 7.1.1 Editor tuning workflow

1. On a supported physical connection, offer a fresh read into the Editor,
   a file from disk or deferral. Never start ECU traffic from the prompt.
   Suggest a timestamped backup in the open vehicle’s `roms/` folder or `unfiled/roms/` when no vehicle is open. Read completion opens
   the backup with configured definitions when there are no outstanding
   edits. Otherwise retain the path for explicit opening. Prompt for a key
   cycle and reconnect to the same ECU before live discovery.
2. Match the ROM to the connected ECU. An identity mismatch or failed
   probe blocks guided write preparation. A matching ECU without a verified
   RAM window, or with another revision of the same calibration ID (§6), uses
   standard reflash editing.
3. For live tuning, finish RAM work and stop logging. Pull the current
   window, reject pending or unmapped tables and copy allocated cell blocks
   into the editor image. Keep ROM-side edits outside those blocks. Warn
   about RAM loss on power interruption, disconnect and application exit.
4. Save a numbered binary revision in the vehicle’s `roms/` folder with exclusive creation. Without a vehicle, save beside the source.
   Preserve the original backup. Stage the path and SHA-256 for review.
   A change of connection, editor image or live bytes requires a fresh
   review. The final write always requires the existing separate confirmation.
5. **Flash and verify (§§13–14).** The supported profile has in-app backup,
   dry-run, checksum correction, block CRC comparison and full byte readback
   against the checksum-corrected image before restart. This includes all
   calibration bytes, not an independent proof of table definitions or boot.

### 7.2 MCP server

- Implemented in [mcp.rs](crates/rt-agent/src/mcp.rs) as line-delimited
  JSON-RPC 2.0 over loopback TCP. Default port 7381, configurable through
  `RLIVETUNER_MCP_PORT`. Check the displayed port if the default is busy.
- Supports `initialize`, `tools/list`, `tools/call` and `ping`. Notifications
  receive no replies. Tool schemas come from the shared registry.
- Proposed extensions include client-spawned stdio and outbound `log/alert`
  notifications for faults, dropped samples and communication failures.

### 7.3 In-app chat panel

- The collapsible left AI pane holds session chat and approval cards.
  Ordinary chat uses OpenAI-compatible completions and the shared registry.
  Replies appear after completion. Streaming text remains open.
- [Provider configuration](crates/rt-agent/src/provider.rs) reads base URL
  and model from environment or app configuration. The key comes only from
  `RLIVETUNER_AI_KEY`. Temperature (0.2) and tool rounds (6) are fixed.
  User controls and OS credential-store integration remain open.
- Chat gets interface, protocol, ECU ID and policy context and can request
  log windows. Comparison narration and Tune Assist explanations are
  available. The latter sends a frozen summary on explicit Send, with no
  tools, chat history or raw frames. A generic one-click anomaly report
  with sampled frames remains outside these workflows.

### 7.4 AI-assisted configuration

Logger → Setup drafts profile requests. Chat can list interfaces, inspect
the connected ECU and apply named profiles under the active policy. An
end-to-end coach for interface, protocol and definition selection, and the
`set_log_definition` tool, remain open.

---

## 8. UI (VSCode-style, dark, single window)

Layout: ActivityBar (left, icon rail) · collapsible left AI chat pane
(agent policy, confirm cards, chat) · **Tabbed editor area** (Vehicles |
Logger | Telemetry | Editor | Diagnostics | SD LogCfg; Logger tab carries the param
list as its own nested left panel, not a global sidebar; live RAM
tuning surfaces **inside the Editor tab** — per-table RAM-view toggle,
load/enable/pull status in the map headers — there is no standalone
Tune tab) · status bar (Connect, Start, Record and Add marker at the same
place on every tab, connection,
protocol, poll Hz, drops, sample-rate, model name). Theme = VSCode Dark+ palette
(`#1e1e1e` bg, `#252526` side, `#333333` tabs, `#007acc` accent,
`#cccccc` fg). "Opening maps opens new windows" → egui multi-viewport:
each ROM table opens a native OS window (editable grid + scale/offset
preview). On Windows, the main window and map windows center on their
monitor’s usable desktop at launch, accounting for borders, DPI, the taskbar
and the initial map auto-fit. Moving a window later does not re-center it.
Logger has a channel list, profile picker and three views. **Live** shows
gauges, **Setup** configures markers, widebands and profile requests, and
**Tune Assist** reviews evidence and proposed changes. Trial status and
**Revert now** remain visible across main tabs during monitoring.
Each row offers Poll
and, where the connected ECU supports it, Push at 20 or 100 Hz; each source
has one color everywhere. Choosing a source means collect+record, never
graph. Named logging profiles keep both the channels and their Push rates.
**Telemetry tab (implemented)** owns all graphing, in three views that share
one set of graphs: **Live**, **Log file** and **Compare**. The list shows
only logged channels (or the file's non-empty columns); clicking a row
toggles its graph and All/None act on the list. A graph holds up to three
channels of the same unit on one axis. Channels with a single value are
listed as "Not changing" instead of graphed. Pointing at a graph reads every
channel at that time. The visible window is 5 to 60 s. Live keeps the last
two minutes per channel at any rate; **Pause** shows a copy of it while
logging continues. Reducing samples for the screen keeps each step's lowest
and highest value, so short spikes stay visible, and lines break at gaps
over 1 s. The timeline above the graphs shows a bucketed activity overview
(combined min/max-normalized signal per bucket; knock-event buckets red —
knock *correction* never forces red) and moves the window on click or drag.
Named graph sets are saved in `graph_layouts.json` in the store. Editor tab (implemented): ROM path + defs path (repo
folder or single XML; file & folder pickers) → Open ROM → filterable
table list. A single click opens or focuses the table’s own window. The
main Editor never renders table cells. Maps of at least 2×2 cells offer a
read-only 3D surface with drag rotation, scroll zoom and hover inspection.
The surface shares the grid's scaling, heat range and ROM/RAM source.
Clicking a cell selects its engineering
value for replacement. Drafts survive repaints; Enter, Tab or click-away commits,
and Escape cancels. Shift+click extends the selection rectangle; a
toolbar above the grid runs selection ops: Revert, Inc/Dec, Inc/Dec
(raw), value field + Set/Add/Mul, Interp ↔/↕/2D, Trace (map tracing:
cursor cell follows the live axis params from the logger; ▲▼ or arrow
keys nudge by step). Grid view toggles per table between the ROM image
and the ECU's live RAM copy when the table is loaded in the RAM
live-tune window; RAM-view edits stage straight to the ECU, and
"Copy RAM → ROM" bakes them into the ROM model in one click. Axis
headers are editable too, with a dropdown for alternate scalings. Initial
sizing is capped to the work area. Maximize, restore and manual resize
remain under OS control. Horizontal and vertical scrollbars appear as
needed rather than squeezing cells to fit.
`Ctrl/Cmd+S` saves the open ROM from anywhere; **Save ROM / Save as… /
Capture RAM to file appear at the top of the Editor tab** (one place, not
repeated on every map grid). The status bar carries the **adapter
picker** (mock built-in ECU sim | Tactrix Openport 2.0) with a
**Connect/Disconnect toggle**: nothing — not even the mock — is
connected at startup; Connect attaches the picked driver and opens the
ECU link (`connect` tool), Disconnect closes it (`disconnect` tool),
and only one adapter is attached at a time. Logging also never
auto-starts — the worker idles until the user hits Start, and Start
alone can never touch a bus (state NO_ADAPTER until Connect). Command palette (`Ctrl+Shift+P`), settings
pane (interface, protocol, baud, defs path, policy mode, AI provider).
Config: `%APPDATA%/RLiveTuner/config.json` (serde; `ai` block carries
`base_url`/`model`, never keys), sessions dir for
CSVs.

`read_ram_block` is a separate MCP/copilot diagnostic command: one 1–64 byte
app-mode A8 snapshot using the existing worker link. It works on A2TB000N
(`52125A5007`) and on any ECU whose dynamic RAM tuning is verified on the
current connection. `expected_ecu_id` must name the connected ECU. It accepts canonical 24-bit/full on-chip RAM addresses,
excludes flash and I/O registers, and never unlocks or writes. Live bus
access is policy-gated; multiple A8 replies do not form an atomic snapshot.

### 8.1 ROM / tune manager (`Vehicles` tab) — implemented

First tab in the rail (**Vehicles** | Logger | Editor). Purpose: keep a
per-vehicle history — every ROM revision and every log produced with
this software, plus the vehicle record itself.

The app **starts on Vehicles** even with a remembered vehicle.
`--tab` overrides this default. OpenPort 2.0 is preselected when discovered,
otherwise mock is selected. `--driver` takes priority. The adapter stays
disconnected until the user presses Connect. Create a vehicle (make/model/
year, optional owner + VIN + mileage) or click one in the list on the
left (its search also matches owner and VIN). The vehicle opens on the
right with **Tunes**, **Logs** and **Details**; every tune/log
filed afterwards belongs to that vehicle. The open vehicle id persists
as `manager.last_vehicle` in config.json and is restored next launch.

Store root is configurable (`manager.root` in config.json; **Change…**
at the bottom of the tab picks a folder and reopens the store; env override
`RLIVETUNER_MANAGER_ROOT`), defaulting to
`%USERPROFILE%\Documents\RLiveTuner\Manager`. Plain directory tree,
human-editable JSON, no database (rt-core `tunestore`):

```text
<root>/vehicles/<vehicle-id>/
    vehicle.json   make/model/year/owner/rom_id/ecu_id/VIN/mileage/
                   mods[]/notes + ids
    tunes.json     ROM revision records
    logs.json      log records
    roms/          revisions (<rev-id><ext>), ECU backups, tuned images
    logs/          one copy per log file
    dtc-reports/   flash-write-evidence/   diagnostic and write reports
    wideband.json  wideband-analysis.json  marker-trigger.json   settings
    logcfg.txt     last SD card setup saved with the vehicle open
```

**One folder per vehicle.** Copying that directory exports the vehicle
(**Open vehicle folder**). While a vehicle is open: `save_rom` to a path
outside the store leaves a copy (ROM ID gate applies), `flash_ecu_image`
keeps the source image after a completed write, `save_logcfg` keeps a
copy, and recordings started by an agent or ended by closing the app are
filed like any other. A failed copy is reported and never fails the
operation. Takes refused by the identity gates stay in `sessions/`. Reads
with no vehicle open go to `unfiled/`.

**Every image in `roms/` has a record**, so each can carry notes. The
Vehicles tab adds missing records once a second (`Store::index_tunes`) and
never changes existing ones. Importing a file that already lies there brings
its record up to date with the bytes it has now. A new record has no `rom_id` unless the
Editor's definitions supplied it, and origin `file` unless the writer or an
exact app-made name establishes `read` or `save`.

Tunes: **Import file…** (file dialog), **Read ECU and save** (full ROM
backup, opened and filed) or **Save open ROM here** (writes the Editor's current ROM — edits included —
through `save_rom` into a staging file, then files it). Every revision
carries label, notes, origin (`import`/`save`/`read`/`flash`/`file`), size, source path and a
**sha256**; importing identical bytes is refused as a duplicate of an existing
revision, so a filed revision is always provable against what was
flashed. Rows: **Open** (loads the stored copy, jumps to the Editor
tab), **Compare** (with the tune before it), **Notes** (name and multi-line
notes, edited in the row) and a **…** menu: show file, delete (second click
confirms).

Logs: finished recordings are filed automatically when the ECU matches;
**Import log…** adds others. Copies are stored under `logs/`. Rows: **View**
(Telemetry), **Compare** and a **…** menu: edit note, show file, delete.

Vehicle metadata (VIN, mileage, mods one-per-line, notes, ROM ID,
ECU ID) edits under **Details** at any time; **Save** persists (ids are
upper-cased on save). Unsaved changes block switching vehicles.

**Identity & filing gates:** a vehicle carries two identity tokens.
`ecu_id` is filled **automatically on first connect** — when the worker
identifies an ECU on the bus ($AA identify) while that vehicle page is
open, the id is added to the vehicle definition (shown green
while it matches the connection, red if a *different* ECU is connected). `rom_id` is the calibration token the
vehicle's ROM declares (defs `id_string`, e.g. A2TB000N); it is typed
manually under Details or set immediately — no draft — with
the **Use open ROM's ID** button when the Editor holds an identified
ROM. First-filing bootstrap: when a vehicle has no `rom_id` yet and an
identified ROM is filed (import, archive or the copy of a `save_rom`), that file's calibration
id is **adopted into the vehicle definition** (mirrors ecu_id
auto-adoption on first connect); the success note says so. Once set,
mismatches are refused. ECU backups and images written to the ECU are kept
on the ECU match alone. Otherwise filing a ROM revision requires the file's internal id
(`DefStore::rom_id_of`) to **match** the vehicle's `rom_id`, and filing
a log requires the ECU identified on the bus at filing time to
**match** the vehicle's `ecu_id`. Each stored revision/log records the
id it was filed under (`rom_id`/`ecu_id`) as provenance. Refusals
render **red** in the manager note line (not muted) so a blocked
filing is never mistaken for a no-op.

### Patching tab and patch commands

`rt_core::patching` replaces SharpTune: S-record patches, the MerpMod
metadata, original content ("baselines"), definitions and target headers.
The Patching tab applies and removes patches and remembers the definitions.
Builds are command line only: `rommod` and `ecumaptool` of the same program
(`patch_cli.rs`, handled before logging and the window start).

- **No questions.** The definitions folder and the two RomRaider base files
  come from the command line, else from `patching` in `config.json`
  (`defs_root`, `logger_base`, `ecu_base`). A missing choice is an error that
  lists the possible files.
- **Nothing is half done.** A build is checked and finished in memory,
  including removal of the patch, before the first file is written. The ROM
  is written last.
- **Same output.** For real MerpMod builds, ROM, patch and definitions equal
  SharpTune's byte for byte. The flash writer corrects the checksum, not this.

See [the guide](docs/guide/patching.md).

## 9. Logging & artifacts
[CSV recording](crates/rt-comms/src/worker/log_csv.rs) uses OpenPort-style
`sample,time` followed by channel columns. The row index starts at one.
Time is elapsed seconds with millisecond precision. Missing values are
empty. Recorded takes include the final `__rlivetuner_marker` column.
The writer flushes every 300 rows and at completion. Application logs
use `%APPDATA%\RLiveTuner\logs\rt-app-<unix-seconds>.log`.

## 10. Testing strategy (mirrors PyRRhic practice)
1. unit: security round-trip + known vectors (seed `1337c0de` → key
   computed from Python reference, hardcoded); ISO-TP all 3 frame
   shapes; SSM packet build/checksum; dtype decode; MerpMod header
   encode/diff
2. Openport AT engine vs scripted fake serial: identify, channel-in-use
   recovery, ERR_INVALID_MSG recovery, RX record parse + echo filter,
   seq matching, budget math
3. integration: SSM_CAN client ↔ MockDriver through the mock CAN phy —
   identify, logging poll rate, staged param re-config, NAK handling,
   full security + write + verify
4. threading: comms keeps nominal Hz while a consumer stalls 500 ms;
   ring drop accounting
5. tool registry + MCP: JSON-RPC handshake, tools/list, read tool calls
   against snapshots; policy gate blocks action tools in Confirm mode
   (auto-confirm test)
6. app smoke: `cargo run -- --driver mock` launches (adapter preset in
   the combo, nothing connected), `connect` tool + Start run the mock,
   params animate, screenshots captured → vision-checked (desktop box)
7. defs harness (`-p rt-core --test defs_dump`): load the whole defs
   repo, match A2TB000N, decode every complete table against the real
   .hex and sanity-check (all spans fit the image, axes monotonic,
   values finite/physically plausible) — catches def-parsing
   regressions (axis anchoring, chain merges, element overrides)
8. ROM tool loop e2e (`-p rt-agent --test rom_tools`): the exact
   open_rom → list_rom_tables → get_rom_table → edit_map_cell
   (agent-call queued under Confirm; ui-call applied) → save_rom
   (byte-diff on disk) → revert_map_table → close_rom sequence
   against the real ROM + defs repo; skipped if local files absent
9. Live-tune commit e2e (same harness): load+enable a real defs table
   on the mock ECU, tune a cell live, reconnect (ROM model reloaded
   from the untouched file), `commit_live_tune_to_rom` must bake the
   ECU's RAM bytes into the model, `save_rom` a new file that reopens
   with the tuned value — the §7.1.1 live-tune workflow in one test

## 11. Licensing and distribution
The desktop program is an AGPL-3.0-or-later adaptation of PyRRhic. FastECU-derived portions retain GPL terms. See [third-party notices](THIRD_PARTY.md) and [release review](docs/license-review.md). The desktop export includes eight [Subaru flash kernels and corresponding source](crates/rt-comms/kernels/PROVENANCE.md). The SH7058 ISO 15765 build only reads, and the SH7058 and SH7055 K-Line builds read and write (§14.9). The other five entries are references. CAN writes use the separate external build. The export excludes MerpMod firmware, vehicle ROMs, patches, external definition packs and the expanded TSV.

## 12. Milestones

This snapshot covers the local `AIClosedLoop` branch. The workspace run
for the code in `a38a291` (GitHub checkout `442d91f`) passed 379 tests with 30 ignored. Formatting and strict
workspace Clippy passed. Ignored tests give no acceptance evidence.
Physical results below apply only to the named hardware and builds.

| Milestone | Implemented | Remaining work |
|---|---|---|
| M0 · Foundation | Rust workspace, mock tests and CI | Keep hardware and private-fixture checks separate |
| M1 · Communications | SSM CAN, OpenPort, mock, security and CSV | Live K-Line (§4.3) |
| M2 · Desktop | Logger, Telemetry, gauges, diagnostics and status | External CAN sensors and switch-controlled recording |
| M3 · Editor and live tuning | Native map windows, RAM controls, verified writes, RAM capture and the Editor RAM tree (§13.1 item 9) | Broader firmware coverage |
| M4 · Agent | Shared registry, localhost MCP, approvals and audit | Stdio, outbound alerts and logger definition selection |
| M5 · Copilot | Chat, profile requests, comparison narration and Tune Assist summaries | Streaming replies, provider controls and guided setup |
| M6 · Vehicles | SHA-256 tune revisions, identity checks and automatic log filing | Record the exact definition revision with each tune |
| M7 · Flash | Supported SH7058 backup, differential write, checksum repair and resident readback | Complete simulation, independent checks and recovery qualification (§14) |

The current registry contains 79 tools (69 in the [catalog](crates/rt-agent/src/registry/catalog.rs),
five diagnostic tools and five Tune Assist tools). Use `tools/list` for
the running build.

## 13. Feature roadmap (prioritized)

The numbering preserves the original list from `ebab49e`. Host status
describes what is present in this checkout. The final column records
qualification limits and extensions separately. Branch work is not a
claim of publication or hardware acceptance.

### 13.1 Host-side top 10 — implementation ledger

| # | Feature | Host status | Evidence or outstanding work |
|---|---|---|---|
| 1 | Enhanced diagnostics | Implemented | A2TB000N acknowledged a general ECM clear. Individual learning changes remain unmeasured. Selective adaptation clearing is mock-only. |
| 2 | Push v2 | Implemented | 60-entry A2TBAM16 catalog. Broader catalogs and ECU buffering remain open. |
| 3 | Session comparison | Implemented | Pull pairing is heuristic. |
| 4 | Closed-loop tuning assist | Experimental on AIClosedLoop | Simulation only. Physical routing, monitoring and recovery tests required. |
| 5 | ROM and definition comparison | Implemented | Preflight verifies selected tables or spans. Revision metadata lacks definition history. |
| 6 | Event markers | Implemented | Switches can mark events. Switch-controlled recording remains open. |
| 7 | Independent sensor acquisition | Implemented | Serial and ECU source comparison tested in simulation. Physical controller, voltage and timing checks remain open. |
| 8 | Dashboard and alarms | Implemented | Local gauges only. See freshness limits below. |
| 9 | Patch catalog and live manager | Implemented | Four signatures verified on A2TBAM16 with OpenPort (`rt-app-1797140398.log`, 2026-12-13 05:40:04 UTC). Other linked builds need verification. |
| 10 | Backup, write and checksum | Implemented | Resident readback and reconnect passed on A2TB000N. Independent comparison and recovery drill outstanding. |

All ten have host workflows on this branch. Tune Assist remains experimental.
Firmware work and additional application features are tracked separately below.

1. **Vehicle active DTC scans; stored diagnostics (simulated and experimental OBD).**
   Diagnostics → **Scan DTCs** requires an open saved vehicle and a connected,
   identified ECU matching its saved ECU ID. The optional odometer entry is
   whole US miles. The worker reads fresh temporary SSM DTC bits via A8 using
   the ECU-matched SSM logger catalog; there is no dependency on Logger samples.
   One worker command reads active and stored faults plus available freeze
   frames and files one vehicle report in `dtc-reports/`. Incomplete active
   reads fail the scan. A failed/unsupported stored read is explicitly marked
   unavailable, never empty. Older reports preserve their active-only scope.
   Each code appears once, marked Active, Stored or Active + stored; the
   history count uses that same union. Clearing stored faults is a separate
   confirmed action that never modifies archived reports.
   The tab lists only the selected vehicle’s reports by month, newest first,
   beside the open report with mileage, ECU, scan source (including
   simulation), and codes with their descriptions. Each report is compared
   with the scan before it in time: New, Same and Gone. A scan without stored
   codes never proves that a code was absent. A report can be deleted in the
   UI after a second click; agents cannot delete reports. New reports retain
   the matched definitions offline; older reports use matching definitions when
   available. Changing vehicles closes the previous report.
   `get_dtc_history` reads reports and supplies the capture target;
   `capture_active_dtcs` uses that vehicle/connection scope and is policy-gated
   for agents. `list_dtcs` still only returns the Logger cache.

   **Standalone diagnostic tools are connection-scoped.** The UI has one scan and one history.
   `worker_status.stored_diagnostics` reports `mock`, `obd_experimental`,
   `disconnected` or `unsupported`. Pass current `expected_ecu_id` and
   `connection_epoch`. Changing vehicles drops displayed results and prompts.

   | Tool | Simulator | Experimental OpenPort, engine ID `52125A5007` |
   |---|---|---|
   | `read_stored_dtcs` | Fixture | SAE J1979 $03 confirmed emissions codes only |
   | `read_freeze_frames` | Fixture | $02 frame zero: trigger, rpm, coolant, speed; recheck trigger |
   | `clear_dtcs` | Removes codes and frames | $04 after zero RPM and speed; $03 readback, not frame verification |
   | `clear_adaptations` | Fuel/knock fixture | Disabled: no verified selective reset; never substitute a full memory clear |
   | `clear_ecm_memory` | Clears simulated faults, frames and learning | Experimental SSM general reset; requires separate human approval even unattended |

   No selective fuel/knock operation identified in Subaru Legacy 2008
   G2441GE, H4DOTC Clear Memory Mode (S048513a16). General reset follows
   RomRaider 275f5ef ISO15765 SSMProtocol, not an arbitrary write. Require
   exact echo, zero RPM and speed. No alternate writes or fallback on failure.
   An acknowledgment does not verify adaptation values. Previous generic
   write probes were rejected (4879843), but the specific ECM clear was
   acknowledged on 2026-12-12 at 22:42:19 CST (OpenPort, `52125A5007`,
   `rt-app-1797136914.log`). Reconnected at 22:43:03. This does not prove
   which learned values changed or establish selective reset support. After memory clearance turn ignition
   off, then wait at least ten seconds from next ignition on before starting.

   After a valid physical OBD clear acknowledgment the worker waits one second
   before verification. Only a timeout retries the stored-code read (250 ms
   apart, three attempts total, within the command deadline). Never retry
   the clear for a failed verification. Log attempts and remaining code count.

   Stop logging for physical operations. Eligibility does not guarantee PID
   support. Save evidence first; park, ignition on, engine off. Clearing can
   reset readiness, remove freeze data and affect learned values. Mutations
   require `confirm:true`; agent/MCP code clears also require human approval
   even in unattended mode. No claim of permanent-code removal, Subaru-specific
   memory coverage or selective adaptation resets. Bench 2026-12-12:
   combined report captured 132 active, 18 stored (all overlapping), frame
   P0123. After the one-second settle the first verification read succeeded
   with 11 stored codes. This confirms communications, not zero faults.
   Run `rt-comms --lib obd`, `rt-agent --test diagnostics` and `rt-app --lib
   diagnostics_ui` offline with `cargo test -p`.
2. **High-rate telemetry ingestion (Push v2).** The host no longer
   offers selectable Push v1 in Logger, MCP, or the copilot. The separate
   fixed `0x640`/`0x641` broadcasts are not subscribed to or logged by
   default; diagnostic decoding and historical CSV playback are unchanged.
   The A2TB000N/A2TBAM16 v2 selector uses a built-in list of 60
   ordinary logger signals (up to 18 at 100 Hz, or 12 with the older `0x82` beacon, and 48 at
   20 Hz, nominal).
   Logger shows one channel list. Each row has a Poll button and, when the
   connected ECU advertises a compatible catalog and the current definitions
   have an exact match, 20 Hz and 100 Hz Push buttons; other rows say "Poll
   only". Without Push the Push column is absent and a note says why. A
   channel has one source. Search matches all words in any order across
   names and units, ignoring case, and preserves hidden selections.
   Selected groups the chosen channels by source. Poll all/none shown affect
   only matching rows. Poll changes apply at once; Push changes are staged
   and Apply sends the entire draft, including hidden rows. The footer shows
   slots used and the nominal messages per second for the draft; it is not a
   measured or verified bus limit. A channel is left out of the poll while
   its Push data is fresh and polled again when it is not. Polls are split
   into reads of at most 64 addresses. Poll bulk changes leave applied Push
   channels enabled, and noncatalog parameters stay Poll/Derived. A profile also saves Push rates;
   one that has any is listed only while an ECU with Push is connected, and
   channels that this ECU cannot push are polled instead.
   See `docs/dynamic-push-v2.md`. Offline simulator and linked verification
   do not establish physical cadence or adapter jitter.
3. **Log overlay + A/B diff across sessions.** Telemetry overlays up to
   eight saved files, supports manual elapsed-time offsets and per-signal
   signed A − B lanes, and reports observed peak boost, aligned mean AFR
   delta, knock hits, and heuristic pull changes. Comparable unit tags are
   required (two matching untagged columns need explicit confirmation),
   and differences do not interpolate through missing data or long gaps.
   Pulls are paired by order, not by verified operating conditions.
   `compare_csv_logs` exposes the same analysis; the Telemetry report can
   request narration from the configured copilot.
4. **AI closed-loop tune assist with guardrails.** [Logger → Tune Assist](docs/guide/tune-assist.md)
   provides nine Poll profiles, a Push version of each while an ECU with Push
   is connected, and local live or CSV review. The copilot can
   explain evidence and request an exact, time-limited proposal. A human
   must approve each RAM push. Only the reviewed A2TBAM16 single-source MAF
   and VE paths are eligible. The bus worker verifies the baseline, monitors
   fresh samples, attempts rollback on guard violations and requires improved
   observations before manual acceptance. Capture and flash remain separate.

   **Evidence rules on this branch**

   - Each eligible cell needs 10 steady hits in one live session and consistent
     +2% to +8% median combined trim. Each hit uses two consecutive guarded
     readings near the same breakpoint. Separate visits count together.
     There is no minimum dwell time or fixed cell-count limit. The 1–120 s
     report window controls recent checks independently of accumulated hits.
   - Idle can separate visits without contributing hits. Logging stops, RAM
     or channel changes, lost data, gaps over 250 ms, incompatible operating
     conditions and faults invalidate accumulated evidence. CSV and simulation
     are analysis only. The full limits are in the linked guide.
   - Per-cell increases are limited to 1% MAF or 0.5% VE per trial and
     2% or 1% respectively relative to verified flash. Approval expires
     after 30 s. The separate 30 s trial requires at least 20 fresh steady
     comparisons and improved trim in every changed cell before Keep.
     Both approval and Keep require fresh scans of all mapped active faults.
     During the trial only selected fault bits are monitored continuously.
     The host attempts rollback on guard failure or expiry. A lost connection
     can leave RAM unverified. No ECU-side integrity watchdog is established.

5. **ROM/definition diff between revisions.** Editor → Compare ROM and
   Vehicles → Tunes → Compare both compare open edits, local images, and
   archived revisions against their respective definitions. Heat shading
   shows signed engineering deltas; changed axes and incompatible units or
   dimensions are flagged. A separate read-only ECU preflight verifies the
   open ROM's calibration ID, then compares a named table (cells and
   addressable axes) or a 1–4,096-byte ROM span. It neither unlocks nor
   flashes and does not certify the entire image or replace RAM-tune guards.
   MCP/copilot: `compare_rom_revisions` and `compare_rom_to_ecu_flash`.

6. **Log event markers + in-drive annotations.** Shipped: Logger saves
   Off (default), a configurable keyboard key, or an ECU switch ID per
   vehicle in `marker-trigger.json`. Switch choices require an exact
   allowlisted SSM definition on the matched ECU: Rear Defogger (S20),
   Cruise Set/Coast (S65), Resume/Accelerate (S66), Main Toggle (S68), or
   Cancel (S154). Pedals and controller states are excluded. Unsupported
   saved bindings remain visible as unavailable, cannot read the ECU or
   generate events, and may be replaced. Test trigger shows the reported
   switch level while stationary without
   adding markers; an idle ECU test reads only the selected byte. During
   REC, a fresh press adds one marker (no repeats, held-at-start or held-on-
   reconnect switch markers). Keyboard input requires the app to be focused
   and is suppressed while typing. Add Marker works during REC regardless
   of the trigger or connection, with an optional manual label. A Rear
   Defogger marker is produced only on an observed off-to-on edge after
   observing off; the reported bit may be latched, not a button pulse.
   Neither edge changes Start/Stop or REC. A future opt-in recording
   trigger would need separate toggle/level semantics verified per vehicle.
   The final `__rlivetuner_marker` CSV column stores labeled event rows;
   those rows do not become numeric samples or break interpolation. Events
   appear in Live and File Telemetry and on the aligned comparison timeline.
   MCP/copilot: `get_marker_trigger`, `set_marker_trigger`, `set_marker_test`,
   `add_log_marker`; live/CSV readers and `compare_csv_logs` return labels and
   timestamps. Trigger changes and testing are policy-gated; there are no
   ECU writes for markers.
7. **External wideband (implemented; physical qualification pending).**
   Logger → Setup → External wideband opens one independent receive-only serial input.
   AEM ASCII and Innovate MTS decoders feed lambda, configured-scale AFR and
   sample age to Poll and Push frames, gauges, Telemetry and CSV. Never add
   ECU addresses. Missing, invalid or older-than-500-ms data become gaps.
   Settings are optional per vehicle; no automatic connection. See
   [wideband setup](docs/wideband.md). MCP: `wideband_ports`, `wideband_status`,
   `configure_wideband` (approval required). The same tool manages per-vehicle
   analysis settings, a mock-only simulator, serial versus ECU comparison,
   adjustable V→lambda scaling and delayed closed-loop target comparison.
   SIM columns are separate from real measurements. Open-ROM TGV assignments
   are file evidence only. No automatic mixture corrections or new ECU reads.
   CAN pods and physical controller/voltage tests remain future work.
8. **Gauges with warning limits + audible alarms (implemented).** Logger →
   Live shows one gauge for every selected channel, in an even grid and in
   the order of the Selected list. There is no separate gauge layout.
   Clicking a gauge sets optional low/high warning and critical limits in
   its exact logger engineering unit. A gauge with limits also shows its
   zone and a bar; the range sets the bar scale. Windows can play one system warning
   sound per debounced critical excursion, re-armed after clearing the
   threshold by the configured hysteresis. Mute persists globally for the
   dashboard; the colors remain visible. Alarms work across desktop tabs
   but do not replay after mute, expiry, stop, or loss of the connection.
   Poll and Push v2 use actual per-channel observations, not cached
   display values. Alarms ignore values older than 500 ms. A gauge goes
   blank after two seconds without a value, and when logging stops. Only
   the limits are saved in the active
   manager root's `gauge-dashboard.json`, not live values or alarms.
   MCP/copilot: `get_gauge_dashboard` reads choices/settings/readings;
   `set_gauge_dashboard` replaces the limits and is policy-gated.
   Offline coverage: `-p rt-core --test gauges`, `-p rt-agent --test gauges`,
   and `-p rt-app --lib gauge_ui`.
9. **Patch catalog + live-tune manager surface.** The ECU patch set (our
   MerpMod fork) has a connection-scoped catalog in Editor and in
   `ecu_patch_catalog`. A Push v2 beacon is advertised; a validated
   current stream is verified. A matching firmware profile and successful
   window read verify dynamic RAM tuning, not the ECU's other patch
   features. On identification, read-only checks follow the
   ECU's code from the hooks that patch files name, for flex fuel,
   SI-Drive-style maps, speed density and RAM persistence. The hooks are
   remembered from each patch that is built, applied or checked, so the app
   has no list of ROMs and new targets need no update.
   `verified` identifies installed support, not current operating mode;
   `not_detected` requires stock values or code that leaves the feature off.
   Mixed, unrecognized, incomplete or stale evidence stays `unknown`. See [probe evidence and tests](docs/merpmod-detection.md).
   The Editor and `tune_state` show allocated, active and pending rows
   and remaining packed-window bytes only when the layout can be sized.
   Refresh through the ROM-matched `ramtune_sync` workflow to adopt
   allocated definitions and select those maps for the existing guarded
   edits. No new write or flash path is introduced.
10. **Physical backup, differential flash and checksum correction (M7).**
    `backup_ecu_flash`, `flash_ecu_image` and `restore_ecu_flash` are distinct
    from the fixed synthetic `backup_mock_ecu_flash` fixture. The physical
    path supports a dry run, per-block progress, in-memory checksum repair,
    and post-write CRC plus full byte verification. A previous backup is optional for writing;
    restore requires a recorded, intact backup. See §14.3 for the precise gates.
    The synthetic backup is never vehicle data or a recovery image.

    **Physical read milestone: ACCEPTED on the bench, 2026-12-03.**
    `backup_ecu_flash` reads the full 1 MiB of an identified SH7058 DensoCAN
    ECU over CAN using the stock Denso diagnostic kernel (ISO-TP transport
    variant `ssmk_can_tp_sh7058.bin`, the exact bytes from the operator's
    FastECU install — the raw-framing `ssmk_can_sh7058.bin` starts but
    never speaks ISO-TP on this ECU; both pinned by SHA-256 in
    `crates/rt-comms/kernels/PROVENANCE.md`). Flow: capability handshake
    requires a PHY that implements the DensoCAN phase (`supports_bl_handshake`;
    the mock PHY never claims it) plus an exact identify-id match against the
    verified profile; then app-level UDS entry over 0x7E0/0x7E8 (extended
    session, stock seed/key, programming session — no key cycle, no 29-bit
    bootloader link, which this ECU never answers), kernel upload to
    0xFFFF3000 (`34 04 33` + vendor `B6` blocks + `37` + `31 01 02 02 02`),
    kernel id probe, and 1024 x 1 KiB READ_AREA pages — the whole flow
    driven as manual ISO-TP on the raw CAN channel with self-issued flow
    control (the cable firmware's proto-6 ISO-TP answers exactly one FC per
    FF, capping replies at 10 frames; proto-6 is suspended for the phase
    and restored afterwards) — with exact page-length checks; a short page
    aborts the whole attempt. The image
    is published only at the exact 1,048,576-byte size to a new
    `*.ecu-flash.bin` path (same no-overwrite hard-link publication as the
    mock path); size and SHA-256 are reported. The tool never unlocks,
    writes or reflashes. The SSM application is suspended until an ignition
    power-cycle, so the worker refuses while logging runs and re-probes the
    link afterwards. `worker_status` reports nullable `ecu_backup_profile`;
    UI panel and MCP action share the same registry gate. Acceptance
    evidence (bench, 2026-12-03): the published 1,048,576-byte image
    `a2tb000n-bench-20261203d.ecu-flash.bin` hashes
    SHA-256 `E09313A82F0B63F48EF30C81DEB0E3335C19281600588ECE1CA9618CA4B75DB6`,
    byte-for-byte equal to `patched-fixed-checksum.bin` — the exact image
    last written to the bench ECU. Equality with the written source image
    subsumes the FastECU-read diff gate.

    **Bench acceptance — 2026-12-12, A2TB000N, `52125A5007`**
    ([write record](docs/bench/write-1797137366210878900.json),
    `rt-app-1797137145.log`, build commit `a32fecb`): real write, 13.615 V,
    8 of 16 blocks changed, all 16 final CRCs matched. Resident kernel verified
    1,048,576 bytes before restart. Source, write and readback SHA-256:
    `2b205780fe90ad4c40475bf748a303f02663666ef1fa5c3099874d1c3f69ca68`.
    Elapsed 192.98 s. OpenPort channel rebuild warning and an initial SSM
    timeout followed verification; ECU reidentified at 22:50:06 CST. Not a
    recovery test or independent ECUFlash comparison.

    **Remaining:** confirm application calibration independently, model
    full write/recovery behavior offline, and record recovery-drill evidence.
    Do not infer W3/W4 acceptance from a successful CRC comparison alone.

### 13.2 Firmware-side roadmap (our MerpMod fork)

The following describes integration targets. Existing patch signatures or
table names alone do not verify the complete firmware and host workflow.

Co-designed with the host items above; each patch feature lands with its
def-file entries, RAM window profile entry, and registry/UI surfacing in
the same release.
- **High-rate broadcast telemetry**: A2TB000N supports legacy fixed
  mailboxes and dynamic push v1. The staged v2 selector adds a verified
  60-entry A2TBAM16 catalog without changing the v1/fixed frame formats.
  Both selectors use telemetry IDs and a short lease, not the RAM-tuning
  window. The v1 firmware patch is `docs/MerpMod-dynamic-push.patch`;
  see `docs/dynamic-push-v2.md` for v2. Ring-buffer/burst logging remains
  future work.
- **Per-cylinder knock telemetry — proposed, unverified on A2TB000N.**
  The A2TB000N.A2TBAM16.250724 logger XML maps aggregate Knock Sum
  (`E114`) to ECU `52125A5007`. Its cylinder counters (`E165`–`E168`)
  have no mapping for this ID. Feedback and learned corrections describe
  ECU response and cannot identify which cylinder generated an event.
  First verify whether the ECU already records cylinder-specific decisions.
  Otherwise evaluate read-only capture of the ECU knock decision with the
  originating combustion window, crank/cam phase and event sequence.
  Validate cylinder numbering and processing delay against synchronized
  reference data. Preserve unknown attribution on ambiguity or sync loss.
  Keep event counts, actual timing corrections and measured knock margins
  distinct. No cylinder-specific control is implied.
- **Tune-select input hardening**: Si-Drive-style map selection driven by
  steering-wheel/OBD/pin inputs; chosen map becomes a logged param.
- **Launch control / traction / torque-limiter live tables** for patched
  ECUs; exposed through the same register/enable/live-edit path.
- **DBW throttle-map live tables** (drive-by-wire response tuning
  without reflashing).
- **Flex-fuel surfacing**: ethanol content + live fuel/ignition trim
  deltas as logged params; trim tables editable in the RAM window.
- **RAM-tune window integrity watchdog** ECU-side: checksum the live
  tune window, revert to ROM copies on corruption — pairs with the
  host's failed-pull reconciliation rules (§6).

### 13.3 Additional application features — open
- **Def editor / table discovery**: author and patch def XMLs in-app,
  semi-automatic table discovery for ROMs with missing defs (partially
  carved out of scope by the ROM-compatibility roadmap, but the authoring
  tool itself is its own feature).
- **RomRaider `profile.xml` import for live logging sessions** (the SD
  logcfg generator already imports it; extend to the live Logger set).
- **Mobile/web mirror of the dashboard** (read-only telemetry view over
  the MCP hub on LAN).
- **TunerPro / A2L interop** (import table defs from Cobb ProTune-style
  A2L files).

### 13.4 Proposed next work (not an implementation claim)

1. Check learned values independently, qualify interrupted-write recovery and
   prioritize the firmware RAM integrity watchdog before more automation.
2. Validate serial widebands against controller displays and recorded timestamps
   on hardware. Add live Logger profile import.
3. Extend patch detection to other linked builds and add per-cylinder knock telemetry. Review
   the remaining §13.2 items against linked firmware and runtime evidence.
4. Qualify Tune Assist on an isolated bench before operational use. Measure
   polling and recovery latency, verify active lookup routing and exercise
   interrupted writes, link loss, persistent RAM and manual recovery.
5. Revisit definition authoring/discovery, remote read-only dashboards and
   TunerPro/A2L interoperability. None are implied by current XML loading.

## 14. Physical ECU flash writing (SH7058 DensoCAN) — implementation and acceptance
Researched 2026-12-03 from the FastECU sources (`miikasyvanen/FastECU`,
`modules/ecu/flash_ecu_subaru_denso_sh705x_densocan.cpp`, `kernelcomms.h`,
`kernelmemorymodels.h`) — the same tool lineage whose kernel bytes our
accepted backup flow already uses. All protocol facts below are read from
that code; none are invented. Bench validation is gated per stage below.

### 14.1 Protocol grounding
The **same kernel binary** (`ssmk_can_tp_sh7058.bin`, SHA-256 pinned in
`crates/rt-comms/kernels/PROVENANCE.md`) implements both read and write —
no new kernel is needed. Entry is byte-identical to the accepted backup
flow (app-level UDS `10 03`/`10 43`, `27` seed/key, `10 02`/`10 42`,
`34 04 33` + vendor `B6` upload + `37` + `31 01 02 02 02`), and FastECU
keeps a `kernel_alive` fast path: if the kernel id probe already answers,
entry and upload are skipped entirely.

Kernel commands ride the proven `BE EF <len16> <SID> <params…>` SDU
framing on the raw CAN phase (`kern_raw_send_sdu` already does multi-frame
TX and honors kernel flow control). Positive reply = `SID | 0x40`.

| SID | Command | Request params | Reply |
|-----|---------|----------------|-------|
| `0x02` | `CRC` (block checksum) | `addr4 len3` | `crc32 4` (kernel-computed, standard reflected CRC-32) |
| `0x03` | `READ_AREA` | (proven on bench) | page data |
| `0x04` | `PROG_VOLT` | — | `mV/20` reported as u16, volts = raw/50 |
| `0x05` | `GET_MAX_MSG_SIZE` | — | u32 |
| `0x06` | `GET_MAX_BLK_SIZE` | — | u32 (commit granularity; FastECU uses 0x1000) |
| `0x20` | `FLASH_ENABLE` | — | arm erase/write |
| `0x21` | `FLASH_DISABLE` | — | dry-run mode: buffer+validate path never touches flash |
| `0x22` | `WRITE_FLASH_BUFFER` | `addr4 + N data` (N=0x200) | ack |
| `0x23` | `VALIDATE_FLASH_BUFFER` | `addr4 len2 crc32_4` | ack (dry-run commit) |
| `0x24` | `COMMIT_FLASH_BUFFER` | `addr4 len2 crc32_4` | ack; kernel verifies (error `0x8B` on post-write verify fail) |
| `0x25` | `BLANK_PAGE` (erase) | `addr4` | ack; FastECU sends once per block start (granularity TBD, §14.6) |

SH7058 flash layout (16 blocks, `fblocks_SH7058`): 8 × 4 KiB at
`0x000000–0x007FFF`, one 96 KiB at `0x008000`, 7 × 128 KiB at
`0x020000…0x0E0000`. Kernel RAM scratch: `0xFFFF3000 + 0x9000` (matches
the kernel load address).

Write algorithm per FastECU: (1) `0x02` CRC each block, compare with
host CRC-32 of the image slice → write only changed blocks; (2) per
changed block: `0x04` voltage report (report-only in the reference;
RT's gate is the adapter VBAT read, see below), `0x20` enable, `0x25`
erase,
loop `0x22` 512-byte chunks, then `0x24` `COMMIT` (or `0x23` `VALIDATE`
in dry-run) per 0x1000 with the image CRC-32; (3) after all blocks, full
`0x02` re-comparison of every block against the image — any mismatch is a
failed flash, but the kernel stays resident so the bus stays recoverable.
After matching CRCs, every real write (including restore and zero changed
blocks) reads the full profile back via resident READ_AREA before releasing
raw CAN. Compare every page with the corrected in-memory image. Require
exact length and content; report the first mismatch address. Record verified
byte count and SHA-256 independently of source-file SHA-256. This readback
never replaces the recovery backup. Dry runs retain CRC checks only.
There is no reset/exit command: the rewritten application takes effect on
the next power cycle, exactly like the backup's kernel-residency model.

Voltage gate (policy fixed 2026-12-04 after FastECU source review +
bench data): VBATT — the adapter-measured supply at the connector — is
the ONLY voltage used for decisions. FastECU's trustworthy "Battery:
13.637 V" comes from `SerialPortActionsDirect::read_vbatt()` =
`PassThruIoctl(chanID, READ_VBATT /* Tactrix ioctl 0x03 */, NULL,
&vBatt)` (millivolts, OpenPort2 only, out-of-band); RT reaches the same
sensor natively (`OpenPortIso15765::read_battery_mv`, exposed as
`Phy::battery_mv`). Gate: VBATT must sit at or above 11.5 V
(`MIN_VBATT_VOLT`), checked live before enabling flash AND again
before every changed block write, so a mid-job brownout stops the next
block. A real write is also refused when the adapter cannot read VBATT
at all — there is no substitute sensor for the decision. Dry runs only
warn (DISABLE mode cannot touch flash). The override mechanism
(`voltage_floor_override`, MCP arg) is retained, based on VBATT: it
lets a below-floor (or sensorless) real write proceed and logs
OPERATOR OVERRIDE; the UI does not expose it — it is an escape hatch for
an operator who has measured the supply.
The kernel `0x04` reading NEVER gates and is not shown in the UI. The
reference `write_mem` queries it per block, decodes
`(at(9)<<8 | at(10)) / 50.0` and applies no threshold; on our bench it
read bit-identical `0x02300230` (11.20 V) all session while VBATT read
13.637 V — it is an ECU-side sense point, apparently downstream of a
regulator circuit, so its absolute value says nothing about the
supply. RT keeps the query for reference parity and logs the raw hex
for forensics only.

### 14.2 Engine: `denso_write` in rt-comms
New module beside `denso_backup.rs`, reusing its transport (raw-phase
send/recv SDU, probe, entry, upload) — the write path is a sibling, not a
fork. Adds: `0x02` block-CRC, `0x04/0x05/0x06` capability queries,
`0x20/0x21` mode, `0x22/0x23/0x24/0x25` write pipeline, and a host CRC-32
(reflected, table-driven — identical polynomial to FastECU's). Host-side
exactness rules mirror backup: every reply must match SID+0x40, any NRC
aborts the whole attempt, every CRC/commit is checked against the host
value, and the whole write carries a wall-clock deadline. Extended
`phase_name` states: probing, diffing, erasing, buffering, committing,
verifying.

### 14.3 Host image gates (before any bus traffic)
- **In-vehicle use is a supported case**, not only a bench ECU. Before a kernel
  starts, the ECU must report zero engine and vehicle speed (SSM 0x0E..0x10); no
  answer is a refusal. A retry with the kernel resident skips this.
- `rt_core::flash_method` decides which ECU IDs may start which kernel: the 13
  ROMs MerpMod is ported to, and any ECU ID that the ECUFlash definitions in
  use list with one of the method and processor pairs in §14.9. Definitions that
  disagree about an ID exclude it. All 13 ROMs have the same CAN security table,
  upload keys and checksum rule, and their boot code uses the watchdog pin
  (PB15), flash enable pin (PD8), HCAN0 and mailboxes that the kernel uses.
  Only entry from `52125A5007` (A2TB000N) and `4B52584207` (A2UG002T) is
  bench tested, both on one ECU; the UI says so for
  the others.
- **Boot code gate:** after the kernel starts and before the first erase, the
  ECU's first 0x2000 bytes must equal the image's, except 0xFF0..0x1000
  (production data). The A2/A8DK and the AZ1 ROMs have different boot code and
  circuit boards. A stock ROM cannot be read before the kernel runs, so this
  cannot be checked earlier. The ECU's bytes are kept for retries, when the
  block may already be erased. A refusal leaves the flash alone and needs only
  an ignition cycle.
- `worker_status.ecu_backup_profile` identifies the physical profile. The
  write gate separately checks `DensoSpec.writable` and current identity;
  the mock PHY never claims write capability.
- Image must be exactly the profile romsize (1 MiB, or 512 KiB for SH7055); SHA-256 of the file
  at execution time must equal a caller-supplied `expected_image_sha256`
  (defends against wrong file and TOCTOU swap).
- **Backup is NOT a precondition to write** (operator decision
  2026-12-04): the user may flash a ROM whether or not the ECU was read
  first — the agent and worker backup gates were removed. With no
  backup on record the write proceeds but the result carries a warning:
  there is NO on-bus recovery source (a failed write without a backup
  cannot be restored over the bus). When a backup IS recorded, its file
  integrity is still verified at write time (re-hash must equal the
  recorded SHA-256; corrupted/missing => refuse). `restore_ecu_flash`
  still REQUIRES a recorded backup — it writes that backup back. After a
  reconnect the backup must also be this car's: equal VINs, or the same open
  vehicle when neither side has a VIN. Otherwise the user writes the backup
  file explicitly.
- **Checksum gate + correction:** the table 0x480 before the end of the image
  (`0xFFB80`, or `0x7FB80` in 512 KiB) has 17 records
  (first, last address, checksum): the whole ROM, then single calibration areas.
  All used ones are checked and corrected; an image without the table is
  refused. rt-core recomputes the first, (`0x5AA5A55A − sum32BE(0x2000..FFAF7)` at
  `0xFFB88`) over the image. For EDITED ROMs (cal edits break the quad)
  the stores are CORRECTED IN MEMORY by default — one pass suffices since
  the stores sit above every summed range — and the write proceeds: the
  result carries `checksum_repair {stored, required}`,
  `image_sha256` is the sha256 of the bytes actually written, and
  `source_image_sha256` keeps the file hash. The on-disk file is never
  rewritten; the UI shows a warning line when a repair fired.
  `fix_checksum:false` restores the hard refusal (computed vs stored
  reported). MerpMod builds already close and are untouched.
- Power gate: VBATT (adapter VBAT-pin sense) ≥ 11.5 V checked before
  enabling flash and before every block write; a real write with no
  VBATT sense is refused. Kernel `0x04` is post-regulator ECU sense —
  informational only (see voltage section above).

### 14.4 Tooling surface
- MCP/agent/copilot action `flash_ecu_image`: `profile`, `path`,
  `expected_image_sha256`, `expected_ecu_id`, `connection_epoch`,
  `dry_run` (**default `true`**; real write requires explicit `false`).
  Agent calls always require human confirmation, including restore.
  `restore_ecu_flash` uses the recorded backup, not an arbitrary image.
- Vehicles → Tunes → **Write ROM file…**, and the Editor's review page:
  image selection, SHA-256, dry run, explicit confirmation
  for a real write, phase/block progress and a persistent result banner.
- SSM quiesce: identical to backup — no logging/polling may run; worker
  suspends the app link and restores after (kernel stays resident until
  the operator power-cycles, same advisory as backup).

### 14.5 Failure and recovery policy
- Any NRC, timeout, or CRC mismatch aborts writes immediately; **never
  power-cycle as the first response** — the kernel keeps running and the
  bus stays live (FastECU's own log text says exactly this).
- On abort the operator's options, in order: retry the write (block-granular
  diff makes it idempotent), or `restore_ecu_flash` with the recorded
  fresh backup. Only after those fail is a power cycle discussed.
- Until one of them works, the ECU's application answers or the adapter is
  disconnected (`worker_status.write_unfinished`), logging and backups are
  refused: polling would lose the link, and a backup would replace the good
  image with a half-written one. A dry run that leaves other block CRCs
  than it found counts as an unfinished write.
- A new backup replaces the recorded one only once its file is complete.
- Write evidence is recorded under `<store_root>/vehicles/<id>/flash-write-evidence/` or `<store_root>/unfiled/flash-write-evidence/`
  (best effort, separate from the action audit). An uncertain result is not
  evidence of a successful write or of a tested recovery procedure.

### 14.6 Original engineering questions (historical, not milestone status)
1. `0x25` erase granularity: FastECU sends it once per block start; the
   kernel must erase the whole containing block. Confirm by disassembling
   `ssmk_can_tp_sh7058.bin` (SH-2E skill, kernel at `0xFFFF3000` base) —
   do not guess on hardware.
2. Kernel flow-control parameters for our 521-byte `0x22` TX SDUs (BS /
   STmin): `kern_raw_send_sdu` currently sends CFs back-to-back after FC;
   verify the kernel tolerates that (stage W2 will show it on the wire).
3. Whether `0x23 VALIDATE` fully CRC-checks the buffer (expect kernel
   error code `0x8B PFWB_VERIFAIL` semantics on `0x24`; unknown mapping on
   `0x23`).
4. `0x02` timing across a 128 KiB block — budget the extra-long timeout
   from the bench dry-run, not from the 1 KiB page timing.

### 14.7 Simulation parity (partial)
Synthetic backup, checksum, block layout and readback tests exist.
Full write and recovery simulation remains open. Extend `mock_flash`/`ecusim` with a BEEF-kernel model: a writable 1 MiB
synthetic flash with the real block table, erase-to-`0xFF`, buffer →
validate/commit semantics, and `0x02` CRCs computed by the sim. The whole
state machine (diff, partial writes, abort, restore, dry-run) must be
exercised offline. Simulation gates every unit/integration test but can
never satisfy a physical acceptance stage.

### 14.8 Physical acceptance checklist (criteria, not a results log)

See §13.1 item 10 for the recorded write. No separate W1/W2 reports
were found in `docs/bench`. W3 has resident readback and reconnect
evidence, with independent comparison outstanding. W4 remains open.

- **W1** Dry-run of the *current* flashed image → 0 changed blocks;
  proves the no-change path without changing flash.
- **W2** Dry-run (`0x21` + `0x23`) of a *modified* image (harmless byte,
  checksum fixed): full erase-diff/buffer/validate pipeline runs; the
  subsequent `backup_ecu_flash` hash must be **unchanged** (dry-run
  provably touched nothing).
- **W3** Real write of that modified image: post-write kernel `0x02`
  all-match, then full byte equality and matching readback/image hashes
  before any power cycle. After success, restart and confirm application
  identity. Independently cross-check against the corrected image via
  ECUFlash byte-diff for bench qualification.
- **W4** Recovery drill: deliberately fail one block mid-write (cancel),
  then `restore_ecu_flash` over the bus; final `backup_ecu_flash` hash
  must equal the pre-write backup. This proves the recovery promise
  before the feature is offered for real tuning writes.

Out of scope for this plan: EEPROM writes (separate `*_eeprom` kernel
variants exist), 29-bit bootloader/BL-entry path (this ECU never answers
it) and TCU flashing.

### 14.9 Kernel detection and K-Line
| `flashmethod` / `memmodel` | Profile | Kernel | Load address |
|---|---|---|---|
| `subarucan` / SH7058 | `denso-can-sh7058-1m-v1` | external build; bundled build for reads | `0xFFFF3000` |
| `sti05` / SH7058 | `denso-kline-sh7058-1m-v1` | `ssmk_kline_sh7058.bin` | `0xFFFF3000` |
| `sti04` / SH7055 | `denso-kline-sh7055-512k-v1` | `ssmk_kline_sh7055.bin` | `0xFFFF6004` |

`BackupProfile::detect_kernel` maps the detected profile to a kernel, and
`worker_status` reports it as `flash_method` and `flash_kernel`. After upload the
kernel's own ID text must be the expected one. Any other pair is refused with a
reason: three real definitions pair `sti05` with SH7055.

Identify goes over CAN first. If nothing answers and no ECU has answered on this
connection, the OpenPort reopens as ISO 9141 (channel 3, 4800 baud) and SSM
identify (`BF`) is tried there. The wire that answered stays in use.

K-Line entry, from FastECU `flash_ecu_subaru_denso_sh705x_kline.cpp`: `81`,
`83 00`, `27 01`/`27 02` (key table `53DA…88F0`), `10 85 02`; at 15625 baud
`34 <addr3> 04 <len3>`, `36 <addr3>` + 128 bytes, `31 01 01`; then the kernel at
62500 baud. Kernel messages are those of §14.1 with an 8-bit sum added, and all
gates of §14.3 apply. 49 stock ROMs confirm the key table, the checksum table
position and that each K-Line board type has its own boot code.

**Status: simulation only.** `denso_kline.rs` tests identify, entry, upload,
read, dry run, write and boot-code refusal against a byte-level cable and ECU
model for both processors. No K-Line ECU has been read or written yet.
