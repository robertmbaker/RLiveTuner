# Set up a Subaru ECU on the bench

[User guide](README.md) · [First session](start.md) · [Read, tune and write an ECU](tuning.md)

You do not need a bench to use RLiveTuner. It connects to a car through the diagnostic socket, and [reading and writing](tuning.md) work there too. A bench lets you try things on an ECU that no car depends on.

## Bench-tested ROMs

| ROM ID | ECU ID | Subaru application |
|---|---|---|
| `A2TB000N` | `52125A5007` | 2008 Legacy 2.5 GT Limited |
| `A2UI001L` | `4B12785207` | 2007 Legacy GT spec.B |
| `A2UG002T` | `4B52584207` | 2007 Liberty GT (Australia) |

All three ROMs have worked on the same bench ECU. Check the exact ROM ID before selecting definitions or firmware. Flashing, Push telemetry and live tuning have separate requirements.

## A2TB000N bench setup

The wiring and power instructions below describe the project's 2008 Subaru Legacy 2.5 GT Limited bench ECU (H4DOTC, Denso SH7058, ECU ID `52125A5007`). The goal is to power the ECU, simulate the ignition switch and read its identity over CAN without a vehicle. [K-Line requires different wiring and software](#what-changes-for-k-line).

The bench uses only power, grounds, CAN high and CAN low. There are no sensors, injectors, ignition coils, throttle body or other vehicle modules attached. Missing equipment can produce fault codes and implausible readings. A successful connection establishes communication only.

## What the workstation controls

These are the devices used on this bench. The model names and link identify the hardware so others can interpret the wiring and commands. They are not endorsements.

| USB connection | Equipment on this bench | Function |
| --- | --- | --- |
| Supply | Korad KA3005D, connected directly to the workstation over USB | PowerShell enables or disables the DC output. This controls the whole harness. Check the model label and USB interface on your own unit before using the commands below. |
| Ignition | [Single-channel USB relay used here](https://www.amazon.com/dp/B0BXDNNJ8K) | PowerShell opens or closes a contact in the switched positive lead. USB powers the relay electronics. The bench supply provides ECU power. |
| Diagnostics | Tactrix OpenPort 2.0 | The cable plugs into a female OBD-II socket at the end of the harness. Its USB connection carries diagnostic traffic to RLiveTuner. |

For an equivalent setup, use a regulated, current-limited DC supply, a relay with isolated contacts rated for the DC load and inrush, and an interface supported by the software. Use matching ECU pigtails, insulated splices, strain relief, a multimeter and a fuse near the supply positive terminal. Size protection for the smallest conductor and connector on each branch. Protect smaller branches separately as needed.

## Wire the harness

**Disconnect the DC output and USB devices before wiring.** Confirm the exact ECU, market, engine, transmission and connector drawings in the applicable factory manual. Other Subaru ECUs can share a connector shell and use different pin assignments. Never locate a terminal by wire color alone.

![CAN bench schematic showing fused DC power, the normally open ignition contact, ECU power and ground terminals, CAN pair and the five populated OBD-II cavities.](images/bench-wiring.png)

[Open the full-size schematic](images/bench-wiring.png)

**The USB relay switches only B135-19.** With the supply on, B134-7 and B135-2 stay powered through the entire key cycle. Turning the key off leaves the ECU main feeds, backup feed and OBD-II socket energized. Disable the supply output to remove harness power.

In the car, the main relay feeds B134-7 and B135-2, and the ECU controls shutdown through B136-23. If your test needs factory shutdown behavior, reproduce the factory relay circuit. Never apply battery voltage directly to the relay control output.

### ECU connections

Subaru calls the ECU the engine control module (ECM). In the manual, A = B134, B = B135, C = B136 and D = B137. For example, C27 means cavity 27 of B136. Match the connector key and cavity numbers to the manual before deciding which way to count.

| Circuit | ECU terminal(s) | Bench connection |
| --- | --- | --- |
| Backup power | B135-5 | Fused positive, live even with the key off |
| ECM main power | B134-7 and B135-2 | Fused positive, upstream of the relay. Both stay powered with the key off. |
| Ignition input | B135-19 | Fused positive to relay COM, then normally open (NO) to the ECU. Leave normally closed (NC) insulated and unused. |
| Throttle motor supply | B136-1 | Leave disconnected on this bench. |
| Engine grounds | B134-5, B137-7, B137-2, B137-1, B137-3 | Run all five returns to the supply negative bus. |
| Body ground | B136-6 | Same negative bus |
| CAN high (+) | B136-27 | OBD-II pin 6 |
| CAN low (−) | B136-35 | OBD-II pin 14 |

The manual also identifies B137-6 and B137-26 as ignition-system grounds. The factory diagram routes these to the ignition coil circuit. Keep them distinct from the five engine grounds. Leave unused wires individually insulated. Never use sensor returns or shields as power grounds, or feed 12 V into 5 V references.

### OBD-II socket and CAN termination

Look **into the female socket where the adapter plugs in**, wide edge up. The top row runs 1–8 from left to right and the bottom row runs 9–16. The wiring side is mirrored. Verify the molded numbers with a meter.

| Socket pin | Function | Connection |
| --- | --- | --- |
| 4 | Chassis ground | Supply negative |
| 5 | Signal ground | Same negative bus, with its own lead |
| 6 | CAN high | B136-27 |
| 14 | CAN low | B136-35 |
| 16 | Battery positive | Fused positive, upstream of the key relay |

Leave the other cavities empty for this CAN harness. The Subaru factory socket also lists power on pin 1 and a Subaru Select Monitor signal on pin 7. Do not bridge pin 1 to 16 or copy optional vehicle circuits into this harness.

**No external CAN termination resistors were added to this harness.** This does not establish what termination is present inside either device. On another setup, check both endpoints before deciding whether to add resistors.

Keep the CAN wires short and twisted together. Ending the harness in a socket does **not** provide electrical termination. A typical high-speed CAN bus has one 120 Ω resistor across high and low at each physical end.

With all power removed, including USB, verify zero voltage before measuring resistance between pins 6 and 14. With both endpoints attached, about 60 Ω is consistent with two 120 Ω terminators in parallel. About 120 Ω suggests one. An open reading suggests missing termination or a broken connection. Investigate a near-short before powering up. Check device documentation and add only missing termination at the appropriate end. Never connect a terminator to ground.

## Check the harness before connecting the ECU

1. **Check continuity unpowered.** Leave the ECU and adapter unplugged. Trace each cavity to the table above. Check for shorts between positive and ground, either CAN wire and power, and adjacent cavities. Confirm COM–NO is open with the relay off.
2. **Set the supply.** Start with the output disabled. For this 12 V ECU, 12.0 V is within the manual's 10–13 V key-on, engine-off range. Check polarity and configure a conservative current limit appropriate to your ECU and wiring. The scripts below do not set either value.
3. **Test both key states with a meter.** With the ECU still unplugged, use supply negative as the reference. Turn on the output with the relay open. Verify supply voltage at OBD-II pin 16, B135-5, B134-7 and B135-2 with the relay both open and closed. B135-19 should have no supply feed until the relay closes. Cycle it once and confirm it opens again. Check the relay state after USB reconnection too.
4. **Remove power.** Turn off the relay and supply, unplug USB and verify zero volts. Fit the ECU and adapter, check CAN termination, then reconnect USB. Secure the ECU on a dry, nonconductive surface.
5. **Make a read-only test.** Enable the supply, then close the key relay. Stop if voltage collapses, current limiting persists, wiring warms up or the ECU repeatedly resets. In RLiveTuner select OpenPort, connect and read the ECU ID. Compare it to the donor's records. If there is no response, check voltage at the ECU under load, grounds, CAN polarity, termination and adapter selection before attempting anything else.
6. **Shut down.** Finish all transfers and disconnect in RLiveTuner. Open the key relay, allow shutdown to finish, then disable the supply. Confirm voltage has fallen before handling the harness. **Never cycle either control during an active transfer or flash operation.**

## PowerShell control

The repository includes [Korad-Output.ps1](../../tools/Korad-Output.ps1) for supply output and [Relay-Output.ps1](../../tools/Relay-Output.ps1) for ignition. Both accept `-State On` or `-State Off` and run independently of RLiveTuner. You can also switch the hardware manually.

| Local script | Example port | On | Off |
| --- | --- | --- | --- |
| `Korad-Output.ps1` | COM7 | ASCII `OUT1` | ASCII `OUT0` |
| `Relay-Output.ps1` | COM5 | Hex bytes `A0 01 01 A2` | Hex bytes `A0 01 00 A1` |

Both open a serial port at **9600 baud, 8 data bits, no parity, 1 stop bit**, no handshake and a 2-second write timeout. The supply takes raw ASCII without a newline. The relay takes four binary bytes. Each script writes once and closes the port. The console message confirms a write attempt, not the measured output or contact position.

Identify each port in Windows Device Manager by unplugging and reconnecting one device at a time with the harness unpowered. Check the manufacturer's protocol for each unit. Do not send trial commands to an unidentified port. The COM numbers are hardcoded. If yours differ, edit the port name in each script before running it.

Run each command separately from the repository’s `tools` directory. Pause to verify the indicated state before moving on.

```powershell
# Start with the supply output disabled. Open the ignition contact.
.\Relay-Output.ps1 -State Off

# Apply battery power. Check the key-off voltages.
.\Korad-Output.ps1 -State On

# Key on. Check voltage and current, then connect in RLiveTuner.
.\Relay-Output.ps1 -State On
```

For a **key cycle**, leave the supply on. After the operation permits a key cycle, switch the relay off, wait for the requested interval, then switch the relay on. The OpenPort socket, backup feed and both ECM main feeds remain powered. For **full shutdown**, finish the session and use these two steps separately.

```powershell
.\Relay-Output.ps1 -State Off
# Wait for ECU shutdown before removing battery power.
.\Korad-Output.ps1 -State Off
```

## What changes for K-Line

A K-Line bench still needs the correct battery, switched ignition, main feeds and grounds for its own ECU. Start again with that ECU's manual. The Legacy pin assignments above are specific to this CAN example.

| Item | CAN example | K-Line bench |
| --- | --- | --- |
| Diagnostic wires | Differential pair on pins 6 and 14 | Single bidirectional K wire to pin 7. Wire L to pin 15 only if the ECU requires it for initialization. |
| Electrical interface | High-speed CAN transceiver and end termination | Automotive K-Line transceiver with the specified idle pull-up. No CAN termination resistors on K or L. Never connect a USB serial logic pin directly. |
| Protocol | ISO 15765 on the tested ECU | Verify Subaru SSM, ISO 9141 or ISO 14230 requirements, initialization sequence, baud rate and adapter driver support for the specific ECU. |
| Test scope | RLiveTuner's primary hardware path | Verify software support for the exact operation before testing. A compatible cable alone does not establish K-Line support. |

For this Legacy the manual labels B136-16 as the SSM communication line and DLC pin 7 as the SSM signal. These are reference points only. They do not establish a tested K-Line workflow. Never join CAN high or low to K-Line.

## Factory references

Use the **2008 Subaru Legacy/Outback service manual**, *Engine (Diagnostics), H4DOTC*, in the matching edition. The PDF page numbers below are one-based in the supplied `2008.pdf`. The section and figure numbers are useful when another edition has different pagination.

| Printed section | PDF pages | Check |
| --- | --- | --- |
| EN(H4DOTC)(diag)-17 through -21 | 1243–1247 | ECM I/O Signal, connector views EN-05288, supply inputs, ignition, grounds and CAN polarity |
| EN(H4DOTC)(diag)-23 and -24 | 1249–1250 | EN-05714 and EN-05715, backup supply, ignition switch, main relay and throttle relay |
| EN(H4DOTC)(diag)-27 | 1253 | EN-05718, CAN terminals and engine grounds |
| EN(H4DOTC)(diag)-29 | 1255 | Data Link Connector, EN-04893, socket orientation and pin functions |
