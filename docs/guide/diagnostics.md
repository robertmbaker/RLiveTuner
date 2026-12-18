# Diagnostics and fault history

[User guide](README.md) · [Vehicle records](vehicles.md) · [Full ROM backup](tuning.md)

## Capture evidence first

1. Open a saved vehicle and connect its matching ECU. Check the displayed ECU ID against the vehicle. For physical diagnostics, stop logging, secure the vehicle or bench, and keep ignition on with the engine off.
2. Open **Diagnostics** and choose **Read DTCs** under **Diagnostic trouble codes**. The flash controls are separate from fault scanning.
3. Optionally enter the odometer reading in whole US miles. Choose **Scan and save**. A successful scan files a report under this vehicle's `dtc-reports` directory.

   ![Simulated scan for the practice vehicle with 84,200 miles entered and Scan and save available.](images/diagnostics-mileage.png)
4. Select a row in **DTC history** to review scan time, mileage, ECU, source, code descriptions and available freeze data. Reopen it offline later. Capture another report after the repair.

   ![DTC history showing a saved scan with two trouble codes.](images/diagnostics-history.png)

A fresh scan reads active Subaru SSM faults independently of the Logger cache. Matching logger definitions are required for decoding. A code can be **Active**, **Stored**, or both. The count includes each distinct code once. A simulated report is labeled. Older reports may contain active codes only.

In this simulated report, P0171 counts once even though it is both active and stored. The freeze frame for P0301 shows 2,240 rpm, 88 °C and 54 km/h.

![Simulated report with active and stored P0171, stored P0301 and freeze data for P0301.](images/diagnostics-report.png)

On the supported bench ECU, experimental OBD coverage includes confirmed emissions codes and available frame-zero data such as the trigger code, engine speed, coolant temperature and vehicle speed. **Unavailable** means that part of the scan did not return usable data. It cannot establish that there are no faults. A failed active read prevents a complete scan.

## Understand the reset controls

| Action | What to expect |
| --- | --- |
| **Clear stored DTCs** | A separately confirmed request to clear supported stored faults. It can remove freeze data and reset readiness. Review the verification result and scan again. |
| **Reset ECM learning and faults** | A broader experimental memory reset on the matched bench profile. It may change learned values and clear faults. An acknowledgment alone cannot confirm which values changed. |
| **Reset learned values** | Selective simulated learning reset. Physical selective fuel or knock reset is unsupported. |

Keep the system stationary. The physical reset checks require zero speed and engine rpm. Review the selected vehicle and action carefully and choose **Cancel** if either is wrong. Clearing a code does not repair its cause. Previously archived reports stay intact.

If code-clear verification times out, repeat the **scan** before considering any further action. A lost response can follow a successful command. For an acknowledged general ECM memory reset, follow the displayed restart instructions and applicable service procedure. The documented bench procedure calls for ignition off, then a wait of at least ten seconds after switching ignition back on before starting.

Physical support is limited to the tested configuration. No permanent-code removal or complete manufacturer-specific fault coverage is claimed.
