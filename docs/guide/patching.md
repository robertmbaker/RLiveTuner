# Patching

The **Patching** tab applies MerpMod patches to ROM files and removes them. MerpMod builds are finished from the command line. Together they replace SharpTune. Patching works with files only and never writes to an ECU.

A patched ROM can make an engine unsafe or leave an ECU inoperable. Keep the original ROM and a way to recover the ECU.

## Apply or remove a patch

1. Choose the **Patch file** and the **ROM file**. RLiveTuner shows what the patch is for and whether it fits the ROM or is already in it.
2. Click **Apply and save as…** or **Remove and save as…**. The result is a new file unless you choose to replace one.
3. Write the new ROM with **Write ROM file…** under **Vehicles → Tunes**, or open it in **Editor**. The checksum in the file is not corrected. RLiveTuner corrects it in memory whenever it writes a ROM to a supported ECU. With another flash tool, let that tool correct it.

Every original byte is checked before anything changes. A patch that does not fit lists the places that differ.

RLiveTuner also remembers which places the patch changes. When an ECU with that ROM is connected, **Patch capability evidence** in the Editor uses them to show which MerpMod features the ECU has. In the **ECU RAM** sidebar, hover over a feature to see the evidence. If it asks for a patch file, choose the `.patch` file of that ROM here once and reconnect.

## Choose the definitions once

A build adds logger, ECU and ECUFlash definitions for the new ROM. Under **Definitions for builds**, choose:

- **Definitions folder**: the SubaruDefs folder that contains `ECUFlash` and `RomRaider`. If the Editor already uses definitions from that folder, it is filled in.
- **Logger base**: the file in `RomRaider/logger` that the new logger definition extends, such as `logger_STD_EN_v290.xml`.
- **ECU base**: the file in `RomRaider/ecu/standard` that the new ECU definition extends. It must define the original ROM.

RLiveTuner remembers these for builds from the command line. A folder with only one possible file needs no choice.

## Build from a script

Builds have no button in the tab. The same program runs without a window:

```
rt-app.exe rommod hewbuild PATCH.mot ROM.bin Switch_Debug
```

`PATCH.mot` is the linker output. `ROM.bin` must be a copy of the original ROM, because it becomes the patched ROM. The current folder receives the finished `.patch`, `oem.bin`, `reverted.bin` and a copy of the patch in `CONFIG\CALID`. The definitions go to the `MerpMod` folders inside the definitions folder.

The command never asks a question. If a choice is missing or a check fails, it prints the reason, ends with exit code 1 and leaves the ROM as it was. These options replace the remembered choices for one run:

| Option | Meaning |
| --- | --- |
| `--defs FOLDER` | Definitions folder |
| `--logger-base FILE` | Logger base file |
| `--ecu-base FILE` | ECU base file |

Other commands are `test`, `apply`, `applied`, `remove`, `dump`, `baseline`, `define` and `baselinedefine`. They take the same values as in SharpTune. `rt-app.exe rommod --help` lists them. `apply` and `remove` change the ROM file itself.

`ecumaptool` writes a target header and linker script from an IDA map file. Values that are already in the header win over the map. It refuses to replace a file that has lines added by hand, unless you add `--force`.

## Differences from SharpTune

- No windows, donation request or selection dialogs.
- Two changes with the same name stop a build. SharpTune silently leaves out the second one.
- Changes that overlap stop a build.
- IDC script conversion is not included.

[Editor](editor.md) · [Read, tune and write](tuning.md) · [Guide contents](README.md)
