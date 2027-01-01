# MerpMod capability evidence

Connect and open **Editor**. In the **ECU RAM** sidebar, hover over a row under **Patch capability evidence** to read the details. On narrow windows, expand **ECU RAM & patch evidence** above the table list. The read-only `ecu_patch_catalog` tool uses the same cached results. Reconnect to refresh. The standard mock is not evidence of installed patches.

RLiveTuner checks four features by reading the ROM in the connected ECU: flex fuel, SI-Drive map selection, speed density and RAM persistence. It never writes or unlocks for this, and it does not repeat the check while connected. Evidence belongs to a connection epoch and is discarded after kernel operations. RAM tuning and Push v2 have separate checks.

## No list of ROMs

The app has no addresses of any ROM for this. A MerpMod patch file names each place that it changes, with the address and the stock value, for example `Memory Reset Limit Hook`. RLiveTuner remembers these from each patch file that it builds with `rommod hewbuild`, applies, removes or checks in **Patching** or with `rommod`. They are kept by ECU ID in `%APPDATA%\RLiveTuner\rom-hooks.json`. A new target needs no update of RLiveTuner.

For a ROM that was patched on another PC, choose its `.patch` file once in **Patching**, then reconnect. Any build for the same ROM will do, if it has the features in question.

The patch file only tells where to look. What is installed is decided by what the ECU contains there.

## What is checked

The linker moves MerpMod's code with each change. So the check starts at the hooks and follows the code in the ECU as it runs.

| Feature | `verified` needs |
|---|---|
| RAM persistence | The reset hook leads to a routine that calls the stock reset first and then a second one. Older builds compare the saved ECU ID with the ROM. The modified A2TB000N initializer checks the image checksum at 0xFFB88, the hard reset flag and a checksum of saved RAM. Matching checksums with no reset request skip the clear and repopulate calls. MerpMod's variables are above the end of the cleared RAM. Up to two other patches may run first, as the knock slot recorder does. |
| Speed density | The airflow hook leads to a routine that calls the stock sensor lookup, and then uses other values from RAM for one more lookup. |
| Flex fuel | Injector scaling comes from MerpMod's RAM. The tip-in hook leads to a routine that calls the stock lookup and one more, with a value from the same RAM. The rev limiter hook leads to the input routine and back to the stock limiter. |
| SI-Drive maps | The input routine calls one that reads a single byte of the ECU, compares it with three positions and stores to MerpMod's RAM. |

`not_detected` needs stock values at the hooks, or code that shows the feature is off. For example, the RAM is cleared if the stock limit is unchanged, or if the variables are below the new limit. Everything else is `unknown` with the reason: no patch file, no such hook in the patch files, an incomplete read, or changes that were not recognized.

`verified` does **not** establish sensor health, the selected mode, the ethanol percentage, a persistence test across ignition cycles or the integrity of the entire ROM. These results do not authorize writes.

A ROM with all four features takes about 65 reads of 32 bytes, a stock ROM less than 10. If the ECU cannot answer 32 bytes, reads drop to eight. All reads together stop after five seconds. The log has the time that they took.

## Adding a feature

The checks are in `crates/rt-core/src/merpmod_features.rs`. They depend on the names in MerpMod's `ecuhacks/Metadata.c`, so keep these names there. Use no address or value of one ROM.

## Regression

Unit tests use made-up ROMs at several link addresses. For real ones, which are not distributed, set `RT_FEATURE_TEST_ROMS` to a folder with ROMs and patch files:

`cargo test -p rt-core --lib merpmod_features::tests::local_roms -- --include-ignored --nocapture`

It prints the results and the number of reads for each different ROM. To replay a pair through the worker and the registry, set `RT_MERPMOD_TEST_ROMS` to a folder with `patched-fixed-checksum.bin`, `oem.bin` and `A2TB000N.A2TBAM16.250724.patch`:

`cargo test -p rt-agent --test patch_catalog -- --include-ignored --test-threads=1`
