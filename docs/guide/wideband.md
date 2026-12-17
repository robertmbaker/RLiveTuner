# External wideband input

[User guide](README.md) · [Logger and gauges](logging.md)

RLiveTuner can receive one independent serial wideband stream. Physical controller qualification is still pending. Verify readings against the controller before relying on them.

## Try the simulator first

1. Select **mock**, connect, and open **Logger → External wideband**. Leave the COM port empty.
2. Choose a protocol, **TGV left**, **Serial primary** and the **disagreement** scenario. Keep the default voltage conversion for this exercise.
3. Choose **Simulate wideband**, then **Start** logging. Look for channels prefixed with `SIM`. Plot serial and ECU values together.
4. Try **delayed**. Compare target lookback of 0 and 200 ms in separate takes. The synthetic measurement lags its target by 200 ms.
5. End REC before changing settings. A simulation tests the decoder and analysis, without verifying physical sensors.

## Connect a controller

Use **Scan ports** and select the controller's dedicated port. Identified OpenPort adapters are excluded. Match the controller's configured output format and display scale. All serial modes use 8 data bits, no parity and one stop bit.

| Format | Baud | Expected data |
| --- | ---: | --- |
| AEM AFR | 9600 | Numeric AFR followed by a line ending |
| AEM lambda | 9600 | Numeric lambda followed by a line ending |
| AEM status | 19200 | Tab-separated lambda, `Ready` and `No-errors` |
| Innovate MTS | 19200 | Normal LC-1 oxygen reading first in a packet. Headerless LM-1 is unsupported |

Set stoichiometric AFR to the controller's conversion scale. For example, on a 14.7 display scale, 14.7 AFR corresponds to lambda 1.0. **Save for vehicle** stores the settings. **Connect wideband** opens the receive-only reader. Selecting another vehicle disconnects it.

Check the values and sample age in the header. Start ECU logging for gauges, Telemetry and CSV. Invalid readings and observations older than 500 ms produce gaps. Age measures time since host receipt. It cannot measure sensor or exhaust delay. A plausible numeric output can still conceal a controller fault.

## Compare serial, ECU and target measurements

Select the matching TGV or verified MerpMod channel in Poll or Push. Check the actual sensor wiring, firmware assignment and units. The open-ROM assignment display describes a file. An unused connector or a field called lambda is insufficient evidence of a valid measurement.

Choose the primary source, configure the secondary source if used and select **Start analysis**. For ECU-only analog data use **ECU primary**. Check the preset against the programmed analog output or enter 2–16 ascending voltage points with the correct correction. The converter does not extrapolate beyond the defined range. Save the analysis settings separately from the port.

- **WB Serial Minus ECU** is the signed lambda difference. **WB Disagreement** becomes 1 above the configured absolute tolerance.
- **WB Error** subtracts the selected target from measured lambda. Positive values mean leaner than that reference. Percent error divides the difference by the target and multiplies by 100.
- Target lookback selects an earlier target sample. It does not shift recorded rows. Interpret the closed-loop fueling target only during closed-loop operation. It cannot represent all commanded fueling modes.

The software performs no automatic mixture correction. Stop analysis and check the source if the two measurements disagree.
