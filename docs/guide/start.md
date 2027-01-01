# First session

[User guide](README.md) · [Vehicles and files](vehicles.md)

## Build on 64-bit Windows

Install stable Rust for `x86_64-pc-windows-msvc`, Visual Studio C++ build tools and a Windows SDK. Open PowerShell in the repository root.

```powershell
cargo build --locked --release -p rt-app
.\target\release\rt-app.exe --driver mock
```

On startup, **Vehicles** opens with the previously selected vehicle remembered. The adapter list prefers a detected OpenPort 2.0 and otherwise selects mock. Explicit `--driver` and `--tab` options override those defaults. No connection starts automatically.

![Vehicles selected on the tab bar alongside Logger, Telemetry, Editor, Diagnostics and SD LogCfg.](images/start-tabs.png)

1. For a trial, use a separate practice vehicle or leave the vehicle unselected. A saved vehicle can acquire the connected ECU ID.

   ![Bottom bar with mock selected, no adapter connected and Connect available.](images/start-connect.png)
2. Confirm **mock** in the bottom bar. Choose **Connect** and check the interface and ECU ID.

   ![Attached mock ECU with ID 52125A5007 and zero samples before starting Logger.](images/start-attached.png)
3. Open **Logger**, click **Poll** on a few channels and choose **Start**. The sample count should increase. **Record** starts a separate file. See [recording a session](logging.md).

   ![Active recording with a CSV filename, Add marker and Stop recording.](images/logging-record.png)
4. End the recording, wait for the save message, then **Stop** and **Disconnect**. The adapter can remain selected while disconnected.

The simulated ECU supports test data, diagnostics and RAM tuning with matching test definitions.

The **27** padlock in the status bar shows ECU security access for the current session. Clicking it requests access on the controller. Leave it alone during ordinary logging and offline practice. Its state does not certify ROM compatibility or authorize a flash.

## Use your own definitions

ROM definitions identify calibrations and describe map locations, dimensions and units. Logger definitions describe available live channels. Loading one does not guarantee the other is available. Supply compatible, legally obtained definitions. Begin with the folder that contains the relevant ROM XMLs and inherited definitions.

```powershell
.\target\release\rt-app.exe --driver mock --tab editor --defs "D:\Subaru\Defs" --rom "D:\Tunes\baseline.bin" --open
```

Replace both example paths. Without `--open`, the paths just populate the Editor fields. Startup logger discovery searches for `logger_*.xml` under `logger` or `RomRaider\logger` from the definitions location and its parents. Built-in parameters remain available when discovery fails. Restart with the correct definitions root if Logger is missing channels.

| Option | Effect |
| --- | --- |
| `--driver mock` or `--driver openport` | Select the simulator or physical adapter |
| `--tab` | Use `vehicles`, `logger`, `telemetry`, `editor`, `diagnostics` or `sd` |
| `--hz 30` | Request the polling rate. Actual rates depend on channel count and transport |
| `--defs` | Set the definitions location, overriding `RLIVETUNER_DEFS` |
| `--rom`, `--open`, `--map "Table name"` | Supply an image, open it at launch and optionally open a named table |

## Connect a car or a bench ECU

Close other utilities using the adapter. Plug the adapter into the diagnostic socket and switch the ignition on, or check the [bench wiring and supply](bench.md). Verify the Windows COM port and the vehicle record. Select **openport**, then **Connect**. Compare the ECU ID and [ECU-reported VIN](vehicles.md#identify-a-vehicle-with-openport) to your records. If automatic detection fails, see [adapter troubleshooting](troubleshooting.md).

On a supported connection, **Read ECU into Editor** is the recommended first step. **Open file instead** uses an existing image. Choose **Later** for logging or diagnostics. Read [how to read and write an ECU](tuning.md) before starting a full read. It stops the ECU application until you cycle the ignition, so keep the engine off.
