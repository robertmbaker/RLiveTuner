# Logger and gauges

[User guide](README.md) · [Wideband input](wideband.md) · [Telemetry](telemetry.md)

## Record a repeatable session

1. Open the intended vehicle and connect an adapter. On **Logger**, use the parameter filter to find a small group of related channels. For a first log, try engine speed, throttle position and coolant temperature where available.
2. Tick the channels you want. The filter matches words in names and units in any order. **All shown** and **None shown** change only the visible Poll rows. Clear the filter to check hidden selections.

   ![Poll list with six checked channels and Speed unchecked.](images/logging-poll.png)
3. Enter a logging profile name and optional notes. Choose **Save current selection**. Later, pick the profile and **Load** it. Check missing channels after changing definitions or ECUs. **Delete** removes the saved selection.

   ![Warm-up profile name and notes entered beside Save current selection.](images/logging-profile.png)
4. Click **Start**. Check the sample counter, observed rate, errors and units. If polling slows, remove unnecessary parameters. A requested rate is a target.
5. Choose **REC** to start a new CSV. Add a labeled marker while recording. End REC and wait for the writer to finish. The folder control beside REC opens the recording location.

   ![Bottom bar while recording with the CSV filename beside Add Marker and REC.](images/logging-record.png)
6. Choose **Stop** to end sampling. Review the take in [Telemetry](telemetry.md) before changing the setup.

**Connect** opens a link. **Start** acquires data. **REC** saves a take. A moving gauge alone does not mean a recording is being saved.

## Poll and Push

Poll requests values from the ECU. Compatible firmware can also advertise a Push v2 catalog. A separate Push list appears when the catalog and definitions match. When it is absent, use Poll. The built-in catalog is limited. A compatible expanded TSV can be supplied via `RLIVETUNER_PUSH_CATALOG` and is checked before use.

Select one nominal rate per Push row, **20 Hz** or **100 Hz**, and choose **Apply Push**. The draft includes rows hidden by the filter. Clear the filter before applying to check the whole selection. The supported layout allows up to 12 fast and 48 slower signals. Poll continues to provide fallback. The Push footer counts decoded frames during a stream, so use sample timestamps to judge the cadence of an individual signal.

![Push rows with separate 20 Hz and 100 Hz checkboxes and no slots used.](images/logging-push.png)

## Mark an event

Use **Add Marker** during REC and optionally enter a label. A marker adds a timestamped event to the CSV without starting or stopping the take. A short label such as `fan on` makes the event easier to find in an overlay.

![Manual marker label Fan on with the automatic trigger set to Off.](images/logging-marker.png)

For repeat use, choose a keyboard key or a supported ECU switch in the vehicle's trigger settings. **Off** leaves manual markers available. Test the trigger while stationary, then **End test** before recording. Testing shows the current level without adding events. A focused app accepts a fresh key press outside text fields. A held switch must be released before it can mark a new event. The defogger signal can represent a latched state. Unavailable switch bindings need matching definitions or a different trigger.

## Set up the dashboard

Open **Configure gauges** and add or drag selected channels into the dashboard. Reorder with drag or **Up** and **Down**. Set each bar's range and optional low/high warnings and critical limits in the displayed units. Check that the thresholds make sense for your sensor and calibration before choosing **Save dashboard**.

![Configure gauge dashboard showing RPM scale, warning levels, audible critical alert, hysteresis and debounce.](images/logging-dashboard.png)

Critical alarms can sound once per sustained excursion. Hysteresis controls how far the value must return before another alarm can sound. Muting suppresses audio across the dashboard while leaving colors visible. Stopped, unavailable or stale channels go blank after their freshness limit. A blank reading is unknown. Dashboard settings are shared under the active Manager root. Alarms are advisory and cannot protect the engine.

![Four fresh mock readings with colored bars and Normal status.](images/logging-gauges.png)
