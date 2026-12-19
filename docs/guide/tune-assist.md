# Tune Assist

[User guide](README.md) · [Logger](logging.md) · [Wideband setup](wideband.md) · [Live tuning](tuning.md)

**Experimental, verified in simulation only.** Start with a recorded log or the mock adapter. A live trial changes how the ECU runs immediately. Use a controlled test facility with a qualified operator, independent instrumentation and a recovery plan. Never operate the laptop while driving. An ECU fault, a missing signal or a communication failure can prevent timely rollback.

## Review evidence

1. Open **Logger → Tune Assist** next to **Live** and **Setup**. Choose the stage that matches the question. Applying a Poll profile replaces the current channel selection and clears Push rates. Save any personal selection first. The nine built-ins also appear in the Logger profile picker. To customize one, save a copy under another name.
2. For a live snapshot, connect, configure any [wideband](wideband.md), apply the profile and click **Start**. **Record** is separate and is required to save a CSV. Changing the connection, channel selection or RAM state resets the live evidence. For offline review, open a unit-tagged RLiveTuner CSV in Telemetry and select **Telemetry CSV**.
3. Choose the last 1–120 seconds and click **Analyze**. The report and recent safety checks use up to 24,000 live rows. MAF and VE proposals separately use steady hits from the current logging session, including visits before the report window. The report shows the actual time covered. Check the sample count, gaps, missing channels and alerts before interpreting averages. Expand **Channel details** for additional measurements. The report is a snapshot. Analyze again for new data.
4. **Ask AI to explain** drafts a question in the existing AI pane. **Send** submits the question and a frozen summary to the [configured provider](automation.md). That request includes statistics and proposed engineering values, omitting raw rows, local paths, proposal IDs, ECU addresses and chat history. It has no tools. **Remove summary** returns the composer to ordinary tool-enabled chat. Local analysis, limits and monitoring work offline.

| Stage | What to check |
| --- | --- |
| 01 · Baseline and warm-up | Coolant and intake temperature, voltage, plausible sensors and knock response |
| 02 · Idle and injectors | Warm idle trim, pulse width, latency and voltage. Check intake leaks, fuel pressure and injector characterization first. |
| 03 · Steady cruise / MAF | Closed-loop trim near stable MAF voltage breakpoints |
| 04 · Speed density and flex fuel | VE by absolute pressure and RPM. Separate airflow modes and blend states. Raw ethanol is a sensor signal, not a calibrated percentage. |
| 05 · Open-loop fueling | Calibrated wideband against delayed final fueling base and injector duty. Derived duty uses pulse width in ms × RPM / 1200. |
| 06 · Boost by gear | Relative target minus relative actual in psi, wastegate duty and turbo dynamics. Negative error means actual exceeded target. |
| 07 · Timing and knock | Feedback and learned corrections, IAM, load, temperatures and timing. A correction alone does not diagnose the cause. |
| 08 · Tip-in and AVCS | Throttle change and left minus right intake cam advance |
| 09 · Post-change validation | Repeat under comparable load, temperature and fuel conditions. Use [Telemetry comparison](telemetry.md) for two saved logs. |

The profiles match **names and units** against the current logger. Unavailable or empty channels are reported. No held Push value is used to fill in a sparse row. An omitted optional channel can limit interpretation even when all required trial guards are present.

### Interpret fueling

Positive short-term correction plus long-term learning means the ECU is adding fuel. This has several possible causes. Fix mechanical and measurement problems before considering airflow changes. Closed-loop status 8 and open-loop status 10 are analyzed separately. The stock front sensor and a primary fuel map do not substitute for an external wideband.

Closed-loop error compares measured lambda with the aligned closed-loop target. Open-loop error compares measured lambda with **final fueling base**, a pre-injector reference. Error is 100 × (measured / reference − 1). Positive error means leaner than the reference. Use the measured controller and exhaust delay for your installation. CSV lookback accepts 0–2000 ms when explicitly enabled. Live analysis uses the configured wideband lookback. Zero means zero delay and must be verified. A missing delay, a gap, a mode transition or disagreeing sources can prevent pairing. A valid pair does not establish a safe mixture.

## Human-approved RAM trial

Only live **MAF** or **speed density** evidence can produce a proposal. Mock data, CSV files, mixed airflow modes, dual MAF and blended VE lookups cannot authorize a write. Boost, ignition, open-loop fuel targets and injectors remain analysis only.

1. Keep a verified backup. In Editor, open the matching image and definitions. This build requires ECU `52125A5007`, calibration `A2TB000N.A2TBAM16.250724`, the verified MerpMod airflow hook, the supported RAM window and reviewed Poll bindings. Refresh and adopt the RAM tables. Resolve pending changes and unknown slots.
2. Use [Load to RAM and Run from RAM](tuning.md#load-and-run-a-live-table) for exactly one intended table. The starting RAM bytes must already be appropriate for the engine. The tool checks the flash span, axes, mode and active slot. It cannot certify the rest of the tune.
3. Collect a fresh continuous observation window. Normal closed loop, full IAM, zero feedback and learned knock correction, stable fuel blend and warm non-boosted operation are required. A configured wideband must remain valid. A window with no eligible cells produces an explanation instead of a write.
4. Review the table, breakpoints, sample counts, median trim and exact before/after values. VE uses a fraction and a sea-level-relative pressure axis calculated from absolute pressure. **Approve RAM trial** authorizes this one change. A review expires 30 seconds after its last observation. Opening a different image, reconfiguring logging or starting another analysis can invalidate it.
5. The worker rechecks the ECU and samples, writes through the existing verified RAM path and monitors for up to **30 seconds**. The footer stays visible across main tabs. **Revert now** requests the original bytes immediately. Stopping logging, changing to read-only, losing guard data, knock, worsening trim or expiration also triggers a revert attempt.
6. **Keep in RAM** requires improved repeat evidence in every proposed cell and a final verification. The worker requires at least 20 fresh qualifying comparisons per cell during the trial. At least 75% must improve, with both overall and recent mean absolute trim below the original median. Keeping ends monitoring. For any further change, collect new evidence and review again. Saving and flashing remain separate under [Capture RAM & review write](tuning.md).

### Limits in this build

These are conservative application choices. They are not universal Subaru specifications or source-prescribed safe values.

- Approval and Keep each require a successful fresh scan of all active SSM fault bits mapped by the matching logger definitions. During the trial, only fault bits in the running polling plan are monitored continuously. Check stored codes separately in Diagnostics.
- The trial envelope uses 75–102 °C coolant, −20 to 55 °C intake, 1100–3500 rpm, 2–35% throttle, 0.1–1.1 g/rev load, 3–14.7 psi absolute and −12 to 0 psi relative. Poll gaps over 250 ms disqualify evidence. The worker checks observed data between bus operations. A transaction timeout may delay detection.
- Steady pairs require throttle change ≤6 percentage points/s, RPM change ≤400/s and either MAF change ≤0.2 V/s or absolute pressure change ≤1.5 psi/s. Only observations within the nearest quarter of a breakpoint interval count. Each cell requires at least 10 steady hits in one logging session and consistent median trim of +2 to +8%. A hit is a pair of consecutive steady readings near the same breakpoint. Transitions and idle do not add hits. Five hits now and five more minutes later qualify together if logging and the safety checks remain valid. Neither proposal nor follow-up requires a minimum dwell time.
- Stopping logging, changing the connection, channels or RAM state, a monitoring gap, a fault, missing guard data or a change of airflow mode or fuel blend clears accumulated hits. Only warm, guarded closed-loop observations count. The latest sample must be in cruise. To bound memory, the app blocks proposals after 2,097,152 steady pairs until evidence resets.
- Every independently qualified cell is included. There is no cell-count limit. Keep still requires fresh evidence in every cell within 30 seconds. If the full set cannot be revisited in time, start a new logging session focused on a smaller area before approving. Shortening the report alone does not discard hits. The per-trial maximum is +1% for MAF and +0.5% for VE, subject to encoding precision. The resulting value must be within 2% or 1%, respectively, of verified flash. No negative airflow changes are proposed. A proposal is a bounded experiment, not a correction of the entire measured error.

### Recovery

**Reverted** requires a fresh read of the original active RAM bytes. **Trial inactive** means the trial table is no longer running from RAM. It does not establish that the original active state was restored.

**RAM unverified** means stop testing. Keep the engine in a safe state, verify power and communications, reconnect to the same ECU and use **Refresh & adopt RAM tables** in Editor. Inspect the slot before choosing **Verify / retry revert**. After a reconnect, recovery only reads. If the trial bytes remain, manually return that table to ROM and release its slot after preserving any needed records, then verify again. Unrecognized edits are never blindly overwritten. RAM capture and further trials stay blocked while recovery is unresolved.

A process crash, power loss, a stalled bus or an unplugged adapter can prevent rollback. The watchdog runs on the host. A restart loses the in-memory recovery record and some firmware retains RAM across key cycles. Always verify the actual ECU state before resuming. Review the action audit in `%APPDATA%\RLiveTuner\audit.jsonl`.

## References

- Bad Noodle, [A Complete Tuning Guide](https://drive.google.com/file/d/1Oi05bmHMvcmyLrcsu1xpdJqzJ6lldo3Z/view), 2010, especially pp. 14–21 and 23–36. The staged workflow and steady-airflow filtering informed the profiles.
- COBB, [Subaru Accesstuner Tuning Guide](https://cobbtuning.atlassian.net/wiki/spaces/PRS/pages/26870189/Subaru+Accesstuner+Tuning+Guide) and [Subaru Monitor List](https://cobbtuning.atlassian.net/wiki/spaces/PRS/pages/97687600/Subaru+Monitor+List), for monitor meanings, knock response and boost control.
- [MerpMod](https://github.com/Shamtam/MerpMod/tree/aijmod) airflow, switch and blend code, plus the matched logger and ECUFlash definitions. The reviewed mode values are 1 for MAF and 3 for speed density. Mode 2 selects dual MAF.
