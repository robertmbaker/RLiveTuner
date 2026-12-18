# Standalone OpenPort logging

[User guide](README.md) · [Desktop logging](logging.md)

**SD LogCfg** generates a configuration for the OpenPort 2.0 to record independently on microSD. The **Record** button and marker triggers in the app are separate.

1. Back up the card's existing configuration. Open **SD LogCfg** and select compatible logger XML if the tab has no definitions.
2. Choose **Pick ECU**, enter an ECU ID, or use the connected ECU button. Confirm the ECU and protocol. The generator offers **CAN (ssmcan)** and **K-Line (ssmk)**. Generating K-Line text does not establish desktop K-Line flashing support.
3. Select **Defogger Switch**, **Engine Running (RPM > 0)** or **Always On**. Verify that the trigger exists for this ECU.

   ![Sample logger XML with CAN, Engine Running and three of 60 parameter slots used.](images/sd-settings.png)
4. Select parameters, **Copy from Logger** or **Import profile.xml** from RomRaider. Review units, sample groups, calculated channels, switches and dependencies. Use **Clear** to restart the selection.

   ![Engine speed, coolant temperature and throttle opening selected in sample group g1.](images/sd-params.png)
5. Inspect the generated preview and warnings. Resolve missing IDs or dependencies and keep the final parameter count at or below 60, including added dependencies. The optional zero-count settings change the corresponding counters. Leave debug output available during setup. The `debug = noout` option suppresses `logcfg.out`.

   In this practice preview, check that `type = ssmcan` matches CAN and that the trigger starts above zero rpm and stops at zero. Generate your own file from matching definitions before using a card.

   ![Sample logcfg.txt with three parameter blocks and RPM start and stop conditions.](images/sd-preview.png)
6. Use **Copy text** for inspection or **Save logcfg.txt** to the root of the intended microSD card. Safely eject the card and follow the adapter's instructions.
7. Make a short stationary test. Check that the trigger produces a file, timestamps advance and the expected columns have plausible values. Return to the preview and check the ECU, trigger and parameter count if it fails.

Saving the file alone does not start desktop logging or change the ECU calibration.
