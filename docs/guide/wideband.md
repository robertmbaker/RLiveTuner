# External wideband input

[User guide](README.md) · [Logger and gauges](logging.md)

Open **Logger → Setup** and expand **External wideband**. RLiveTuner can receive one independent serial stream, read a wideband signal through the ECU, or compare the two.

**Physical controller qualification is still pending.** Verify readings against the controller before relying on them. The examples below use the built-in simulator and a demo vehicle. No physical controller was connected.

## Try the simulator first

1. Select **mock** in the bottom bar and choose **Connect**. Return to **Logger → Setup → External wideband**. The scenario menu appears once the mock ECU connects.
2. Choose **AEM UEGO AFR · 9600** and leave the port at **Select port**. The simulator needs no serial device.
3. Select **Serial primary**, **TGV left** and **disagreement**. Keep the default voltage conversion and the **0.050 λ** disagreement threshold.

![External wideband setup with no port selected, Serial primary, TGV left and the disagreement scenario.](images/wideband-simulator.png)

Choose **Simulate wideband**, then **Start** to begin logging. The header should say **SIMULATED**. In this scenario, the red warning is expected.

![Simulated stream reporting lambda 1.000, 14.70 AFR and a warning that the serial and ECU readings disagree.](images/wideband-disagreement.png)

### Read the comparison

Look for channels prefixed with `SIM` in the gauges. The simulator sends **1.00 λ** over serial and **0.80 λ** through the ECU input. The difference of **0.20 λ** exceeds the **0.05 λ** threshold, so **WB Disagreement** reads **1**.

![Live gauges with the SIM channels after the selected ones: WB ECU at 0.80, WB Measured and WB Aligned Target at 1.00, WB Error at zero and WB Disagreement at 1.](images/wideband-gauges.png)

**Why is WB Error zero?** The selected primary reading matches the target. The disagreement flag compares the two sensors, so it can still be set. Plot **SIM External Wideband Lambda** and **SIM WB ECU** together in [Telemetry](telemetry.md) to compare them over time.

### Try a delayed measurement

1. End the recording if one is running. Choose **Stop**, then **Disconnect wideband** to return to the setup controls. Leave the mock ECU connected.
2. Choose **delayed** and set **Target lookback** to **0 ms**. Choose **Simulate wideband**, then **Start** and **Record**. Record a few cycles.
3. End the recording and repeat with **200 ms** as shown below. Compare **SIM WB Measured**, **SIM WB Aligned Target** and **SIM WB Error** across the two takes.

![Delayed scenario with Target lookback set to 200 ms and Serial primary selected.](images/wideband-lookback.png)

The simulated measurement trails the target by 200 ms. The second take should show a smaller error because RLiveTuner compares each measurement with an earlier target. Lookback leaves the recorded timestamps unchanged. The simulator tests decoding and analysis only.

## Connect a controller

End any simulation and disconnect the mock ECU. Open the intended vehicle. In **Logger → Setup → External wideband**, choose **Scan ports** and select the controller's dedicated port. RLiveTuner excludes identified OpenPort adapters. **COM7** is an example. Use the port assigned to your controller.

![Controller setup showing AEM UEGO AFR at 9600 baud, example port COM7, Stoich AFR 14.70, Save for vehicle and Connect wideband.](images/wideband-controller.png)

Match the controller's configured output format and display scale. All serial modes use 8 data bits, no parity and one stop bit.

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

1. Connect the ECU and enable the source channels in **Logger**. Choosing a source in **Analysis** does not start polling it.
2. Choose **Serial primary** to use the connected controller as the measurement, or **ECU primary** for an ECU-only analog setup. Select the wired ECU input when comparing both sources.
3. For an analog input, expand **Voltage calibration · V → λ**. Check the **LC-1 output 2** or **AEM X-Series** preset against the controller's programmed analog output. For a custom curve, use **+ point** to enter 2–16 points in ascending voltage order. **Add offset** adjusts the voltage before conversion. Readings outside the curve produce gaps.

![ECU primary with TGV left, the closed-loop comparison enabled and voltage calibration expanded to show the preset buttons and two voltage points.](images/wideband-calibration.png)

The example uses **ECU primary** and **TGV left**. Enable the closed-loop comparison only if you also log `Closed Loop Fueling Target (4-byte)*`. Choose **Save analysis** to keep these settings separately from the serial port settings. Choose **Start analysis**, then **Start** logging.

### Interpret the channels

- **WB Serial Minus ECU** is the signed lambda difference. **WB Disagreement** becomes 1 above the configured absolute tolerance.
- **WB Error** subtracts the selected target from measured lambda. Positive values mean leaner than that reference. Percent error divides the difference by the target and multiplies by 100.
- **WB Aligned Target** is the target selected using **Target lookback**. Interpret the closed-loop fueling target only during closed-loop operation. It cannot represent all commanded fueling modes.

The software performs no automatic mixture correction. Stop analysis and check the source if the two measurements disagree.
