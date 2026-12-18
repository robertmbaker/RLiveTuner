# Vehicles and files

[User guide](README.md) · [ROM editor](editor.md) · [Diagnostics](diagnostics.md)

Use **Vehicles** to keep each car's ROM revisions, recordings and diagnostic history together. The screenshots show a demo archive with a fictional VIN and simulated ECU responses.

## Set up the archive

1. Open **Vehicles** and check **Store root**. To use another folder, choose **Browse** and then **Apply**. Existing files stay in their original folder.
2. If a profile is already open, save your edits and choose **Switch vehicle**.
3. Choose **+ New vehicle**. Enter the make, model and year, then choose **Create**. Owner, VIN and mileage are optional.

![New vehicle form with Subaru, Legacy GT Limited and 2008 entered. Create is at the right end of the row.](images/vehicles-new.png)

Select the saved record and choose **Open vehicle**. RLiveTuner takes you to **Logger** and remembers the profile for the next launch. Return to **Vehicles** to add modifications, one per line, and notes. Choose **Save vehicle details**.

![Saved Legacy profile showing ECU and ROM IDs, modifications, notes and the Save vehicle details button.](images/vehicles-profile.png)

Verify both IDs before filing data. Keep simulated testing in a separate record.

**ECU ID** identifies the controller on the bus. With the vehicle page open, a first connection can fill a blank ID. A mismatch blocks log filing. **ROM ID** identifies the calibration in the image. Enter it, use **use open ROM ID**, or let the first identified revision establish it. Later revisions must match. Investigate mismatches before changing either ID.

## Identify a vehicle with OpenPort

Choose **Connect** on the **Vehicles** tab. After Subaru ECU identification, RLiveTuner asks the engine controller for OBD-II Mode 09 data over the existing OpenPort serial connection. No 32-bit J2534 DLL or PowerShell helper is needed. The simulator does not supply a VIN.

Check **ECU-reported VIN** against the vehicle or bench record. A replacement or cloned ECU may still report the donor VIN. If a vehicle is already open, save any edits before choosing **Switch vehicle** to see the matching profiles.

![A single VIN match offers an Open button for the saved Legacy above the vehicle list.](images/vehicles-match.png)

| What you see | What to do |
| --- | --- |
| One VIN match | Open the suggested profile. RLiveTuner leaves the choice to you. |
| Shared VIN | Choose the correct record using the owner and profile ID. |
| No match | Choose **New vehicle with this VIN**, enter the vehicle details, then **Create** and **Open vehicle**. |
| Open profile has no VIN | Verify the vehicle, choose **Copy ECU-reported VIN into vehicle details**, then **Save vehicle details**. |
| VIN mismatch | Review the selected profile. Automatic ECU ID assignment, log filing and active DTC capture pause while the VIN conflicts. A finished recording stays at the path shown by REC. |
| VIN unavailable | Select the vehicle manually. Some ECUs omit the VIN or return invalid data. Disconnect and reconnect to try again. |

In this example, the ECU reports a VIN ending in **002** and the open profile ends in **001**. Check the physical vehicle or bench label before changing the saved VIN. Use **Switch vehicle** to look for the correct record.

![Red VIN mismatch warning above the saved Legacy profile, with Switch vehicle on the right.](images/vehicles-mismatch.png)

Matching uses the entire 17-character VIN. Saved entries ignore surrounding spaces and letter case. RLiveTuner keeps the live result in memory until disconnect. Saving a VIN to a vehicle writes it to the local archive. Redact VINs from screenshots and shared vehicle records. This feature never writes a VIN to the ECU.

**Calibration IDs** and **CVNs** (calibration verification numbers) appear separately when available. The ECU may report several of each. They do not populate the archive ROM ID or establish compatibility for flashing. Reconnect after a reflash to refresh these values.

### Check the serial connection on the bench

1. Record the expected VIN, calibration IDs and CVNs from a trusted scan. Close that tool so it releases the adapter.
2. With stable bench power, select **openport** and **Connect**. Compare all 17 characters and each calibration record. On the reference Legacy ECU the expected IDs are `A2TB000N` and `33092304`, with CVN `E0C62880`.
3. Choose **Later** if prompted for a ROM read. Verify the suggested profile or check the new vehicle form. No flash operation is needed.
4. Start logging briefly and confirm that samples arrive. Stop and disconnect. The ECU-reported values should disappear while saved profile details remain. Reconnect and check that the values return.

## Save a revision

Use **Import ROM revision** for an existing file. To archive changes from Editor, use **Archive open ROM as revision**. Supply a meaningful label and notes, for example `Baseline before sensor replacement`. The archive stores a copy, origin, size and SHA-256 digest. Identical files are rejected as duplicates.

![ROM revisions listed newest first, with Compare previous beside Revision 01 and the original read below.](images/vehicles-revisions.png)

Choose **Compare previous** on **Revision 01** to see what changed from **Original read**. Use **Open in Editor** to load a stored copy or **Edit** to revise its label and notes. Use **Save as** for changes to a stored copy so the original stays intact. A numbered file produced by the tuning workflow is separate from a filed revision. Import it if you want it listed under the vehicle.

## Find recordings and reports

A completed recording is filed automatically when the open vehicle and connected ECU match. Wait for the **filed to vehicle** message before disconnecting. If filing fails, follow the path beside REC.

![Logs section showing two idle recordings, their notes, and a Compare button beside each file.](images/vehicles-logs.png)

To file an existing recording, use **Import log file** with the matching ECU connected. Select **Compare** beside a recording to open a log comparison. **Open logs folder** shows the archived files. Diagnostic history is available from **Diagnostics** even when disconnected.

## Back up the archive

| Location | Contents |
| --- | --- |
| `%USERPROFILE%\Documents\RLiveTuner\Manager` | Default store, saved profiles and dashboard settings |
| `<root>\vehicles\<id>` | Vehicle record, tune and log indexes, archived copies and diagnostic reports |
| `<root>\vehicles\<id>\roms` | Timestamped ECU backups, numbered tuning and RAM captures, and indexed ROM revisions |
| `<root>\vehicles\<id>\flash-write-evidence` | Write, restore and dry-run reports |
| `<root>\unfiled` | Default ROM and write-report folders when no vehicle is open |
| `%APPDATA%\RLiveTuner\sessions` | Temporary and unfiled recordings |
| `%APPDATA%\RLiveTuner` | Application configuration, logs and audit records |

Use **Vehicles → ROM revisions → Open ROM folder** to see all files, including raw backups. The revision list shows only files explicitly archived or imported with a matching ROM ID. A vehicle switch during a recording keeps that take with the original vehicle if the connection and identity still match.

Back up the entire store and any separately saved ROMs with the app closed. Deleting a vehicle or revision can remove archived files. Check the target before confirming deletion. Remove owner details, VINs and personal paths from files you intend to share.
