# Bench tuning workflow

[User guide](README.md) · [Bench wiring and power](bench.md) · [Edit maps](editor.md) · [Troubleshooting](troubleshooting.md)

**This flash workflow covers Subaru ECUs with a 1 MiB Denso SH7058 that are flashed over ISO 15765** (ECUFlash calls the method `subarucan`). The 13 ROMs that MerpMod supports work without setup. For any other stock ROM, choose your ECUFlash definitions folder in the Editor first: RLiveTuner looks up the ECU ID there. K-Line ECUs, diesels and the BRZ are not supported.

Only one ECU is bench tested: a 2008 Legacy 2.5 GT Limited, running A2TB000N (ECU ID `52125A5007`) and A2UG002T (ECU ID `4B52584207`). The others use the same method, and RLiveTuner shows a warning for them.

You can write another ROM than the one in the ECU, but only one for the same type of ECU. RLiveTuner compares the boot code before it erases anything and refuses the wrong type. For example, an AZ1 ROM does not work in an A2 ECU. Use authorized bench equipment and independent recovery capability. A failed transfer can leave the ECU unable to run. Use a stable power supply and a secure adapter connection. Preserve a verified original image before making changes.

The screenshots use the RLiveTuner interface with simulated ECU states and a synthetic ROM. The paths, hashes, memory addresses and table values are examples. No ECU was read or programmed to create this guide.

## 1. Connect and check the selected kernel

Open the correct [vehicle profile](vehicles.md), select **openport** and choose **Connect**. Check the ECU ID and the ECU-reported VIN, if available. Resolve any mismatch before proceeding.

![Connection prompt for ECU 52125A5007 with Read ECU into Editor, Open file instead and Later.](images/tuning-connect.png)

Choose **Read ECU into Editor** to start with a fresh backup. To work from an existing calibration, choose **Open file instead** and verify its identity and backup history. **Later** leaves the read available from **Editor → Read ECU**.

On the read screen, inspect **Subaru ECU flash kernel**. RLiveTuner checks the identified ECU and adapter and hides incompatible choices for the matched Legacy.

| Selection | Availability |
| --- | --- |
| Verified local read/write | Preferred when the exact bench build passes size and SHA-256 checks. Supports physical backup, dry run and confirmed write. |
| Bundled SH7058 ISO 15765 | Experimental bench read only. The build is untested on hardware. Its output cannot authorize automatic restore. |
| Other seven bundled entries | Browse the disconnected catalog by processor, transport or example model. These entries cannot be uploaded. |

Look for **Verified local read/write** if you plan to program the ECU. The orange warning below identifies the experimental bundled kernel. Its output cannot be used for automatic restore.

![Bundled SH7058 ISO 15765 kernel selected with the experimental bench read warning.](images/tuning-bundled.png)

For the verified local image the app checks `RLIVETUNER_KERNEL` when set. Otherwise it looks under `%LOCALAPPDATA%\FastECU\0.1.0-beta.5\kernels\ssmk_can_tp_sh7058.bin`. An invalid override prevents local write eligibility. The newer bundled image has the same filename and version text but different bytes. See [kernel provenance and checksums](../../crates/rt-comms/kernels/PROVENANCE.md).

## 2. Read and reconnect

1. Stop logging and preserve any live RAM edits. A full read loads code into RAM and suspends the ECU application.
2. Check the timestamped filename in the open vehicle’s `roms` folder. With no vehicle open the default is `unfiled/roms` under the Manager root. A conflicting ECU ID or VIN stops filing. To export an extra copy, choose **Choose destination** and enter a new absolute path ending in `.ecu-flash.bin`. With a vehicle open, RLiveTuner keeps a copy in its ROM folder too. Use an existing local directory that supports hard links. RLiveTuner refuses to overwrite an existing file.
3. Confirm the bench precautions only when they are true. The unchecked box below keeps **Read full ECU flash** disabled. Once ready, check the box, start the read and maintain power until the result appears.

![Read ECU into Editor with the verified local kernel, a timestamped backup destination and the unchecked bench confirmation.](images/tuning-read.png)

After a successful read, retain the file and its SHA-256 digest. The Editor opens the backup if definitions are configured and no edits would be replaced. Otherwise preserve any open edits, select matching definitions and choose **Open ROM**. **Read ECU and save** on **Vehicles → Tunes** also lists the backup under the vehicle.

![Read complete banner instructing the operator to cycle the ignition and reconnect to the same ECU.](images/tuning-reconnect.png)

**After Read complete, turn ignition off, then on. Disconnect and reconnect to the same ECU.** Dismissing the banner only hides it. Wait for RLiveTuner to identify the ECU and check the ROM. If the check fails or the IDs differ, investigate before editing or writing.

## 3. Choose the editing path

### Standard reflash

When the calibration matches but the live window is unsupported, the Editor shows **Standard reflash**. [Edit the ROM](editor.md), stop logging and choose **Prepare ROM for write**. Changes remain in the file or editor until a successful flash. Continue to [Review and write](#4-review-and-write).

![Standard reflash toolbar with Prepare ROM for write.](images/tuning-standard.png)

### Live tuning

For experimental monitored MAF and VE trials, read the [Tune Assist limits and recovery procedure](tune-assist.md) first. Resolve any pending trial or unverified rollback before capturing RAM. **Keep in RAM** ends active monitoring without saving or flashing.

**Live tuning** requires compatible modified MerpMod firmware and a verified RAM window. The patch catalog reports each feature separately. An advertised stream or another verified patch cannot establish live tuning support.

The Editor also checks that the ECU holds the ROM you opened. Look for the result under **ECU patch catalog & RAM window**:

| Result | Meaning |
| --- | --- |
| **ROM check passed** | The calibration ID and checksum match. RAM tuning is allowed. |
| **ROM check: same calibration ID** | No checksum is known for this kind of ROM, so only the ID was compared. Make sure yourself that you opened the right revision. |
| **The ECU has another revision of this ROM** | The ID matches but the checksum does not. RAM tuning is off. Open the ROM that is in the ECU, or write the open one to it. |
| **Connected ECU ROM does not match** | The ECU runs a different calibration. RAM tuning is off. |

**Use this ROM anyway** turns RAM tuning on for another revision until you close the ROM. Use it only if both files are the same firmware build with different map values, for example a tune that you saved but did not write. In another build the tables can be at other addresses, and a RAM edit can change something else. The simulator has its own checksum, so a full ROM image needs this button there.

![Live tuning toolbar with the power-loss warning and Capture RAM and review write button.](images/tuning-live.png)

**Power loss or a key cycle can erase RAM edits.** Finish live tuning, capture the tables and write the resulting ROM before ending the session. If writing is unavailable, preserve the file and treat the ECU calibration as unconfirmed.

In **ECU patch catalog & RAM window**, expand **Patch capability evidence** to inspect installed features. Choose **Refresh & adopt RAM tables** and expand **RAM table tree**. Resolve any refresh errors, unknown capacity or unrecognized slots before allocating another table.

![RAM table tree showing one allocated and active demo table, zero pending changes and Capture RAM to file.](images/tuning-tree.png)

Here, **1 allocated · 1 active · 0 pending** means one table occupies RAM and the ECU is using it. The same table counts toward both totals. Select its name to open the map. Zero pending operations does not mean the changes have been written to flash.

### Load and run a live table

1. Open a supported map and choose **Load to RAM**. Wait for the transfer to finish. The map then switches to **ECU RAM**, with an amber frame around the grid.

   ![Demo fuel table before allocation with Load to RAM available.](images/tuning-load.png)

2. Check for **ECU is using ROM**. The table is loaded, but the ECU still uses the ROM copy. Choose **Run from RAM** when you are ready to activate the RAM copy.

   ![Table loaded to RAM with ECU RAM selected, the ECU is using ROM status, Run from RAM and an amber frame.](images/tuning-allocated.png)

3. Verify **ECU is using RAM**. The frame around the RAM view turns green. The **ROM / ECU RAM** switch chooses which copy you see and edit, and **▶** marks the one the ECU is using. Switching views alone leaves the running copy unchanged. **Edits in RAM view go to the controller and can take effect immediately.** Edits in ROM view change only the open ROM. To load them into the RAM copy, switch to **ECU RAM** and choose **Revert ▼ → Whole table**. This replaces all of that table’s RAM changes.

   ![Active table with the ECU is using RAM status, Stop RAM run, a green frame and a note that changes take effect immediately.](images/tuning-running.png)

**Stop RAM run** returns execution to ROM. **RAM ▼ → Release** frees an inactive slot. Preserve its contents before releasing it. A table that survives a restart can still differ from flash.

### Preserve the live tune

Finish pending edits and stop logging. Choose the action that matches what you want to preserve.

| Action | Result |
| --- | --- |
| **RAM ▼ → Copy RAM → ROM** in a map | Copies one table into the editor model. Save the image separately to keep it on disk. |
| **Capture RAM to file** below the RAM tree | Saves a separate revision without programming the ECU. |
| **Capture RAM & review write** at the top of the Editor | Refreshes allocated tables, merges live cell bytes into the edited image and stages a numbered binary beside the source for review. |

Copying or capturing RAM replaces the cells of those tables in the open ROM, including any changes you made in ROM view. If that would lose ROM edits the RAM copy never had, the app lists the tables and asks first. Choose **No** to stop and keep them.

A pending operation or unmatched live table blocks capture. Check the resulting file, including any ROM-only axis edits.

## 4. Review and write

Check the connected vehicle, ECU ID and kernel again. The Editor stages a separate file. In the example, the original ends in `.ecu-flash.bin` and the first revision ends in `.ecu-flash.tuned-1.bin`.

![Review and write ROM with the recorded backup digest, staged revision path, image digest, dry run and disabled real write button.](images/tuning-review.png)

**Recorded backup** identifies the original image. **Image SHA-256** identifies the file selected for programming. Compare each digest with its own file. An edited revision normally differs from the backup. If you change maps, live tables or the connection, prepare and review the revision again.

To write an existing full binary as it is, such as a stock backup, choose **Write ROM file…** on **Vehicles → Tunes**. It opens the same review page without opening the file in Editor. The connected ECU must match the open vehicle. RLiveTuner checks a recorded backup when present. It may permit writing without one, leaving no recorded restore image.

**Dry run (flash untouched)** uses the programming workflow with flash changes disabled. It interrupts the running application. Save RAM changes first and follow the restart instructions afterward. A successful dry run does not install the image.

For a real write, confirm stable power and the intended target, then use **WRITE ECU FLASH (real)**. Keep the app, cable and power connected through full verification. The tool can correct the profile checksum in memory. The on-disk source remains unchanged, so the programmed digest can differ. Check the block comparison and full readback result.

- **Verified success:** follow the restart prompt, reconnect and verify application identity. Archive the final revision and supporting logs.
- **Failure or uncertain result:** preserve power and the connection. A resident kernel may be the only remaining communication path. Do not blindly key-cycle or retry. Retain the error and evidence and use the established recovery procedure for this ECU. The automatic recovery drill has not been validated end to end.
