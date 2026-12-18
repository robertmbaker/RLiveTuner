# Telemetry and session comparison

[User guide](README.md) · [Make a recording](logging.md)

## Inspect one recording

Choose **Telemetry → Live** to watch the current session. Select channels and adjust the visible time window, up to 30 seconds. Toggle the legend to free plot space. For saved data, use **Open log** and select **File**. File playback works without an adapter.

Click or drag the overview strip to move through the file. Taller, brighter bars mark stronger changes relative to that recording. Red flags possible knock activity. Inspect the underlying channels and operating conditions before drawing conclusions. Marker labels identify events in live, saved and aligned views.

![File view of baseline.csv with two markers, the overview strip and separate engine speed and throttle plots.](images/telemetry-file.png)

## Compare before and after

1. Select **Compare logs** and **Add recordings**. Up to eight recordings can be overlaid. You can also start from **Vehicles → Logs → Compare**.
2. Assign **A** to the baseline and **B** to the comparison. A is the elapsed-time reference. Select the same signals in both recordings.
3. Align a shared marker or signal transition. Positive offsets move the other trace later. If an event is at 12 seconds in A and 10 seconds in B, set B to **+2 seconds**.

   ![Baseline assigned to A and revision to B with a positive two-second offset and a 0.25-second gap limit.](images/telemetry-align.png)
4. Inspect the overlap and gap limit. The signed difference uses **A − B**. For example, 2,800 rpm in A and 3,000 rpm in B gives −200 rpm. A missing segment cannot be interpreted as zero difference.

   In **Overlay**, compare the two peaks after alignment. In this sample, the yellow B trace rises above the blue A trace.

   ![Aligned engine speed traces with the same peak timing and a higher peak in B.](images/telemetry-overlay.png)

   Switch to **A − B** to see the size and direction of the difference.

   ![Engine speed difference reaching minus 200 rpm at the peak and returning to zero.](images/telemetry-difference.png)
5. Read the session and pull summaries alongside the plots. Use **Back to Live / File** to leave comparison mode.

   ![Session delta report with one candidate pull in each file and unavailable boost, AFR and knock metrics.](images/telemetry-report.png)

Duplicate channels and incompatible units can exclude a lane. Confirm untagged channels only if you have independently established their units. Missing samples or long gaps can prevent a difference from being computed. If no traces overlap, check the offsets and file durations first.

The comparison reports observed peaks, knock hits and aligned AFR differences where suitable channels exist. Pull detection looks for at least 80% throttle for at least half a second with at least 300 rpm gain. Pulls are paired in order. Check gear, load, temperatures and fuel yourself. A pair can represent very different conditions.

**Draft copilot narration** sends analysis to the configured provider. Review [privacy and controls](automation.md) first. The report does not modify a calibration.
