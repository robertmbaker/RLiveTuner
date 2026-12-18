# Diagnostics and fault history

[User guide](README.md) · [Vehicle records](vehicles.md) · [Full ROM backup](tuning.md)

## Capture evidence first

1. Open a saved vehicle and connect its matching ECU. Check the displayed ECU ID against the vehicle. For physical diagnostics, stop logging, secure the vehicle or bench, and keep ignition on with the engine off.
2. Open **Diagnostics** and choose **Scan DTCs…**.
3. Optionally enter the odometer reading in whole miles. Choose **Scan and save**. A successful scan files a report under this vehicle's `dtc-reports` directory and opens it.

   ![Scan prompt with 84200 entered as the mileage beside Scan and save.](images/diagnostics-mileage.png)

Saved reports are listed on the left, newest first. Select one to read it. This also works without an ECU. Use the search box and **Active**, **Stored** and **New** to shorten a long report. **Delete** removes a report after a second click.

![Diagnostics with a list of saved reports by month on the left. The selected report shows two active codes, three stored, two new and one gone since the last scan.](images/diagnostics-report.png)

Each report is compared with the scan before it. **New** codes were not in that scan. **Gone since last scan** lists codes that are no longer found. When a scan could not read the stored codes, the app does not guess whether a code is new or gone.

A fresh scan reads active Subaru SSM faults independently of the Logger cache. Matching logger definitions are required for decoding. A code can be **Active**, **Stored**, or both. The count includes each distinct code once. A simulated report is labeled. Older reports may contain active codes only.

On the supported bench ECU, experimental OBD coverage includes confirmed emissions codes and available frame-zero data such as the trigger code, engine speed, coolant temperature and vehicle speed. **Unavailable** means that part of the scan did not return usable data. It cannot establish that there are no faults. A failed active read prevents a complete scan.

## Understand the reset controls

| Action | What to expect |
| --- | --- |
| **Clear stored codes** | A separately confirmed request to clear supported stored faults. It can remove freeze data and reset readiness. Review the verification result and scan again. |
| **Reset ECM** | A broader experimental memory reset on the matched bench profile. It may change learned values and clear faults. An acknowledgment alone cannot confirm which values changed. |
| **Reset learned values** | Selective simulated learning reset. Physical selective fuel or knock reset is unsupported. |

Keep the system stationary. The physical reset checks require zero speed and engine rpm. Review the selected vehicle and action carefully and choose **Cancel** if either is wrong. Clearing a code does not repair its cause. Saved reports stay intact.

If code-clear verification times out, repeat the scan before considering any further action. A lost response can follow a successful command. For an acknowledged general ECM memory reset, follow the displayed restart instructions and applicable service procedure. The documented bench procedure calls for ignition off, then a wait of at least ten seconds after switching ignition back on before starting.

Physical support is limited to the tested configuration. No permanent-code removal or complete manufacturer-specific fault coverage is claimed.
