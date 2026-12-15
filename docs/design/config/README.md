# Planor Settings · design review #175

**Recommend A, Section view.** It keeps the existing pages and lets someone tune the gap, peek width and dragging without switching editors. Choose B if finding a specific key or comparing saved values matters more than editing adjacent controls.

These are static SVGs, not screenshots or working controls. Open a link at full size, or compare the desktop views below. Both show the same example: an 8 px gap and an invalid **45%** edge zone. The saved zone is still **10%**. No live data, new storage or app changes.

| | Desktop · 1120 × 800 | Narrow Windows tile · 390 × 844 |
| --- | --- | --- |
| A · Section view | [Layout](sections-desktop.svg) · [Diagnostics on](sections-diagnostics.svg) | [Layout](sections-narrow.svg) · [Diagnostics off](sections-diagnostics-narrow.svg) |
| B · Finder | [List and editor](finder-desktop.svg) | [Find “drag”](finder-results-narrow.svg) → [Edit](finder-narrow.svg) · [Confirm import](finder-import.svg) |

## A · Section view

![Layout with inline controls, gap and peek illustration, focused invalid field and next-start notice](sections-desktop.svg)

Keep the native navigation and group related controls. Replace the decorative page graphic with a labelled example. The illustration is not a desktop capture. New keys still get a generated row if no group is assigned. This design takes more scrolling and does not search across sections.

## B · Finder

![Finder with saved values on the left and a focused edge zone editor on the right](finder-desktop.svg)

Search labels and keys with **Ctrl+F**, or filter to non-default values. Arrows select a result; Enter opens its editor. The list and diagram show saved values, never invalid text. This is faster for comparing settings, but adds selection, search and return-to-list state. Rules, Notes and Install remain dedicated destinations in **All sections**, not scalar settings.

## Proposed interaction in both designs

- **Fit:** Below 900 logical px, A replaces the fixed rail with a menu. B opens the editor in place of results; Back restores the filter, selection and scroll position. Stack tight rows, wrap help and errors, scroll vertically and keep focus visible. Both designs follow Windows light/dark and reduced motion; the sample themes are not tied to the layouts.
- **Keyboard:** Tab and Shift+Tab move between controls. Space toggles switches. Up/Down steps a number. The outer ring marks focus; a separate border, icon and message explain an error. Announce errors with the field. Esc restores the last saved value, not the factory default. Reset names the default and appears only for a changed value.
- **Save:** Keep invalid input local. Cancel a pending edit for that key if a valid prefix becomes invalid. For example, typing `4` then `5` quickly must not save `4`. Do not cancel other valid edits. Distinguish **Saving**, **Saved to planor.db** and **Not saved**. On failure, show the database error and read back saved values. A successful write is not a daemon acknowledgement.
- **Safety:** Keep the next-start notice visible. Show what the master switch disables without rewriting subordinate preferences. Keep saved Notes accessible. Before import, identify the source, explain replacement and offer a way back to Export. Focus Cancel; Esc cancels. Keep confirmation for Remove all and Uninstall. Do not allow closing during an install job.

## Map to the current app

| Surface | Existing behavior and source |
| --- | --- |
| Layout | `gap_px` defaults to 6; `peek_enabled` is on and `peek_width_px` is 48. `drag_edge_scroll_percent` accepts integers 0–40; 0 disables it. `drag_stack_modifier` accepts Shift, Ctrl or Alt. Only `tile_existing_on_startup` has a next-start note. See [embedded defaults](../../../planor.example.toml), [validation](../../../src/main.rs) and [native controls](../../../src/settings_ui.rs). |
| Other pages | Keep color swatches with `#RRGGBB`, animation choices and app lists, numeric touchpad/mouse controls, hotkey capture and process/class rules with Ignore, Float or Tile. The [model](../../../src/settings_model.rs) supplies values and defaults; [SQLite](../../DB_SCHEMA.sql) holds `settings` and `window_rules` in `planor.db`. The embedded example is not a user file. |
| Saving | `SaveScheduler` uses [Debounce](../../../src/config_watch.rs) with 250 ms of quiet. `flush_save` requests reload after a guarded write. The file watcher is test-only. Draft isolation and explicit save status above are proposals, not current guarantees. |
| Diagnostics | [Master and child flags](../../../src/db.rs) gate capture. Physical Win+W needs both `enabled` and `win_w_enabled`. [Enter saves a note](../../../src/note.rs) with available evidence. Continuous traces are **off by default**; the example enables them with 60 s before and after. Video is separate. Preserve [tray access](../../../src/tray.rs), remaining recorder, trace, watchdog and auto-flagger controls, and [database workflows](../../LLM_DIAGNOSTICS_GUIDE.md). |

## Owner decisions before implementation

1. **Navigation:** Ship A first, or prioritize B’s cross-section search and non-default filter?
2. **Numeric input:** Keep the short autosave delay with the draft safeguard above, or wait for Enter/focus loss so even a long pause cannot save a partial number?
3. **Privacy:** Require a confirmation before enabling desktop video, including when restoring the master switch would resume it, or keep the current immediate toggle with an inline warning? Recommend confirmation in both Settings and the tray.
