# Vehicles and files

[User guide](README.md) · [ROM editor](editor.md) · [Diagnostics](diagnostics.md)

Use **Vehicles** to keep each car's ROM revisions, recordings and diagnostic history together. The screenshots show a demo archive with a fictional VIN and simulated ECU responses.

## Set up the archive

1. Open **Vehicles** and check **Stored in** at the bottom. To use another folder, choose **Change…**. Existing files stay in their original folder.
2. Choose **+ New vehicle**. Enter the make, model and year, then choose **Create**. Owner, VIN and mileage are optional.

![New vehicle form with Subaru, Legacy GT Limited and 2008 entered. Create is below the fields.](images/vehicles-new.png)

Click a vehicle in the list to open it. Its tunes, logs and details appear on the right, and new recordings are filed under it. RLiveTuner remembers the vehicle for the next launch. Use **Details** to add modifications, one per line, and notes, then choose **Save**. Save or discard changes before opening another vehicle.

![Details of the saved Legacy with its ECU and ROM IDs, modifications and notes.](images/vehicles-profile.png)

Verify both IDs before filing data. Keep simulated testing in a separate record.

**ECU ID** identifies the controller on the bus. With the vehicle page open, a first connection can fill a blank ID. A mismatch blocks log filing. **ROM ID** identifies the calibration in the image. Enter it, use **Use open ROM's ID**, or let the first identified revision establish it. Later revisions must match. Investigate mismatches before changing either ID.

## Identify a vehicle with OpenPort

Choose **Connect** on the **Vehicles** tab. After Subaru ECU identification, RLiveTuner asks the engine controller for OBD-II Mode 09 data over the existing OpenPort serial connection. No 32-bit J2534 DLL or PowerShell helper is needed. The simulator does not supply a VIN.

Check the VIN under **The connected ECU reports** in **Details** against the vehicle or bench record. A replacement or cloned ECU may still report the donor VIN. In the list, **Connected now** marks the vehicle with the reported VIN. **Same ECU ID** marks a vehicle with the same controller ID, which other cars can share.

![The connected ECU reports a VIN that matches the saved Legacy. Its Open button is beside the VIN, and the list marks it Connected now.](images/vehicles-match.png)

| What you see | What to do |
| --- | --- |
| One VIN match | Open the suggested profile. RLiveTuner leaves the choice to you. |
| Shared VIN | Choose the correct record using the owner and profile ID. |
| No match | Choose **New vehicle with this VIN**, enter the vehicle details, then **Create**. |
| Open profile has no VIN | Verify the vehicle, choose **Details → Fill in from ECU**, then **Save**. |
| VIN mismatch | Review the selected profile. Automatic ECU ID assignment, log filing and active DTC capture pause while the VIN conflicts. A finished recording stays at the path shown in the bottom bar. |
| VIN unavailable | Select the vehicle manually. Some ECUs omit the VIN or return invalid data. Disconnect and reconnect to try again. |

In this example, the ECU reports a VIN ending in **002** and the open profile ends in **001**. Check the physical vehicle or bench label before changing the saved VIN. Use the button under the warning or the list to open the correct record.

![Red VIN mismatch warning on the open Legacy, with New vehicle with this VIN below it.](images/vehicles-mismatch.png)

Matching uses the entire 17-character VIN. Saved entries ignore surrounding spaces and letter case. RLiveTuner keeps the live result in memory until disconnect. Saving a VIN to a vehicle writes it to the local archive. Redact VINs from screenshots and shared vehicle records. This feature never writes a VIN to the ECU.

**Calibration IDs** and **CVNs** (calibration verification numbers) appear separately when available. The ECU may report several of each. They do not populate the archive ROM ID or establish compatibility for flashing. Reconnect after a reflash to refresh these values.

### Check the serial connection on the bench

1. Record the expected VIN, calibration IDs and CVNs from a trusted scan. Close that tool so it releases the adapter.
2. With stable bench power, select **openport** and **Connect**. Compare all 17 characters and each calibration record. On the reference Legacy ECU the expected IDs are `A2TB000N` and `33092304`, with CVN `E0C62880`.
3. Choose **Later** if prompted for a ROM read. Verify the suggested profile or check the new vehicle form. No flash operation is needed.
4. Start logging briefly and confirm that samples arrive. Stop and disconnect. The ECU-reported values should disappear while saved profile details remain. Reconnect and check that the values return.

## Save a revision

Under **Tunes**, use **Import file…** for an existing file. To keep changes from Editor, use **Save open ROM here**. With a supported ECU connected, **Read ECU and save** backs up its ROM, opens it and lists it here. **Write ROM file…** writes a full ROM file to the ECU after a [review](tuning.md#4-review-and-write). The archive stores a copy, origin, size and SHA-256 digest. Importing a file that is already listed adds nothing.

**Tunes** lists every ROM file in the vehicle's `roms` folder: imports, ECU backups, numbered tuning revisions, RAM captures and files you copy there yourself. **Found in folder** marks a file whose origin is unknown. Use **Notes** on any row to name the tune and write what changed or how it ran, for example `Baseline before sensor replacement`. Notes can have several lines and stay in the vehicle's folder.

With a vehicle open, a ROM saved from Editor to another folder leaves a copy under **Tunes** if its ROM ID matches. So does a ROM file from elsewhere once it is written to this vehicle's ECU.

![Three tunes listed newest first with Open and Compare buttons. The original read is last and has nothing to compare with.](images/vehicles-revisions.png)

Choose **Compare** to see what changed since the tune before it. Use **Open** to load a stored copy into Editor. The **…** menu holds **Show file** and **Delete**, which removes the file as well. Use **Save as** for changes to a stored copy so the original stays intact.

## Find recordings and reports

A completed recording is filed automatically when the open vehicle and connected ECU match. This includes recordings started by the copilot or still running when you close the app. Wait for the **filed to vehicle** message before disconnecting. If filing fails, follow the path in the message.

![Logs tab showing two recordings with their notes and View and Compare buttons.](images/vehicles-logs.png)

To file an existing recording, use **Logs → Import log…** with the matching ECU connected. **View** opens a recording in Telemetry. **Compare** opens a log comparison. **Open folder** shows the archived files. Diagnostic history is available from **Diagnostics** even when disconnected.

## Export a vehicle

Choose **Open vehicle folder** at the top of the vehicle page and copy or zip that folder. It holds the vehicle record, all listed tunes and logs with their notes, diagnostic and write reports, wideband and marker settings, and the last SD card `logcfg.txt` saved with the vehicle open. Notes are in `tunes.json` and `logs.json`.

Recordings that could not be filed and ROMs read with no vehicle open are not in that folder. Gauge limits, graph layouts and logging profiles are shared by all vehicles.

## Back up the archive

| Location | Contents |
| --- | --- |
| `%USERPROFILE%\Documents\RLiveTuner\Manager` | Default store, saved profiles and gauge limits |
| `<root>\vehicles\<id>` | Everything about one vehicle: record, tune and log lists with notes, archived copies, reports and settings |
| `<root>\vehicles\<id>\roms` | All ROM files listed under **Tunes** |
| `<root>\vehicles\<id>\flash-write-evidence` | Write, restore and dry-run reports |
| `<root>\unfiled` | Default ROM and write-report folders when no vehicle is open |
| `%APPDATA%\RLiveTuner\sessions` | Temporary and unfiled recordings |
| `%APPDATA%\RLiveTuner` | Application configuration, logs and audit records |

A vehicle switch during a recording keeps that take with the original vehicle if the connection and identity still match.

Back up the entire store and any separately saved ROMs with the app closed. Deleting a vehicle or revision can remove archived files. Check the target before confirming deletion. Remove owner details, VINs and personal paths from files you intend to share.
