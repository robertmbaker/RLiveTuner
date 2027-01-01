# RLiveTuner user guide

RLiveTuner is an early Windows alpha for Subaru ECU logging, diagnostics and calibration. Start with the simulator. Three ROMs have passed [hardware tests](bench.md#bench-tested-roms): **A2TB000N**, **A2UI001L** and **A2UG002T**. [Other Subaru ECUs](tuning.md#which-ecus) work through your definitions, untested. A kernel name, vehicle year or matching connector alone cannot establish compatibility.

## Choose a task

| I want to… | Start here |
| --- | --- |
| Build the app, connect the simulator or set up OpenPort | [First session](start.md) |
| Keep vehicle records, revisions, logs and reports together | [Vehicles and files](vehicles.md) |
| Select channels, record CSV, add markers or configure alarms | [Logger and gauges](logging.md) |
| Review a stage log, ask for an explanation or evaluate a RAM trial | [Tune Assist](tune-assist.md) |
| Connect a wideband or practice with simulated measurements | [Wideband input](wideband.md) |
| Plot a log or compare two sessions | [Telemetry and comparison](telemetry.md) |
| Investigate a fault and preserve diagnostic history | [Diagnostics](diagnostics.md) |
| Open a ROM, change a map or compare revisions | [ROM editor](editor.md) |
| Apply, remove or build a MerpMod patch | [Patching](patching.md) |
| Wire a bench ECU and check power, ignition and CAN | [Bench ECU setup](bench.md) |
| Back up an ECU, capture live tables or review a reflash | [Read, tune and write an ECU](tuning.md) |
| Generate an OpenPort microSD configuration | [Standalone logging](sd.md) |
| Use the copilot or a local MCP client | [Copilot and automation](automation.md) |
| Find settings, resolve failures or report a bug | [Troubleshooting](troubleshooting.md) |

## First practice session

With **mock** selected, click **Connect**. In **Logger**, click **Poll** on engine speed and another changing signal, click **Start**, then **Record**. Click **Add marker**. Click **Stop recording** and wait for the file to finish saving before stopping the logger. In **Telemetry**, open that file and find your marker. This exercise requires no vehicle, ROM, definitions or AI provider.

![Logger with six simulated channels selected and one live gauge for each of them.](images/guide-logger.png)

The examples in this guide use the simulator and practice files. The values shown are for learning the controls.

## Before working with hardware

Work on a car or ECU that you own or are authorized to work on, with a stable supply and a separate recovery method. In a car, connect a battery charger before you flash, and follow [the preparation list](tuning.md#before-you-flash-a-car). Keep a verified original backup outside the working folder. A failed write can leave an ECU inoperable. Never operate the interface while driving. Read the [safety and warranty notice](../../README.md#safety-and-legal-notice) before connecting hardware.

The [project overview](../../README.md) lists optional components, license terms and build instructions. The guide describes the development version. There is no published binary release yet.
