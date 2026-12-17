# Vehicles and files

[User guide](README.md) · [ROM editor](editor.md) · [Diagnostics](diagnostics.md)

## Set up the archive

1. Open **Vehicles**. Check the Manager root before creating records. Use **Browse** and **Apply** to change the active store. Changing the root opens another store and leaves existing data in its original location.
2. Choose **+ New vehicle**, enter make, model and year, then **Create**. Add owner, VIN, mileage, modifications and notes as needed. Use one modification per line and select **Save vehicle details**.
3. Select the record and **Open vehicle** to continue to Logger. Use **Switch vehicle** to change records. The last selection is remembered on the next launch.
4. Verify the ECU ID and ROM ID before filing data. Keep simulated testing in a separate record.

**ECU ID** identifies the controller on the bus. With the vehicle page open, a first connection can fill a blank ID. A mismatch blocks log filing. **ROM ID** identifies the calibration in the image. Enter it, use **use open ROM ID**, or let the first identified revision establish it. Later revisions must match. Investigate mismatches before changing either ID.

## Save a revision

Use **Import ROM revision** for an existing file. To archive changes from Editor, use **Archive open ROM as revision**. Supply a meaningful label and notes, for example `Baseline before sensor replacement`. The archive stores a copy, origin, size and SHA-256 digest. Identical files are rejected as duplicates.

Use **Open in Editor** to load a stored copy, **Compare previous** to inspect differences, or **Edit** to revise the notes. Use **Save as** for changes to a stored copy so the original stays intact. A numbered file produced by the tuning workflow is separate from a filed revision. Import it if you want it listed under the vehicle.

## Find recordings and reports

A completed recording is filed automatically when the open vehicle and connected ECU match. Wait for the **filed to vehicle** message before disconnecting. If filing fails, follow the path beside REC. To file an existing recording, use **Import log file** with the matching ECU connected. Use **Compare** to open a log comparison. Diagnostic history is available from Diagnostics even when disconnected.

| Location | Contents |
| --- | --- |
| `%USERPROFILE%\Documents\RLiveTuner\Manager` | Default store, saved profiles and dashboard settings |
| `<root>\vehicles\<id>` | Vehicle record, tune and log indexes, archived copies and diagnostic reports |
| `<root>` | Suggested destination for timestamped ECU reads, unless you choose another folder |
| `%APPDATA%\RLiveTuner\sessions` | Temporary and unfiled recordings |
| `%APPDATA%\RLiveTuner` | Application configuration, logs and audit records |

Back up the entire store and any separately saved ROMs with the app closed. Deleting a vehicle or revision can remove archived files. Check the target before confirming deletion. Remove owner details, VINs and personal paths from files you intend to share.
