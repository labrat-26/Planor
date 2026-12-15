# Planor Settings · design review #175

**Chosen direction: sections with search.** Keep A’s section rail, inline controls and small illustrations. Add B’s search and focused editor when needed. Someone tuning tile spacing can stay in Layout. Someone looking for “drag” can compare settings across Layout, Animation and Touchpad without knowing which page to open.

These are **static SVGs**, not working controls or live screenshots. They use sample values. No app, storage or daemon changes.

| Window | Open the states in order |
| --- | --- |
| Desktop · 1120 × 800 | [1. Layout](hybrid-layout.svg) → [2. Search “drag”](hybrid-search.svg) → [3. Edit the edge zone](hybrid-editor.svg) |
| Narrow Windows tile · 390 × 844 | [1. Non-default matches](hybrid-results-narrow.svg) → [2. Edit](hybrid-editor-narrow.svg) → [3. Back to results](hybrid-back-narrow.svg) |
| Privacy · 1120 × 800 | [Confirm before resuming desktop recording](hybrid-diagnostics.svg) · proposed safeguard |

## Browse first, search when needed

![Layout with global search, tile spacing example, adjacent controls and next-start notice](hybrid-layout.svg)

The section page stays the starting point. It keeps A’s Segoe UI type, blue selection and focus, neutral surfaces and spacing. The example explains the **8 px** gap and **48 px** peek without capturing the desktop. Unassigned keys still get a generated row. Rules, Notes and Install stay dedicated destinations, not editable scalar results.

**Ctrl+F** focuses search from any section. Match labels and keys across sections. With an empty query, **Non-default** shows all saved changes. With `drag`, it narrows 7 matches to 3. Compare **Saved** with **Default**, never with an uncommitted draft. For no matches, show the query and offer to clear the filter or search. The arrow beside Results returns to the previous section.

![All 7 matches with the selected edge zone and a focused invalid edit](hybrid-editor.svg)

- **Results:** Up/Down selects a row and updates the preview. Enter opens the editor and focuses its control. On desktop, Shift+Tab from the field returns to the list. **Show in Layout** opens that same field in its section.
- **Editing:** The outer ring marks keyboard focus. A separate border, icon and message identify an error. Announce the message with the field. Up/Down now steps a number. Tab and Shift+Tab move between controls. Space toggles a switch.
- **Restore vs reset:** The draft **45%** exceeds the 0–40% range. The row and diagram still show **12%**. **Esc** or **Restore 12%** discards the draft. **Reset to 10%** chooses the factory default. Show Reset only for a saved non-default value. Keep a single draft per key across views.

## Narrow windows and Back

Below 900 logical px, a menu replaces the rail. Search results and the editor use the same space, one at a time. Stack tight rows, wrap help and errors, scroll vertically and keep focus visible. Support Windows light/dark themes and reduced motion.

| [Results](hybrid-results-narrow.svg) | [Editor](hybrid-editor-narrow.svg) | [After Back](hybrid-back-narrow.svg) |
| --- | --- | --- |
| ![3 non-default matches for drag](hybrid-results-narrow.svg) | ![Invalid draft with Back to results](hybrid-editor-narrow.svg) | ![Same selection and position, now marked Not saved](hybrid-back-narrow.svg) |

**Back to results** restores the query, filter, selected key, scroll position and keyboard focus. It does not save or discard the draft. Reopening the marked row returns to `45`. If a successful reset removes the row from **Non-default**, focus the nearest remaining result, or the filter if none remain.

## Save and safety

- **Save status:** Distinguish **Saving**, **Saved to planor.db** and **Not saved**. Keep invalid text local and count unsaved fields even outside the visible results. Cancel a pending write for that key if a valid prefix becomes invalid. Typing `4` then `5` quickly must not save `4`. Do not cancel other valid edits. On failure, show the database error and read back saved values. A successful write is not a daemon acknowledgement.
- **Capture:** [The proposed confirmation](hybrid-diagnostics.svg) shows Diagnostics still off, saved child preferences on and capture paused. Cancel has focus. Esc cancels. Explain what enabling the master switch would record before starting video. Keep saved Notes accessible while Win+W is paused.
- **Other actions:** Keep the next-start notice visible. Before import, identify the source, explain database replacement and offer a way back to Export. Focus Cancel. Esc cancels. Keep confirmation for Remove all and Uninstall. Do not allow closing during an install job.

## Open behavior decisions

1. **Numeric input:** Keep the short autosave delay with the draft safeguard above, or wait for Enter/focus loss so even a long pause cannot save a partial number?
2. **Privacy:** Confirm before enabling desktop video, including when restoring the master switch would resume it, or keep the immediate toggle with an inline warning? The mockup recommends confirmation in both Settings and the tray.

## Map to the current app

| Surface | Existing behavior and source |
| --- | --- |
| Layout | `gap_px` defaults to 6; `peek_enabled` is on and `peek_width_px` is 48. `drag_edge_scroll_percent` accepts integers 0–40; 0 disables it. `drag_stack_modifier` accepts Shift, Ctrl or Alt. Only `tile_existing_on_startup` has a next-start note. See [embedded defaults](../../../planor.example.toml), [validation](../../../src/main.rs) and [native controls](../../../src/settings_ui.rs). |
| Other pages | Keep color swatches with `#RRGGBB`, animation choices and app lists, numeric touchpad/mouse controls, hotkey capture and process/class rules with Ignore, Float or Tile. The [model](../../../src/settings_model.rs) supplies values and defaults; [SQLite](../../DB_SCHEMA.sql) holds `settings` and `window_rules` in `planor.db`. The embedded example is not a user file. |
| Saving | `SaveScheduler` uses [Debounce](../../../src/config_watch.rs) with 250 ms of quiet. `flush_save` requests reload after a guarded write. The file watcher is test-only. Draft isolation and explicit save status above are proposals, not current guarantees. |
| Diagnostics | [Master and child flags](../../../src/db.rs) gate capture. Physical Win+W needs both `enabled` and `win_w_enabled`. [Enter saves a note](../../../src/note.rs) with available evidence. Continuous traces are **off by default**; the example enables them with 60 s before and after. Video is separate. Preserve [tray access](../../../src/tray.rs), remaining recorder, trace, watchdog and auto-flagger controls, and [database workflows](../../LLM_DIAGNOSTICS_GUIDE.md). |

## Earlier alternatives · history only

A established the section layout. B introduced the finder. Both original examples used a saved zone of **10%**. The blend uses **12%** to distinguish restoring a saved value from resetting to the default.

| | Desktop · 1120 × 800 | Narrow Windows tile · 390 × 844 |
| --- | --- | --- |
| A · Section view | [Layout](sections-desktop.svg) · [Diagnostics on](sections-diagnostics.svg) | [Layout](sections-narrow.svg) · [Diagnostics off](sections-diagnostics-narrow.svg) |
| B · Finder | [List and editor](finder-desktop.svg) | [Find “drag”](finder-results-narrow.svg) → [Edit](finder-narrow.svg) · [Confirm import](finder-import.svg) |
