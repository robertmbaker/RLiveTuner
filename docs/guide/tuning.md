# Read, tune and write an ECU

[User guide](README.md) · [Bench wiring and power](bench.md) · [Edit maps](editor.md) · [Troubleshooting](troubleshooting.md)

This works the same in the car, through the diagnostic socket, and on a bench.

## Which ECUs

RLiveTuner looks up the ECU ID in your ECUFlash definitions and detects the kernel from the flash method and processor there. Choose your definitions folder in the Editor first. The 13 ROMs that MerpMod supports work without it.

| ECU | ECUFlash method | Tested |
| --- | --- | --- |
| SH7058 over CAN, 1 MiB | `subarucan` | Reads and writes on one 2008 Legacy 2.5 GT Limited ECU, with A2TB000N (`52125A5007`) and A2UG002T (`4B52584207`) |
| SH7058 over K-Line, 1 MiB | `sti05` | Simulated ECU only |
| SH7055 over K-Line, 512 KiB | `sti04` | Simulated ECU only |

The 68HC16 ECUs (`wrx02`, `wrx04`), the BRZ and the diesels are not supported yet. RLiveTuner shows a warning for every ECU ID that has not passed a write test.

You can write another ROM than the one in the ECU, but only one for the same type of ECU. RLiveTuner compares the boot code before it erases anything and refuses the wrong type. For example, an AZ1 ROM does not work in an A2 ECU.

## Before you flash a car

A write that stops part way can leave a car that does not start. Prepare for that:

- Park the car. Switch the ignition on and leave the engine off. RLiveTuner asks the ECU for engine and vehicle speed and does not start while either is above zero.
- Connect a battery charger or maintainer. A write is refused below 11.5 V, and the ignition alone drains the battery. A K-Line read or write takes several minutes.
- Switch off lights, blower, radio and other loads. Remove other devices from the diagnostic socket.
- Stop the laptop from sleeping, connect its power supply, and put the USB cable where nobody pulls it.
- Read the ECU first and keep that file. Then do a dry run. It goes through the whole write without changing the flash.
- Know how you would recover the ECU if the write fails and the car cannot stay powered, for example with a spare ECU or somebody who can program it out of the car.

While the kernel runs, the ECU does not talk to the other control units. They can store communication fault codes and light warning lamps. Read and clear those codes afterwards.

The screenshots use the RLiveTuner interface with simulated ECU states and a synthetic ROM. The paths, hashes, memory addresses and table values are examples. No ECU was read or programmed to create this guide.

## 1. Connect and check the selected kernel

Open the correct [vehicle profile](vehicles.md), select **openport** and choose **Connect**. Check the ECU ID and the ECU-reported VIN, if available. Resolve any mismatch before proceeding.

![Connection prompt for ECU 52125A5007 with Read ECU into Editor, Open file instead and Later.](images/tuning-connect.png)

Choose **Read ECU into Editor** to start with a fresh backup. To work from an existing calibration, choose **Open file instead** and verify its identity and backup history. **Later** leaves the read available from **Editor → Read ECU**.

The read screen shows under **Flash kernel** what RLiveTuner detected and the kernel it chose. You do not have to choose one.

| Detected | Kernel |
| --- | --- |
| SH7058 over CAN | The FastECU file, if it is installed and passes the size and SHA-256 checks. It reads and writes. Without it, the bundled build reads. That build is untested on hardware, so it cannot write, and its output cannot be used for automatic restore. |
| SH7058 or SH7055 over K-Line | The bundled kernel for that processor. It reads and writes. |
| Cannot be read or written | The reason, for example that no definition has this ECU ID. |

For the FastECU file the app checks `RLIVETUNER_KERNEL` when set. Otherwise it looks under `%LOCALAPPDATA%\FastECU\0.1.0-beta.5\kernels\ssmk_can_tp_sh7058.bin`. An invalid override prevents writing. The newer bundled image has the same filename and version text but different bytes. See [kernel provenance and checksums](../../crates/rt-comms/kernels/PROVENANCE.md).

![Flash kernel showing the bundled SH7058 CAN kernel and the warning that it can only read.](images/tuning-bundled.png)

## 2. Read and reconnect

1. Stop logging and preserve any live RAM edits. A full read loads code into RAM and suspends the ECU application.
2. Check the timestamped filename in the open vehicle’s `roms` folder. With no vehicle open the default is `unfiled/roms` under the Manager root. A conflicting ECU ID or VIN stops filing. To export an extra copy, choose **Choose destination** and enter a new absolute path ending in `.ecu-flash.bin`. With a vehicle open, RLiveTuner keeps a copy in its ROM folder too. Use an existing local directory that supports hard links. RLiveTuner refuses to overwrite an existing file.
3. Confirm the precautions only when they are true. The unchecked box below keeps **Read full ECU flash** disabled. Once ready, check the box, start the read and maintain power until the result appears.

![Full ECU backup with a timestamped destination, an unchecked confirmation and Read full ECU flash disabled.](images/tuning-read.png)

After a successful read, retain the file and its SHA-256 digest. The Editor opens the backup if definitions are configured and no edits would be replaced. Otherwise preserve any open edits, select matching definitions and choose **Open ROM**. **Read ECU and save** on **Vehicles → Tunes** also lists the backup under the vehicle.

![Read complete banner instructing the operator to cycle the ignition and reconnect to the same ECU.](images/tuning-reconnect.png)

**After Read complete, turn ignition off, then on. Disconnect and reconnect to the same ECU.** Dismissing the banner only hides it. Wait for RLiveTuner to identify the ECU and check the ROM. If the check fails or the IDs differ, investigate before editing or writing.

## 3. Choose the editing path

### Standard reflash

When the calibration matches but the live window is unsupported, look for **Standard reflash** at the bottom of the **ECU RAM** sidebar. In a narrow window, expand **ECU RAM & patch evidence** above the table list. [Edit the ROM](editor.md), stop logging and choose **Prepare ROM for write**. Changes remain in the file or editor until a successful flash. Continue to [Review and write](#4-review-and-write).

![Standard reflash panel with Prepare ROM for write.](images/tuning-standard.png)

### Live tuning

For experimental monitored MAF and VE trials, read the [Tune Assist limits and recovery procedure](tune-assist.md) first. Resolve any pending trial or unverified rollback before capturing RAM. **Keep in RAM** ends active monitoring without saving or flashing.

**Live tuning** requires compatible modified MerpMod firmware and a verified RAM window. The patch catalog reports each feature separately. An advertised stream or another verified patch cannot establish live tuning support.

The Editor also checks that the ECU holds the ROM you opened. In the **ECU RAM** sidebar, check the message below **Patch capability evidence**. In a narrow window, expand **ECU RAM & patch evidence** above the table list.

| Result | Meaning |
| --- | --- |
| **ROM check passed** | The calibration ID and checksum match. RAM tuning is allowed. |
| **ROM check: same calibration ID** | No checksum is known for this kind of ROM, so only the ID was compared. Make sure yourself that you opened the right revision. |
| **The ECU has another revision of this ROM** | The ID matches but the checksum does not. RAM tuning is off. Open the ROM that is in the ECU, or write the open one to it. |
| **Connected ECU ROM does not match** | The ECU runs a different calibration. RAM tuning is off. |

**Use this ROM anyway** turns RAM tuning on for another revision until you close the ROM. Use it only if both files are the same firmware build with different map values, for example a tune that you saved but did not write. In another build the tables can be at other addresses, and a RAM edit can change something else. The simulator has its own checksum, so a full ROM image needs this button there.

In this simulated example, **Ready** indicates a verified RAM window. The gauge reports space used, and **4,088 B free** is the remaining capacity. The ROM check here confirms only the calibration ID.

![ECU RAM sidebar showing Ready, zero active tables, patch evidence and the Live tuning panel with both capture actions.](images/tuning-live.png)

**Power loss or a key cycle can erase RAM edits.** Finish live tuning, capture the tables and write the resulting ROM before ending the session. If writing is unavailable, preserve the file and treat the ECU calibration as unconfirmed.

Hover over a row in **Patch capability evidence** to see how RLiveTuner reached its conclusion. A check mark means installed support. **Advertised** means the feature announced itself but has not been verified. **Unknown** means there is insufficient evidence. If the evidence asks for a patch file, follow the [patching guide](patching.md).

Choose **Refresh & adopt RAM tables** to read the current slots. **RAM table tree** appears when there are allocated, active or pending tables. Resolve refresh errors, unknown capacity or unrecognized slots before allocating another table.

![Fuel and In RAM selected. Demo fuel table is marked Active in the center and listed under Active in the RAM table tree.](images/tuning-tree.png)

In this example, the **Fuel** category has three tables. Selecting **In RAM** shows the one allocated table. It is also active, so the ECU is using it. Select the table name in either pane to open its map window. **0 pending** does not mean the changes have been written to flash.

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
| **Capture RAM to file** in the **Live tuning** panel | Saves a separate revision without programming the ECU. |
| **Capture RAM & review write** in the toolbar or **Live tuning** panel | Refreshes allocated tables, merges live cell bytes into the edited image and stages a numbered binary beside the source for review. |

Copying or capturing RAM replaces the cells of those tables in the open ROM, including any changes you made in ROM view. If that would lose ROM edits the RAM copy never had, the app lists the tables and asks first. Choose **No** to stop and keep them.

A pending operation or unmatched live table blocks capture. Check the resulting file, including any ROM-only axis edits.

## 4. Review and write

Check the connected vehicle, ECU ID and kernel again. The Editor stages a separate file. In the example, the original ends in `.ecu-flash.bin` and the first revision ends in `.ecu-flash.tuned-1.bin`.

![Review and write ROM with the recorded backup digest, staged revision path, image digest, dry run and disabled real write button.](images/tuning-review.png)

**Recorded backup** identifies the original image. **Image SHA-256** identifies the file selected for programming. Compare each digest with its own file. An edited revision normally differs from the backup. If you change maps, live tables or the connection, prepare and review the revision again.

To write an existing full binary as it is, such as a stock backup, choose **Write ROM file…** on **Vehicles → Tunes**. It opens the same review page without opening the file in Editor. The connected ECU must match the open vehicle. RLiveTuner checks a recorded backup when present. It may permit writing without one, leaving no recorded restore image.

**Dry run (flash untouched)** uses the programming workflow with flash changes disabled. It interrupts the running application. Save RAM changes first and follow the restart instructions afterward. A successful dry run does not install the image.

For a real write, confirm the charger and the intended target, then use **WRITE ECU FLASH (real)**. Keep the app, cable and power connected through full verification. The tool can correct the profile checksum in memory. The on-disk source remains unchanged, so the programmed digest can differ. Check the block comparison and full readback result.

- **Verified success:** follow the restart prompt, reconnect and verify application identity. Archive the final revision and supporting logs.
- **Failure or uncertain result:** preserve power and the connection. A resident kernel may be the only remaining communication path. Do not blindly key-cycle or retry. Retain the error and evidence and use the established recovery procedure for this ECU. The automatic recovery drill has not been validated end to end.
