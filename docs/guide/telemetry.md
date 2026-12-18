# Telemetry and session comparison

[User guide](README.md) · [Make a recording](logging.md)

## Watch a session or inspect a recording

Choose **Telemetry → Live** to watch the current session, or **Log file → Open log** for saved data. Log files work without an adapter. Click a channel in the list to graph it. **All** and **None** add or remove every graph. **Show** sets how many seconds are visible, up to 60.

- Point at a graph to read every channel at that moment.
- **+ Add** puts another channel with the same unit on a graph, such as boost and target boost. **Split** separates them.
- Channels that never change are listed under **Not changing** instead of being graphed.
- **Graphs** saves the current set of graphs under a name. The same graphs apply in Live, Log file and Compare.

**Pause** holds the live graphs still. Logging and recording continue. Choose **Back to live** to follow the session again. The app keeps the last two minutes of live data, so record a session you want to keep.

Click or drag the timeline to move through the data. Taller, brighter bars mark stronger changes relative to that recording. Red flags possible knock activity. Inspect the underlying channels and operating conditions before drawing conclusions. Marker labels identify events in all three views.

![Log file view of baseline.csv with two markers on the timeline and a graph each for engine speed, throttle and coolant.](images/telemetry-file.png)

## Compare before and after

1. Choose **Compare**, then **Add recordings**. Up to eight recordings can be overlaid. You can also start from **Vehicles → Logs → Compare**.
2. Under **Align**, assign **A** to the baseline and **B** to the comparison. A is the elapsed-time reference. Select the same signals in both recordings.
3. Align a shared marker or signal transition. Positive offsets move the other trace later. If an event is at 12 seconds in A and 10 seconds in B, set B to **+2 seconds**.

   ![Baseline assigned to A and revision to B with a positive two-second offset and a 0.25-second gap limit.](images/telemetry-align.png)
4. Inspect the overlap and gap limit. The signed difference uses **A − B**. For example, 2,800 rpm in A and 3,000 rpm in B gives −200 rpm. A missing segment cannot be interpreted as zero difference.

   In **Overlay**, A is a solid line and B is dashed. Other recordings have their own colors. Compare the two peaks after alignment. In this sample, B rises above A.

   ![Aligned engine speed lines with the same peak timing. The dashed B line peaks higher than the solid A line.](images/telemetry-overlay.png)

   Switch to **A − B** to see the size and direction of the difference.

   ![Engine speed difference reaching minus 200 rpm at the peak and returning to zero.](images/telemetry-difference.png)
5. Open **Session delta report** to read the session and pull summaries. Choose **Live** or **Log file** to leave the comparison.

   ![Session delta report with one candidate pull in each file and unavailable boost, AFR and knock metrics.](images/telemetry-report.png)

Duplicate channels and incompatible units can exclude a lane. Confirm untagged channels only if you have independently established their units. Missing samples or long gaps can prevent a difference from being computed. If no traces overlap, check the offsets and file durations first.

The comparison reports observed peaks, knock hits and aligned AFR differences where suitable channels exist. Pull detection looks for at least 80% throttle for at least half a second with at least 300 rpm gain. Pulls are paired in order. Check gear, load, temperatures and fuel yourself. A pair can represent very different conditions.

**Draft copilot narration** sends analysis to the configured provider. Review [privacy and controls](automation.md) first. The report does not modify a calibration.
