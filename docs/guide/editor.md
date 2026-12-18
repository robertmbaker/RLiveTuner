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
2. Shift-click a second cell to extend a rectangular selection. Inspect the coordinates and selected dimensions.

   The blue outline spans four columns and three rows. Check that the selection reads `sel 4x3` before applying an operation to all 12 cells. This practice table uses synthetic raw values.

   ![Demo fuel table with a rectangular selection from coordinates (2,2) to (5,4).](images/editor-selection.png)
3. Choose the operation in the table below. Review the resulting grid. Editable axis headers change the breakpoints used to interpret entire rows or columns.
4. Use **Save as** to create a new file. Use **Compare ROM** to check the changes against your baseline before archiving.

| Control | Effect |
| --- | --- |
| **Inc / Dec** | Add or subtract one engineering unit |
| **Inc raw / Dec raw** | Change the stored number by one least-significant step |
| **Set / Add / Mul** | Use the entered value as a replacement, offset or multiplier |
| **Interp ↔ / ↕** | Fill rows or columns from surrounding cells |
| **Interp 2D** | Blend a selected area from its corners, or average orthogonal neighbors for one cell |
| **Revert** | Restore selected ROM cells from the original image, or RAM-view cells from ROM values |
| **Revert table** | Revert the table in the ROM model. Check live RAM separately |

**Save ROM** and Ctrl+S normally write the current source path. For an ECU backup ending in `.ecu-flash.bin`, the app asks for a new path. Keep an untouched baseline for other files too. **Close** removes the open model. Save any work you need first.

## Trace a table

Log parameters that match the axis names and select **Trace**. The cursor follows the current operating cell. If there is no cursor, check both axis channels and live sampling. The step field, arrow keys and triangle controls can **edit** the traced cell. They are not just navigation. Avoid unintended changes by checking the ROM/RAM view and active status first.

![Trace enabled with a warning that neither axis matches a live logging parameter.](images/editor-trace.png)

## Compare revisions or check a limited ECU region

- **Editor → Compare ROM → ROM revisions / definitions** starts with the opened baseline and current edits. You can select files and their respective definitions or use **Vehicles → Compare previous** for an archived pair. Leave the table blank for a summary. Use an exact name or **Use Editor selection** for the grid. Check the scale index, units, dimensions and changed axes before interpreting signed deltas.

  Here the edited copy increased each selected cell by two raw units. The grid shows **After − Before**. Check that the 12 highlighted cells match the original selection and that the surrounding cells show zero.

  ![ROM comparison showing twelve positive two-unit changes in a four-column by three-row rectangle.](images/editor-compare.png)
- **Open ROM vs ECU flash** checks the calibration ID, then reads a named table with its addressable axes or a byte span of 1–4,096 bytes. Enter an offset in decimal or prefixed with `0x` and a decimal length. Choose **Read and compare flash**. A match covers only the selected bytes. It does not replace the full backup or verification after programming.

  ![Byte span selected at offset 0x2000 with length 8 and Read and compare flash disabled while disconnected.](images/editor-span.png)

Results are snapshots. Repeat a comparison after editing or reconnecting. For compatible firmware, an edit can also affect live RAM. Read [the live table controls](tuning.md#load-and-run-a-live-table) before editing with an ECU connected.
