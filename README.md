# RLiveTuner

Free, open-source Subaru ECU logging, diagnostics and calibration software for 64-bit Windows. This Rust rewrite builds on Shamit Som’s [PyRRhic](https://github.com/Shamtam/PyRRhic). It includes a simulator, recording comparison, a ROM editor, and optional AI and MCP tools.

**AI-assisted development.** We used AI tools to write parts of RLiveTuner’s code, create tests, and draft documentation. You can log data, review diagnostics, and edit calibration tables without enabling AI.

**Early alpha.** Hardware testing has been limited to a bench ECU from a 2008 Subaru Legacy 2.5 GT Limited. No other vehicle or ECU combination is verified. A successful bench test does not establish roadworthiness or emissions compliance.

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

The executable is in `target/release/rt-app.exe`. Run `cargo test --locked --workspace -- --test-threads=1` for the default suite. Hardware and private fixture tests require separate equipment and data. Keep the mock driver selected for offline evaluation.

## Optional local resources

The desktop source package excludes firmware, ROM images, definition packs, the expanded logger catalog, proprietary utilities and third-party kernel binaries. No such files are needed to compile the application.

- **Definitions.** Supply your own compatible definitions folder via `--defs` or `RLIVETUNER_DEFS`. A ROM can be opened separately. [SubaruDefs](https://github.com/Merp/SubaruDefs) and [RomRaider](https://www.romraider.com/) are reference projects. Check the terms covering your specific files.
- **Live RAM tuning.** Requires compatible modified [MerpMod](https://github.com/Shamtam/MerpMod/tree/aijmod) firmware. The public upstream branch alone does not reproduce the tested Legacy setup. No compatible firmware release is included or promised.
- **Expanded Push v2.** Without a separately supplied, verified `RLIVETUNER_PUSH_CATALOG` TSV, only the built-in signal bindings are available. Restart after changing the setting. An arbitrary XML or TSV cannot replace that catalog.
- **Flash functions.** When a kernel upload is required, the user must independently obtain a lawfully usable compatible [FastECU](https://github.com/miikasyvanen/FastECU) kernel and set `RLIVETUNER_KERNEL` to its file path. The application checks the exact byte length and SHA-256 before upload. No kernel is downloaded automatically.
- **AI.** Optional services may receive the information you send to them. Review provider terms before sending vehicle or personal data. The MCP listener defaults to loopback.

## License and source

RLiveTuner is free software. You may redistribute and modify the application under the GNU Affero General Public License as published by the Free Software Foundation, version 3 or any later version. See [LICENSE](LICENSE) and [third-party notices](THIRD_PARTY.md) for retained component terms. Each binary release should be accompanied by its matching source package, dependency sources and notices. If you offer a modified version for remote network interaction, provide those users the corresponding source as required by AGPL §13.

For maintainers, run `py -3.13 tools/package_desktop.py` from a Git checkout with the locked Windows dependencies cached. The script requires Python 3.11 or newer. It creates a desktop source archive, a separate archive of original Cargo dependency sources and a notice file under `target/publication`. Distribute both archives alongside matching binaries. Keep LICENSE, LICENSES, THIRD_PARTY.md and DEPENDENCY-NOTICES.txt with the executable. The dependency archive contains original .crate tarballs, not an offline Cargo registry.

Independent community project. Subaru and other product names identify compatibility and remain the property of their respective owners. No manufacturer affiliation or endorsement is implied.
