# Third-party notices

RLiveTuner contributors ported and modified the desktop code in Rust beginning in 2026. The initial Rust baseline was recorded on 2026-10-26. Changes through 2026-12-16 include the Rust data model, simulator and transport, native UI, logging and comparison, live tuning integration, external resource validation and AI tools. This is a modified work, distributed without warranty. Source notices refer to upstream works and do not assign authorship of new contributions to upstream maintainers.

## PyRRhic

[PyRRhic](https://github.com/Shamtam/PyRRhic) by Shamit Som. Upstream notices in the source material include the following.

- Copyright (C) 2020 Shamit Som <shamitsom@gmail.com>
- Copyright (C) 2021 Shamit Som <shamitsom@gmail.com>
- Copyright (C) 2026 Shamit Som <shamitsom@gmail.com> (notice in the local OpenPort source)

PyRRhic is free software under the GNU Affero General Public License, version 3 or any later version. It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY, including the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See [the full license](LICENSE). RLiveTuner draws on both the upstream code and a locally modified Python tree. The [public revision](https://github.com/Shamtam/PyRRhic/tree/dacb86e8229e1e04e28f4ce370607cc6a40b60ef) does not contain every local addition.

## FastECU

[FastECU](https://github.com/miikasyvanen/FastECU) by Miika Syvänen and contributors, including work from the nisprog ecosystem by fenugrec and rimwall. The DensoCAN backup and write modules (December 2–3, 2026) and the K-Line modules (December 30, 2026) adapt FastECU protocols in Rust. FastECU-derived code retains its [GNU GPL v3 terms](LICENSES/GPL-3.0.txt). The combination with AGPLv3 code relies on §13 of both licenses. See also the separate kernel distribution below.

Eight unmodified Subaru ECU flash images from [FastECU-kernels](https://github.com/miikasyvanen/FastECU-kernels/tree/686043e2b11ef0d9097dbdc3ad96231dc07fff5b) are included under GPL v3. See [provenance and copyright notices](crates/rt-comms/kernels/PROVENANCE.md) and [corresponding source with build instructions](crates/rt-comms/kernels/fastecu/source.zip).

## SharpTune

[SharpTune](https://github.com/Merp/SharpTune) by Merrill A. Myers III and contributors. RLiveTuner's patch tools are a Rust reimplementation, made in December 2026, of the RomMod and EcuMapTools features at [revision ecabea8](https://github.com/Merp/SharpTune/tree/ecabea89615132dac2de37c05f72adae16d966d1). They are in `crates/rt-core/src/patching/`, `crates/rt-app/src/patch_cli.rs` and `crates/rt-app/src/patching_ui.rs`. SharpTune is licensed under GPL version 3 or later. SharpTune-derived code retains its [GNU GPL v3 terms](LICENSES/GPL-3.0.txt), or any later version. No SharpTune program file is included.

## Related projects

- [MerpMod](https://github.com/Merp/MerpMod) and [AijMod / Shamtam fork](https://github.com/Shamtam/MerpMod/tree/aijmod). Copyright (C) 2012–2013 Merrill A. Myers III. Contributions include Johnny Lloyd Wall, Adrian Pistritto and Shamit Som. The fork identifies GPL v3 or later in its source license. Its firmware has separate distribution notices. This desktop package contains no MerpMod firmware or firmware patch.
- [RomRaider](https://www.romraider.com/), [SubaruDefs](https://github.com/Merp/SubaruDefs) and [EcuFlash](https://www.tactrix.com/) are related tools or definition sources. RLiveTuner uses compatible formats and technical signal mappings. Rights to external tools, OEM images and definition sets are not granted by this project.

## Rust dependencies and assets

See the [Windows dependency inventory](docs/license-inventory.tsv) for versions, sources and declared terms. Where available, the Apache-2.0 option may be used for dual-licensed crates including self_cell. Combined requirements still apply. Preserve the generated dependency notices and the [Apache](LICENSES/Apache-2.0.txt) and [Boost](LICENSES/BSL-1.0.txt) texts with binary packages. The serialport crate is available in source form under MPL 2.0 through its corresponding version in the inventory and the matching source bundle.

The optional website uses [Alexander Rivera’s WRX photograph](https://unsplash.com/photos/yFSogTdWX9I) under the [Unsplash License](https://unsplash.com/license). Space Grotesk, Manrope and IBM Plex Mono are provided under SIL OFL 1.1 with their copyright and license files alongside the webfonts. These assets retain their separate terms.
