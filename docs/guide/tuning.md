# Bench tuning workflow

[User guide](README.md) · [Edit maps](editor.md) · [Troubleshooting](troubleshooting.md)

**Only the 2008 Legacy 2.5 GT Limited bench ECU, ID `52125A5007`, has physical test evidence.** The supported layout is a 1 MiB Denso SH7058 using ISO 15765. Use authorized bench equipment and independent recovery capability. A failed transfer can leave the ECU unable to run. Use a stable power supply and a secure adapter connection. Preserve a verified original image before making changes.

## 1. Check the selected kernel

Connect the physical adapter and inspect **Subaru ECU flash kernel**. RLiveTuner checks the identified ECU and the adapter. It hides incompatible choices for the matched Legacy.

| Selection | Availability |
| --- | --- |
| Verified local read/write | Preferred when the exact bench build passes size and SHA-256 checks. Supports physical backup, dry run and confirmed write. |
| Bundled SH7058 ISO 15765 | Experimental bench read only. The build is untested on hardware. Its output cannot authorize automatic restore. |
| Other seven bundled entries | Browse the disconnected catalog by processor, transport or example model. These entries cannot be uploaded. |
| Mock backup | A synthetic 1 MiB test file ending in `.mock-flash.bin`. Never use it for recovery. |

For the verified local image the app checks `RLIVETUNER_KERNEL` when set. Otherwise it looks under `%LOCALAPPDATA%\FastECU\0.1.0-beta.5\kernels\ssmk_can_tp_sh7058.bin`. An invalid override prevents local write eligibility. The newer bundled image has the same filename and version text but different bytes. See [kernel provenance and checksums](../../crates/rt-comms/kernels/PROVENANCE.md).

## 2. Read and reconnect

1. Choose **Read ECU into Editor** on connection or **Read ECU** in the Editor. For an existing calibration, choose **Open file instead**. Check its identity and backup history before programming.
2. Confirm the proposed timestamped filename in the Manager root or choose a new absolute path ending in `.ecu-flash.bin`. Use an existing local directory that supports hard links. An existing destination is refused.
3. Stop logging. Confirm the bench precautions and choose **Read full ECU flash**. A full read loads code into RAM and suspends the ECU application. Keep power connected until the result appears.
4. On success, retain the file and digest. The Editor opens it if definitions are configured and no edits would be replaced. Otherwise preserve any open edits, select matching definitions and choose **Open ROM**. A read from Diagnostics also offers **Open backup in Editor**.
5. **Turn ignition off, then on. Disconnect and reconnect to the same ECU.** Wait for the application to identify the ECU and check the ROM. A mismatch or failed probe needs investigation. Never treat a failed probe as proof that the calibration matches.

## 3. Choose the editing path

**Standard reflash** appears when the calibration matches but the live window is unsupported. Edit the ROM in the Editor, stop logging, then choose **Prepare ROM for write**. Changes remain in the file or editor until a successful flash.

**Live tuning** requires compatible modified MerpMod firmware and a verified RAM window. The patch catalog reports each feature separately. An advertised stream or another verified patch cannot establish live tuning support.

In **ECU patch catalog & RAM window**, expand **Patch capability evidence** to see what the app detected. A firmware signature indicates installed code. Check the current mode separately. Expand **RAM table tree** to see active, allocated and pending slots. Select a recognized map to open it. An unknown remaining capacity or an unadopted slot calls for a definitions and window check before allocating anything else.

## Live table controls

1. Use **Refresh & adopt RAM tables** to inspect the current window, allocations and available space. Resolve any refresh or verification errors first.
2. Open a supported map and choose **Load to RAM**. Wait for completion. A table can reside in RAM while the ECU still uses the ROM version.
3. Choose **Run from RAM** and verify the running status. Toggle **view: ROM** and **view: RAM** to inspect the two copies. RAM-view changes go to the controller. Edits to a running table can take effect immediately.
4. **Stop RAM run** returns execution to ROM. **Release** frees an inactive slot. Preserve its contents before releasing. **Copy RAM → ROM** copies one table into the editor model.
5. Finish all pending edits and stop logging. **Capture RAM to file** preserves a separate revision without programming. **Capture RAM & review write** refreshes allocated tables, merges the live cell bytes into the edited image and stages a numbered binary beside the source. A pending operation or unmatched live table blocks completion. Check the file, including any ROM-only axis edits.

**Power failure or a key cycle can erase RAM changes.** A table that happens to survive a restart can still differ from flash. Capture the completed tune and write the resulting ROM before ending the session. If writing is unavailable, preserve the file and treat the ECU calibration as unconfirmed.

## 4. Review and write

Check the ECU ID, connected vehicle, full image, filename and SHA-256. The Editor stages a separate file and still requires explicit confirmation. If you change maps, live tables or the connection, prepare and review the revision again. Diagnostics also allows manual selection of an existing full binary. An existing backup is checked when recorded. The application may permit writing without a backup, which leaves no recorded restore image.

A **dry run** uses the programming workflow with flash changes disabled. It interrupts the running application. Save RAM changes first and follow the restart instructions afterward. A successful dry run does not install the image.

For a real write, confirm stable power and the intended target, then use **WRITE ECU FLASH (real)**. Keep the app, cable and power connected through full verification. The tool can correct the profile checksum in memory. The on-disk source remains unchanged, so the programmed digest can differ. Check the block comparison and full readback result.

- **Verified success:** follow the restart prompt, reconnect and verify application identity. Archive the final revision and supporting logs.
- **Failure or uncertain result:** preserve power and the connection. A resident kernel may be the only remaining communication path. Do not blindly key-cycle or retry. Retain the error and evidence and use the established recovery procedure for this ECU. The automatic recovery drill has not been validated end to end.
