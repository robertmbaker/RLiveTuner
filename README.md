# RLiveTuner

Free, open-source Subaru ECU logging, diagnostics and calibration software for 64-bit Windows. This Rust rewrite builds on Shamit Som’s [PyRRhic](https://github.com/Shamtam/PyRRhic). It includes a simulator, recording comparison, a ROM editor, and optional AI and MCP tools.

**AI-assisted development.** We used AI tools to write parts of RLiveTuner’s code, create tests, and draft documentation. You can log data, review diagnostics, and edit calibration tables without enabling AI.

**[Tune Assist](docs/guide/tune-assist.md)** adds nine logging profiles, local analysis of live and recorded data, and optional AI explanations in Logger. Experimental MAF and VE trials require individual approval and a verified MerpMod configuration. Monitoring and rollback have been tested in simulation only.

**Early alpha.** We’ve successfully bench tested three Subaru Legacy and Liberty ROMs, **A2TB000N**, **A2UI001L** and **A2UG002T**. Check the ROM and ECU IDs in the [bench compatibility table](docs/guide/bench.md#bench-tested-roms). A successful bench test does not establish roadworthiness or emissions compliance.

## [User guide](docs/guide/README.md)

Start with a [simulated session](docs/guide/start.md), then [organize vehicle records](docs/guide/vehicles.md), [record data](docs/guide/logging.md) and [compare logs](docs/guide/telemetry.md). The guide also covers [wideband sensors](docs/guide/wideband.md), [diagnostics](docs/guide/diagnostics.md), [map editing](docs/guide/editor.md), [patching](docs/guide/patching.md), [bench wiring](docs/guide/bench.md), [bench tuning](docs/guide/tuning.md), [microSD logging](docs/guide/sd.md), [copilot and MCP](docs/guide/automation.md) and [troubleshooting](docs/guide/troubleshooting.md).

## Safety and legal notice

This experimental software can render an ECU inoperable, damage a vehicle or engine, and create a risk of serious injury. Preserve a known-good backup and have an independent recovery method before considering any modification. Do not rely on the software or AI suggestions for safety-critical decisions. Never operate the interface while driving.

The project is intended for authorized bench research and lawful testing. Verify local emissions, equipment, inspection and road-use requirements before making changes. Off-road use alone does not guarantee legality. Do not disable legally required emissions or safety systems. You are responsible for your own modifications and compliance with applicable laws.

RLiveTuner is provided **as is, without warranty**, including implied warranties of merchantability or fitness for a particular purpose, to the extent permitted by law. See [AGPL §§15–17](LICENSE) for warranty and liability terms. These safety recommendations do not add restrictions to the software licenses.

## Start in simulation

Install stable Rust for the x86_64-pc-windows-msvc target, Visual Studio C++ build tools and a Windows SDK. From the source root run

```powershell
cargo build --locked --release -p rt-app
cargo run --locked --release -p rt-app -- --driver mock
```

The executable is in `target/release/rt-app.exe`. The app opens on **Vehicles** with the last vehicle remembered. It preselects an available OpenPort 2.0 or falls back to mock. Connection always requires **Connect**. Use `--driver mock` for simulation or `--tab logger` to start in Logger.

Run `cargo test --locked --workspace -- --test-threads=1` for the default suite. Tests that need hardware or private files are reported as ignored, with the reason. Run those that only need files with `cargo test --locked --workspace -- --test-threads=1 --ignored private_files`. Do not run every ignored test at once, because some of them write to a connected ECU.

## From ECU read to a reviewed write

1. Connect the supported bench ECU and choose **Read ECU into Editor**. Confirm the proposed timestamped backup path in the Manager folder or choose another new file. Stop logging, confirm the bench precautions and select **Read full ECU flash**. **Open file instead** starts with an existing ROM.
2. When the read completes, turn the ignition off and back on, then disconnect and reconnect to the same ECU. The editor loads the backup with your configured definitions. If needed, select the matching XML or folder and choose **Open ROM**. The original backup is protected from overwriting.
3. Wait for the ROM identity check. For **Standard reflash**, edit the ROM and choose **Prepare ROM for write**. For **Live tuning**, finish all RAM edits, wait for pending operations to finish, stop logging and choose **Capture RAM & review write**. This refreshes the live tables and merges them into the edited ROM. Unmatched tables stop preparation.
4. Review the separately saved numbered binary, target and checksum. A prepared file or dry run does not program the ECU. Use the verified local kernel and the separate write confirmation on supported hardware. Maintain stable power through verification and follow the displayed result before cycling the ignition.

**Power loss can erase RAM-only edits.** Capture and write the completed tune before ending the session. If writing is unavailable, preserve the revision on disk. Never assume a saved file is running on the ECU.

## Choose a flash kernel

Open **Diagnostics > Subaru ECU flash kernel**. On a matching ECU (SH7058 flashed over ISO 15765: the 13 ROMs MerpMod supports, or any ECU ID your ECUFlash definitions list as `subarucan`), the app prefers the verified local read/write kernel when available and otherwise selects the bundled read kernel. Connecting alone never starts a read or write. A new connection resets the confirmations and rechecks compatibility.

While disconnected you can filter the catalog by vehicle example, ECU processor or transport. Model and year are only clues. The A2TB000N bench ECU uses ISO 15765. The similarly named SH7058 raw CAN kernel did not respond on this ECU.

- **Experimental read** uses the included SH7058 ISO 15765 build with a compatible adapter. This build is untested on hardware. Its reads cannot authorize writing or automatic restore.
- **Reference** entries show the seven other bundled Subaru ECU kernels. They cannot be uploaded until the matching transport, memory layout and ECU identity have been validated.
- **Verified local read/write** uses the exact [bench build](crates/rt-comms/kernels/PROVENANCE.md). The app checks `RLIVETUNER_KERNEL` if set, otherwise it checks `%LOCALAPPDATA%/FastECU/0.1.0-beta.5/kernels/ssmk_can_tp_sh7058.bin`. Only the known length and SHA-256 enable writes. Before it erases anything, the app refuses a ROM whose boot code is for another type of ECU. Only the 2008 Legacy 2.5 GT Limited ECU is bench tested, with A2TB000N and A2UG002T. The bundled image with the same filename has a different SHA-256.

## Optional local resources

The desktop source package excludes MerpMod firmware, vehicle ROM images, definition packs and proprietary utilities. No such files are needed to compile the application.

- **Push channels.** Separate channel lists for [A2TB000N](crates/rt-core/src/push_v2_a2tb000n.tsv), [A2UI001L](crates/rt-core/src/push_v2_a2ui001l.tsv) ([larger RAM window](crates/rt-core/src/push_v2_a2ui001l_large.tsv)) and [AZ1G202G](crates/rt-core/src/push_v2_az1g202g.tsv) are built in. The A2TB000N list was compiled for this app from parameters found in the RomRaider and EcuFlash definitions, and the others are based on it. The ECU’s Push v2 beacon selects the matching list. For other MerpMod builds, RLiveTuner learns the list from the `push_v2.tsv` beside the ROM’s `.patch` file. Push needs compatible MerpMod firmware. Four channels work without logger definitions. The others need logger definitions that list them.
- **Definitions.** Supply your own compatible definitions folder via `--defs` or `RLIVETUNER_DEFS`. A ROM can be opened separately. [SubaruDefs](https://github.com/Merp/SubaruDefs) and [RomRaider](https://www.romraider.com/) are reference projects. Check the terms covering your specific files.
- **Live RAM tuning.** Requires compatible modified [MerpMod](https://github.com/Shamtam/MerpMod/tree/aijmod) firmware. The public upstream branch alone does not reproduce the tested Legacy setup. No compatible firmware release is included or promised.
- **AI.** Optional services may receive the information you send to them. Review provider terms before sending vehicle or personal data. The MCP listener defaults to loopback.

## Windows installer

Run `python tools/build_installer.py` from a Git checkout on Windows x64 with
Python 3.11+, the Rust MSVC toolchain, Visual Studio C++ build tools and the
.NET SDK. The first build installs WiX 5.0.2 locally under `target/wix`.
The script builds the locked release with a static C runtime and puts the
versioned MSI, matching source archives and notices in `target/publication`.
Distribute the unsigned MSI with both ZIPs.

Double-click the MSI and approve the administrator prompt to install for all
users. Launch **RLiveTuner** from Start. Install hardware drivers separately.
Use Windows Settings > Apps to uninstall. Increase the workspace version
before shipping an upgrade.

## License and source

RLiveTuner is free software. You may redistribute and modify the application under the GNU Affero General Public License as published by the Free Software Foundation, version 3 or any later version. See [LICENSE](LICENSE) and [third-party notices](THIRD_PARTY.md) for retained component terms. Each binary release should be accompanied by its matching source package, dependency sources and notices. If you offer a modified version for remote network interaction, provide those users the corresponding source as required by AGPL §13.

For maintainers, run `py -3.13 tools/package_desktop.py` from a Git checkout with the locked Windows dependencies cached. The script requires Python 3.11 or newer. It creates a desktop source archive, a separate archive of original Cargo dependency sources and a notice file under `target/publication`. Distribute both archives alongside matching binaries. Keep LICENSE, LICENSES, THIRD_PARTY.md and DEPENDENCY-NOTICES.txt with the executable. The dependency archive contains original .crate tarballs, not an offline Cargo registry.

Independent community project. Subaru and other product names identify compatibility and remain the property of their respective owners. No manufacturer affiliation or endorsement is implied.
