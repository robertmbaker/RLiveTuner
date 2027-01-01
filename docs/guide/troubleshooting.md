# Troubleshooting and support

[User guide](README.md) · [First session](start.md)

## Connection and data

| Symptom | What to check |
| --- | --- |
| Mock is selected with a cable attached | Confirm the device in Windows Device Manager. Close other programs using it. Restart with the adapter attached or select **openport** manually. |
| An adapter is selected but there are no samples | Choose **Connect**, verify the identified ECU, select channels and click **Start**. Check the error counters. |
| A Push channel's gauge says **Poll** | The ECU is not sending Push data, so the app polls the channel instead. Read the message above **Push load**. Choose **Stop** and **Start** to retry at once. |
| A profile omits channels or Push is missing | Check definitions, channel availability and firmware catalog. The note below the channel list says why Push is missing. Choose **All** and clear the search. Try a small Poll selection first. |
| A gauge is blank or a trace has gaps | Check units, the channel selection, sampling rate and measurement age. A stale source must recover before the value returns. |
| A recording is missing from Vehicles | Check the recording message and the sessions directory. The open vehicle and connected ECU ID must match at filing time. |
| Stored DTCs show unavailable | Save the report. Check physical coverage and logger definitions. Unavailable data cannot confirm a clean scan. |
| Copilot is offline | Check the configured endpoint and model, then restart. An MCP client can still use the local server without a model. |

**Connected with zero samples.** Here the mock ECU is attached, but the counter still reads zero. Select channels in **Logger** and choose **Start**. Watch for the count to increase.

![Attached mock ECU showing 0.0 out of 30 Hz and zero samples.](images/start-attached.png)

**Blank gauges.** This example shows the gauges after sampling stopped. The dashes mean the reading is unknown, even for a channel that can legitimately read zero.

![Gauges for coolant, engine speed, throttle and voltage, each showing a dash instead of a value.](images/troubleshooting-stale.png)

If the correct OpenPort COM port is known but discovery fails, an explicit override is available. Replace the example port with the confirmed device. Clear the override when it is no longer needed.

```powershell
$env:RLIVETUNER_OPENPORT_PORT = "COM8"
.\target\release\rt-app.exe --driver openport
Remove-Item Env:RLIVETUNER_OPENPORT_PORT
```

## ROM work

**File not found.** If the path fields are hidden, click the ROM filename or **Definitions…** in the Editor toolbar. Check both the ROM and **Defs** paths before investigating calibration IDs. In this example, `missing.xml` could not be opened. Browse to the correct file or folder and choose **Open ROM** again.

![Editor showing a missing definitions path and Windows error 2.](images/troubleshooting-path.png)

**A table is missing.** Choose **All categories**, then **Clear filters**. If the table appears only with **Show tables not in this ROM** checked, verify the ROM and definitions before editing. See [Find a table](editor.md#find-a-table).

**No definitions match.** Confirm the calibration ID and the complete XML inheritance chain. The vehicle's ECU ID is different from the ROM's internal calibration ID. Never change an ID to force a match. A saved read remains usable after you locate matching definitions.

**Trace has no cursor.** Check the warning below the grid. Start logging channels that match both axes, then check [Trace](editor.md#trace-a-table) again.

![Trace warning below the table that X and Y have no live reading.](images/editor-trace.png)

**Backup fails before reading.** Stop logging. Check that the destination is absolute, new, writable, on a file system supporting hard links and ends in `.ecu-flash.bin`. If the engine runs, switch it off and turn the ignition back on. If the Editor says that the ECU cannot be read, it also gives the reason, such as a missing definition. A filename collision needs a new destination.

**No live table controls.** After a full read, follow the key-cycle prompt and reconnect to the same ECU. Open the matching ROM and use **Refresh & adopt RAM tables**. A supported connection alone cannot establish the firmware's RAM capabilities. Use standard reflash editing only when the ROM matches.

**Cannot prepare or write.** Finish pending table operations, resolve unmapped cells, verify the image starts at zero and is a full binary (1 MiB for an SH7058, 512 KiB for an SH7055), and check that the source folder can accept another revision. Over CAN the bundled kernel only reads, and writing needs the exact [FastECU file](../../crates/rt-comms/kernels/PROVENANCE.md). Recheck any explicit `RLIVETUNER_KERNEL` override. An image or connection change requires another review.

**Write failed or verification is uncertain.** Maintain stable power and the adapter link. Do not follow the normal successful-read restart procedure. Preserve the on-screen message and evidence and consult the recovery procedure for that ECU. A dry run or a saved revision is insufficient proof of a successful write.

## Record a reproducible report

Include the application build stamp, Windows version, selected adapter, simulated or physical mode, relevant firmware/definition versions, steps, expected result and exact error. State whether an issue reproduces with mock. The newest application log is under `%APPDATA%\RLiveTuner\logs`. Look for write evidence under `<Manager root>\vehicles\<id>\flash-write-evidence`, or `<Manager root>\unfiled\flash-write-evidence` if no vehicle was open. Older versions used `<Manager root>\flash-write-evidence`.

Review logs for personal paths, VINs, vehicle information and provider data before sharing. Never post credentials, private ROMs or proprietary definition packs. Report issues through the [project repository](https://github.com/robertmbaker/RLiveTuner/issues).
