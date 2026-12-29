# ROM editor and comparisons

[User guide](README.md) · [Live tuning and reflash](tuning.md)

## Open a baseline

To start from the connected ECU, follow [the backup workflow](tuning.md). To work offline, choose **Editor**, browse to a ROM, select a matching definitions XML or folder under **Defs** and click **Open ROM**. RLiveTuner remembers the selected definitions XML or folder across restarts. Use **Browse…** or **Browse folder…** to change it. The file chooser accepts `.bin`, `.hex`, `.smw` and `.sgen`. The loader recognizes raw images and Intel HEX data. A filename extension alone cannot establish compatibility.

Check the matched calibration ID, table count and editable count. If definitions inherit a base, select a folder containing the complete chain. Use the filter to find a table. **Show tables not in this ROM** helps identify definition entries missing a usable address. Do not assume that an entry visible in the list is editable.

![Editor matching baseline.bin to demo.xml with one editable table found by filtering for fuel.](images/editor-open.png)

## Edit and inspect a map

Select a table to open its own resizable window. You can keep several maps visible while changing tabs. Check the address, dimensions, engineering units and selected scaling. Blue through yellow to red represents relative cell magnitude, not a safety assessment.

For tables with at least two rows and two columns, choose **3D Surface** to inspect the surface. Height and color use the current scaling and ROM or staged RAM values. Rows and columns are evenly spaced even when breakpoints vary. Drag to rotate, scroll to zoom and hover over a point to read its breakpoints and value. **Reset view** restores the camera. Choose **Grid** to edit or trace.

1. For offline practice, disconnect hardware and work on a copy. Select a cell, enter a value and commit with Enter, Tab or a click outside the field.
2. Shift-click a second cell to extend a rectangular selection. Inspect the selected dimensions below the grid.

   The blue outline spans four columns and three rows. Check that the line below the grid reads `12 cells selected (4x3)` before applying an operation to all 12 cells. This practice table uses synthetic raw values.

   ![Demo fuel table with twelve cells outlined in blue and 12 cells selected (4x3) below the grid.](images/editor-selection.png)
3. Choose the operation in the table below. Review the resulting grid. Editable axis headers change the breakpoints used to interpret entire rows or columns.
4. Use **Save as** to create a new file. Use **Compare ROM** to check the changes against your baseline before archiving.

| Control | Effect |
| --- | --- |
| **− / +** | Lower or raise the selected cells by the step between the buttons, in engineering units |
| **Step ▼** | Choose a step, or type one in the box. **Finest** moves each cell by the smallest amount the table can store. Each table starts with a step that suits its values and keeps your choice until you open another ROM. Trace uses the same step |
| **Set to / Add / Multiply by** | Choose the operation, enter a value, then choose **Apply** or press Enter |
| **Blend ▼ → Row / Column** | Fill rows or columns from surrounding cells |
| **Blend ▼ → Area** | Blend a selected area from its corners, or average orthogonal neighbors for one cell |
| **Revert ▼ → Selected cells** | Restore selected ROM cells from the original image, or RAM-view cells from ROM values |
| **Revert ▼ → Whole table** | Do the same for every cell. In ROM view this also restores the axes |

**Save ROM** and Ctrl+S normally write the current source path. For an ECU backup ending in `.ecu-flash.bin`, the app asks for a new path. Keep an untouched baseline for other files too. The line beside these buttons says whether your edits are **unsaved** or **saved**. Closing the app, **Close**, and opening another ROM all ask first when there are unsaved edits.

## Trace a table

Log parameters that match the axis names and select **Trace**. The cursor follows the current operating cell. If there is no cursor, check both axis channels and live sampling. The arrow keys and triangle controls change the traced cell by the table’s **Step**. They **edit** the table, not just move the cursor. Avoid unintended changes by checking the ROM/RAM view and active status first.

![Trace enabled with a warning below the grid that X and Y have no live reading.](images/editor-trace.png)

## Compare revisions or check a limited ECU region

- **Editor → Compare ROM → ROM revisions / definitions** starts with the opened baseline and current edits. You can select files and their respective definitions or use **Vehicles → Tunes → Compare** for an archived pair. Choose **Compare revisions** to list the tables that differ, then select a table to see its data. **Filter tables** shortens the list. The comparison has its own window, which you can maximize or move to another monitor.

  ![ROM comparison window listing 114 tables that differ, with the number of changed cells beside each. The right side says Select a table to see its data.](images/editor-compare-list.png)

  Check the scale index, units, dimensions and changed axes before interpreting signed deltas.

  Here **Target Boost_** is selected. The grid shows **After − Before** in the units of the table. The second ROM asks for more boost in the 99 red cells. The cells that show zero are the same in both ROMs. Scroll sideways to see the remaining columns, or make the window wider.

  ![Target Boost selected in the list, with its grid on the right. Rows 0 to 3 and columns 0 and 1 show zero, and the other cells show increases in shades of red.](images/editor-compare.png)
- **Open ROM vs ECU flash** checks the calibration ID, then reads a named table with its addressable axes or a byte span of 1–4,096 bytes. Enter an offset in decimal or prefixed with `0x` and a decimal length. Choose **Read and compare flash**. A match covers only the selected bytes. It does not replace the full backup or verification after programming.

  ![Byte span selected at offset 0x2000 with length 8, and Read and compare flash available because an ECU is connected.](images/editor-span.png)

Results are snapshots. Repeat a comparison after editing or reconnecting. For compatible firmware, edits in ECU RAM view affect the controller. Read [the live table controls](tuning.md#load-and-run-a-live-table) before editing with an ECU connected.
