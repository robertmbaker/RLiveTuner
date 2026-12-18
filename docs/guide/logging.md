# Logger and gauges

[User guide](README.md) · [Wideband input](wideband.md) · [Telemetry](telemetry.md)

## Record a repeatable session

1. Open the intended vehicle and connect an adapter. On **Logger**, use **Find a channel** to find a small group of related channels. For a first log, try engine speed, throttle position and coolant temperature where available.
2. Click **Poll** on each channel you want. Click it again to stop logging that channel. The search matches words in names and units in any order. In the **Poll ▾** menu, **Poll all shown** and **Poll none shown** leave channels hidden by the search alone. Choose **Selected** to see only what is being logged, grouped by source.

   ![Poll list with six checked channels and Speed unchecked.](images/logging-poll.png)
3. To keep the selection, open **More ▾**, enter a name and choose **Save as new profile**. Picking a profile from the **Profile** list loads it. **Save** updates the profile that is open. **More** also renames and deletes profiles. Notes are under **Setup**. Check missing channels after changing definitions or ECUs.

   ![Warm-up profile name and notes entered beside Save current selection.](images/logging-profile.png)
4. Click **Start**. Check the sample counter, observed rate, errors and units. If polling slows, remove unnecessary parameters. A requested rate is a target.
5. Choose **Record** to start a new CSV. Add a marker while recording. Choose **Stop recording** and wait for the writer to finish.

   ![Bottom bar while recording with the CSV filename beside Add Marker and REC.](images/logging-record.png)
6. Choose **Stop** to end sampling. Review the take in [Telemetry](telemetry.md) before changing the setup.

**Connect** opens a link. **Start** acquires data. **Record** saves a take. On Logger these buttons are at the top right. On other tabs they are in the bottom bar. A moving gauge alone does not mean a recording is being saved.

## Poll and Push

Poll requests values from the ECU. Modified firmware can also advertise a Push v2 catalog, and then the ECU sends the chosen values by itself. When the catalog and definitions match, each channel that can be pushed gets **20 Hz** and **100 Hz** buttons beside **Poll**. Other channels say **Poll only**. On an ECU without Push, only **Poll** is shown. The built-in catalog is limited. For the full list, put the matching `push_v2_a2tb000n.tsv` in `%APPDATA%\RLiveTuner` and restart. `RLIVETUNER_PUSH_CATALOG` can point to it elsewhere. The file is checked before use.

Each channel uses one source at a time, and each source has its own color in the list and on the gauges. Poll changes take effect at once. Push changes wait below the list until you choose **Apply**, including changes to rows hidden by the search. **Undo** drops them. The layout allows up to 12 channels at 100 Hz and 48 at 20 Hz. **Push load** shows how many messages per second the choice needs. It does not measure what the ECU or adapter can sustain. While a channel arrives by Push it is not polled. If the ECU does not send it, the app polls it instead, the gauge says **Poll**, and a message appears above **Push load**. Failed starts are retried with longer waits. Choose **Stop** and **Start** to retry at once. Rates are nominal, so use sample timestamps to judge the cadence of an individual signal.

A profile saves the Push rates too. On an ECU without Push, those channels are polled instead.

![Push rows with separate 20 Hz and 100 Hz checkboxes and no slots used.](images/logging-push.png)

## Mark an event

Use **Add marker** while recording. Set an optional label under **Setup → Marker button**. A marker adds a timestamped event to the CSV without starting or stopping the take. A short label such as `fan on` makes the event easier to find in an overlay.

![Manual marker label Fan on with the automatic trigger set to Off.](images/logging-marker.png)

For repeat use, choose a keyboard key or a supported ECU switch in the same place. The choice is saved for the vehicle. **Off** leaves manual markers available. Test the trigger while stationary, then **End test** before recording. Testing shows the current level without adding events. A focused app accepts a fresh key press outside text fields. A held switch must be released before it can mark a new event. The defogger signal can represent a latched state. Unavailable switch bindings need matching definitions or a different trigger.

## Set up the dashboard

On **Live**, choose **Arrange gauges** and add or drag selected channels into the dashboard. Reorder with drag or **Up** and **Down**. Set each bar's range and optional low/high warnings and critical limits in the displayed units. Check that the thresholds make sense for your sensor and calibration before choosing **Save dashboard**.

![Configure gauge dashboard showing RPM scale, warning levels, audible critical alert, hysteresis and debounce.](images/logging-dashboard.png)

Critical alarms can sound once per sustained excursion. Hysteresis controls how far the value must return before another alarm can sound. Muting suppresses audio across the dashboard while leaving colors visible. Stopped, unavailable or stale channels go blank after their freshness limit. A blank reading is unknown. Dashboard settings are shared under the active Manager root. Alarms are advisory and cannot protect the engine.

![Four fresh mock readings with colored bars and Normal status.](images/logging-gauges.png)
