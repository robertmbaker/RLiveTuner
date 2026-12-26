# Logger and gauges

[User guide](README.md) · [Wideband input](wideband.md) · [Telemetry](telemetry.md)

## Record a repeatable session

For a starting selection, choose one of the nine built-in [Tune Assist profiles](tune-assist.md) in **Profile**. These use Poll, replace the selected channels and clear Push rates. Check unavailable channels after connecting. While an ECU with Push is connected, the list also has a **Push ·** version of each one. Use **More → Save as new profile** for a personal version.

1. Open the intended vehicle and connect an adapter. On **Logger**, use **Find a channel** to find a small group of related channels. For a first log, try engine speed, throttle position and coolant temperature where available.
2. Click **Poll** on each channel you want. Click it again to stop logging that channel. The search matches words in names and units in any order. In the **Poll ▾** menu, **Poll all shown** and **Poll none shown** leave channels hidden by the search alone. Choose **Selected** to see only what is being logged, grouped by source.

   ![Channel list with Poll switched on for six channels and off for Speed and MapErr.](images/logging-poll.png)
3. To keep the selection, open **More ▾**, enter a name and choose **Save as new profile**. Picking a profile from the **Profile** list loads it. **Save** updates the profile that is open. **More** also renames and deletes profiles. Notes are under **Setup**. Check missing channels after changing definitions or ECUs.

   ![More menu with Warm-up entered as the name above Save as new profile.](images/logging-profile.png)
4. Click **Start**. Check the sample counter, observed rate, errors and units. If polling slows, remove unnecessary parameters. A requested rate is a target.
5. Choose **Record** to start a new CSV. Add a marker while recording. Choose **Stop recording** and wait for the writer to finish.

   ![Bottom bar while recording with the CSV filename beside Add marker and Stop recording.](images/logging-record.png)
6. Choose **Stop** to end sampling. Review the take in [Telemetry](telemetry.md) before changing the setup.

**Connect** opens a link. **Start** acquires data. **Record** saves a take. These buttons are in the bottom bar on every tab. A moving gauge alone does not mean a recording is being saved.

## Poll and Push

Poll requests values from the ECU. Modified firmware can also advertise a Push v2 catalog, and then the ECU sends the chosen values by itself. When the catalog and definitions match, each channel that can be pushed gets **20 Hz** and **100 Hz** buttons beside **Poll**. Other channels say **Poll only**. On an ECU without Push, only **Poll** is shown. The app knows all 60 channels that the supported firmware can push. Engine speed, coolant temperature, relative manifold pressure and throttle angle work without definitions. The others need logger definitions that list them.

Each channel uses one source at a time, and each source has its own color in the list and on the gauges. Poll changes take effect at once. Push changes wait below the list until you choose **Apply**, including changes to rows hidden by the search. **Undo** drops them. The layout allows up to 18 channels at 100 Hz and 48 at 20 Hz, or 12 at 100 Hz with older MerpMod builds. A profile that asks for more than the ECU allows keeps the first ones in its list at 100 Hz and gets the rest at 20 Hz. **Push load** shows how many messages per second the choice needs. It does not measure what the ECU or adapter can sustain. While a channel arrives by Push it is not polled. If the ECU does not send it, the app polls it instead, the gauge says **Poll**, and a message appears above **Push load**. Failed starts are retried with longer waits. Choose **Stop** and **Start** to retry at once. Rates are nominal, so use sample timestamps to judge the cadence of an individual signal.

A profile saves the Push rates too. A profile that has any is listed only while an ECU with Push is connected. Channels that this ECU cannot push are polled instead.

![Coolant at Push 100 Hz and engine speed at Push 20 Hz, with two changes waiting for Apply and a Push load of 120 messages per second.](images/logging-push.png)

## Mark an event

Use **Add marker** while recording. Set an optional label under **Setup → Marker button**. A marker adds a timestamped event to the CSV without starting or stopping the take. A short label such as `fan on` makes the event easier to find in an overlay.

![Manual marker label Fan on with the automatic trigger set to Off.](images/logging-marker.png)

For repeat use, choose a keyboard key or a supported ECU switch in the same place. The choice is saved for the vehicle. **Off** leaves manual markers available. Test the trigger while stationary, then **End test** before recording. Testing shows the current level without adding events. A focused app accepts a fresh key press outside text fields. A held switch must be released before it can mark a new event. The defogger signal can represent a latched state. Unavailable switch bindings need matching definitions or a different trigger.

## Gauges and warning limits

**Live** shows one gauge for each selected channel. To change the gauges, change the selection in the list.

![Live view with six equal gauges in rows for the selected channels.](images/logging-gauges.png)

Click a gauge to set warning and critical limits in the displayed unit, then choose **Save limits**. The gauge then changes color at each limit and shows a bar. Check that the limits make sense for your sensor and calibration. To remove them, clear every limit and save.

![Warning limits for engine speed with Critical above 5000 and Warning above 3000.](images/logging-limits.png)

With those limits, the simulated engine speed below is critical.

![Engine speed gauge at 6286 rpm in red, marked Critical, with a bar showing the normal, warning and critical ranges.](images/logging-critical.png)

With **Play a sound when critical**, an alarm sounds once when a value stays critical for the set time. It can sound again after the value has moved back by the set amount. **Mute alerts** stops the sound and leaves the colors. A gauge goes blank when logging stops or no value has arrived for two seconds. A blank reading is unknown. Limits are shared under the active Manager root. Alarms are advisory and cannot protect the engine.
