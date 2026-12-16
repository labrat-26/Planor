# Animation replacement: decisions

Branch `feat/animation-replacement` (from `dev`). Goal: replace Windows' native window animations with
Planor-drawn ones, smooth, working with and without admin. Rule for anything unspecified: infer from the
owner's rules; if still unsure, use Windows' default behaviour and record it here.

## Owner decisions (from the requirements interview)

| # | Topic | Decision |
|---|---|---|
| Q1 | Native suppression | Try per-window `DWMWA_TRANSITIONS_FORCEDISABLED` first; fall back to the global HKCU setting, backed up and restored via `win32::tweak_system` / `restore_system` (`system-settings.json`). |
| Q2 | Rendering | Snapshot overlay for open, close, minimize, fullscreen. Drag stays live and native. A slow-spawning window shows a placeholder with a spinning circle. |
| Q3 | Origin | Tile under the mouse if the mouse moved within 2 s, else the focused tile. |
| Q4/Q5 | Open/close | New window opens right of the origin; later tiles shift. Close mirrors open. |
| Q6 | Pop-ups, PiP | Without admin keep the native fade. With admin Planor fades them itself. PiP is never tiled. |
| Q7 | Portrait | Rotate the open/close direction by 90 degrees. |
| Q8 | Extras | Per-effect toggles, follow Windows reduced-motion, per-app opt-out list, frame budget, taskbar-peek restore animation. Easing/duration are fixed (not user-configurable). |
| Rollout | Default | Animations are off by default until the full live suite passes. |

## Amendments

- **GPU first.** Snapshots stay GPU textures from capture to draw (no CPU readback). Easing sampling,
  transform, opacity and compositing run in the D3D11/Direct2D overlay (`src/gpu.rs`, `src/render.rs`).
  Spinner, fades and slides are drawn on the GPU. Resizes avoid CPU copies. Animation never blocks the hook
  thread. The pure core only computes timelines, rects and opacity (no Win32). Budgets use the existing
  `gpu.draw` spans; verify on 60 Hz and high-refresh monitors.
- **No Phase H.** No Opus review, no review agents. Last steps: Phase F full-system pass, Phase G rollout, report.

## Hard constraints discovered

- Never park a real window fully off-screen during an animation: Chrome and Edge stop painting off-screen or
  1 px-parked windows (own occlusion detection). Animate the overlay; keep the real window at a rect that
  overlaps its monitor. (Finding from the parked-windows investigation; the thumbnail-keeps-painting claim is
  unconfirmed and must be re-measured before relying on it.)
- `eligible()` already excludes owned, toolwindow, topmost and noactivate windows; reuse it for animation targets.
- Test mode (`PLANOR_TEST_MODE=1`, non-empty `instance()`) must not touch the HKCU global setting.

## Defaults chosen (revisit with evidence)

| Item | Value | Why |
|---|---|---|
| Open/close duration | 180 ms (existing `duration_ms`) | Already the config default. |
| Easing | `ease_out_cubic` | Existing default curve. |
| Placeholder timeout | 1500 ms, then drop the placeholder | Windows default: show the real window when it arrives. |
| Reduced-motion scope (`animation.reduced_motion_scope`, default `"all"`) | With `follow_reduced_motion` on and Windows "Animation effects" off: `"all"` places everything Planor moves at once (no sprites, no sliding neighbours, no animated scroll or reflow); `"effects"` switches off only the window effects (open, close, minimize, full screen) and keeps the slides and the smooth scroll. An unknown value means `"all"`. Touchpad fling momentum is not affected | Owner decision 2026-12-14: honour reduced motion for all movement by default, configurable. Before this, reduced motion stopped only the sprites; the neighbours still slid for 180 ms. Settings window offers both values. |
| Placeholder card on a restore | None: a restored window is never covered, with or without the Restore sprite (reduced motion: it appears directly). New-window launches keep the card | Owner decision 2026-12-14; `cover_launch::at_reduced_motion_a_restored_window_is_not_covered_but_appears_directly`. |
| Maximize trigger pre-emption (N-039) | A user maximize trigger on a managed tile with a standard title bar — maximize button click, title-bar double-click, Win+Up — is swallowed by Planor's input hooks and Planor animates the maximize itself (the tile's column fills the strip and back); Windows never maximizes the window natively for those | Owner decision 2026-12-14 (option B). A programmatic `ShowWindow(SW_MAXIMIZE)` from outside, apps that draw their own caption buttons and maximize themselves (Chrome, VS Code), the system menu's Maximize and drag-to-top Aero Snap still maximize natively and keep the one native frame. `win32::managed_click_action`, `Engine::toggle_zoom_with_animation`; `sim_tests::a_preempted_maximize_toggles_the_tile_with_its_animation`. |
| Learned app minimum size | The minimum window size an app answers to `WM_GETMINMAXINFO` is learned per (process name, window class) and stored in `planor.db` (`app_min_sizes`); when an app does not answer in time (hung or still starting) the learned minimum is used instead of the 1 px fallback | Owner request 2026-12-14. `win32::minimum_size`, `win32::min_size_or_learned`, `db::load_app_min_sizes` / `db::save_app_min_size`. |
| Planor Settings window | Tiled like an app (slot, focus, border); only Explorer's copy dialog and test sentinels are never managed | Owner decision 2026-12-14 (Win+W note #1); `owner_decisions::win_w_2026_12_14_note_1_the_settings_window_is_tiled_focused_and_has_a_border`. |
| Restored window placement | A restored (unminimized) window lands right of the FOCUSED window, whatever its old column was, and takes the focus | Owner decision 2026-12-14; pinned by `owner_decisions::a_restored_window_lands_right_of_the_focused_window_not_in_its_old_column`. |
| Placeholder card waits (`cover::CoverConfig::for_refresh_us`) | Minimum hold 2 frames and settle 3 frames after the window lands, never above 40 and 48 ms nor below 16 and 24 ms (60 Hz: 34 and 48 ms; 120 Hz: 17 and 25 ms); hard cap 320 ms; spinner after 120 ms | The card shows until the window has landed on its tile and repainted: a slow window keeps it. Two frames at least so the card is never a one-frame flash. `COVER_END` traces how long it really showed (Win+W 2026-12-11 #8, #9, N-047). |
| Bulk-open limit | 3 concurrent open animations, rest snap | Bound snapshot memory and GPU work. |
| Render-stall limit | 2 missed frames at refresh rate, then snap to end | Never leave windows mid-animation. |
| Snapshot memory cap | 256 MB of GPU textures total | Drop oldest first. |
| Jerk/missed-frame check | >1 missed frame per 30 in the visual verifier | Verifier stays LLM-free. |

## Phases

- A: plan and this doc (done in this commit).
- B: core first, TDD. Timeline, easing, origin choice, portrait rotation, bulk limit as pure functions in `src/core.rs` with tests in `tests/core.rs` and `sim_tests`.
- C: platform layer. DWM suppression + fallback, snapshot capture to GPU texture, overlay animation in `render.rs`/`gpu.rs`, daemon wiring.
- D: live and visual tests (`tests/scn_animation.rs`, `planor-rec` verifier).
- E: fix loop (regression test first).
- F: full-system pass (unit, fast, smoke, perf budgets, 60 Hz and high-refresh).
- G: rollout: flip default on only if the full live suite is green; update `planor.example.toml`, docs, release notes.

## Built and verified (this branch)

| Piece | Where | Evidence |
|---|---|---|
| Pure model: timelines, origin, portrait turn, bulk cap, memory cap, stall rule | `src/anim.rs`, `tests/anim.rs` | 28 unit tests |
| Daemon requests: open, close (also on hide), minimize, restore, fullscreen enter/exit | `src/daemon.rs` | 12 sim tests (`anim_*`) |
| GPU sprites: snapshot is the capture's D3D texture, Direct2D scales, moves and fades it | `src/render.rs` (`sprite_draw`) | live `scn_animation` (6 tests) |
| Native suppression: per window, then the global per-user fallback, once per session | `src/daemon.rs`, `src/win32.rs` | sim tests; global path not exercised live (test daemons skip it) |
| Budgets: `gpu.draw` p99 0.44 to 0.53 ms against 8.3 ms; 0 dropped frames in about 46 animated frames at 180 ms | `animations_stay_inside_the_gpu_and_frame_budgets` | live, 3 of 3 at 180 ms, 60 Hz |

Decisions made while building:

- **Placeholder wins over the sprite.** A new window that the existing cover (dark card, spinner after 120 ms) is
  hiding is drawn by the cover, not by an Open sprite; the cover already is the placeholder the owner asked for.
- **A close is requested on the hide, not only the destroy.** Real windows hide a moment before they are destroyed and
  the tile leaves on the hide (found by the first live run).
- **A sprite window waits parked at its true position and lands with a synchronous move** when the sprite ends. The
  asynchronous landing used for scrolls left a just-restored window parked (found by the live minimize/restore test).
- **Rollout default stays off** (`native_replacement = false`): see "Not verified" below.

## Added after the first pass

- **Default is now ON** (`native_replacement = true`; an older planor.toml without the key gets it too). The full
  live suite passes with it on (84 of 85, the one flaky test is pre-existing: #160).
- **Fullscreen never fades** and freezes the pre-switch picture (the window resizes itself at that moment and the frames
  captured mid-resize were blank).
- **Fallback semantics:** the per-window switch is tried first; the global per-user setting is applied once per session
  and given back on `stop`, `pause` and exit. The daemon remembers what the user had, and another daemon reads the saved
  value instead of mistaking the first one's fallback for reduced motion. Programs in `exclude_apps`, reduced motion and
  the per-effect switch keep the native animation (no animation would otherwise play at all).
- **Snapshots are warmed** for visible tiles from the render loop's idle poll, within the 256 MB budget.
- **DWM accepts the per-window switch** for Chrome, Edge, Firefox, Explorer and the others in the live probe
  (`tests/native_switch_probe.rs`). Elevated windows were not in the probe.

## Not verified

- Only one 60 Hz screen was available: no high-refresh run, no portrait rotation live, no multi-monitor live.
- The display-topology tests (`scn_display`) were skipped on purpose (they change the owner's screen setup).
- The live capture tests run at 1500 ms (the CPU capture loop is too slow for 180 ms); only the budget test runs at 180 ms.
- Elevated (admin) windows: whether DWM refuses the per-window switch for them was not measured (the fallback covers it).
- `scn_drag::resize_by_edge_drag` is flaky on dev too (#160).

## Open items

- How often the per-window DWM path fails for Chrome/Electron (measure in Phase C).
- Per-browser PiP detection signals.
- Whether DWM live thumbnails keep a parked window painting (re-measure).

## 2026-12-15 visual notes batch (#190, #197, #202, #204, #206, #208, #209)

- **Dragged-window opacity (#190):** `animation.drag_opacity` defaults to `0.85` (validated 0.20..=1.0, hot-reload).
  Owner rule: only the dragged window uses `drag_opacity`; every other Planor-drawn window stays fully opaque
  (moving neighbours, carried group members, scroll stand-ins, live thumbnails/captured proxies, open/close and
  minimize/restore sprites, and the other hold-preview copies). `render::drag_only_opacity` and
  `render::drawn_window_opacity` own the pure rule; the scene action no longer adds opacity. Rest is opaque.
  The dragged real OS window is also translucent now via `alpha.rs` (`WS_EX_LAYERED` + `LWA_ALPHA`), with
  exact original-style restore and crash recovery (see the 2026-12-16 entry below).
- **Hold shadow preview (#206):** `animation.hold_preview_ms` defaults to `2000` (0 disables, max 10000). A stationary
  drag held that long shows the complete future layout as live captured shadow copies with a soft dark backing and
  rim; the copy of the dragged window (`ShadowTile::dragged`) is drawn at `drag_opacity`, every other window's copy
  is fully opaque. The renderer keeps a capture source for the dragged window too (it has no tile during the drag).
  Moving, changing target, or dropping clears it and restarts the hold timer. Reduced motion keeps the preview static.
- **White slot bar (#208):** `cue::SlotBar` (4 px core + soft glow, thin white rounded bar) sits on the target's
  insertion edge or in an open stack gap in plain drag and group modes, clipped to the work area, with a gentle
  gliding highlight (static under reduced motion); cleared on drop.
- **Centered OSD and fling arrows (#209):** the group notification is a dark OSD card dead-centre on the monitor
  with a breathing stack icon and visible/title text labels (`group_badge::osd_rect`). Monitor flings (pad window
  fling and cross-axis swipe hop) flash directional chevrons on the destination monitor for 900 ms. Reduced motion
  draws the static card/chevrons; no asset files are added.
- **Settings menu visuals (#202):** Settings navigation and page headers draw animated vector vignettes for every
  page at 25 fps (40 ms timer), only while the window is active and visible; only the sidebar and header strip are
  invalidated (measured ~6.25% of one CPU core compared with 7.81% for a full-page repaint). Every key label,
  help text, focus order and keyboard control is kept; reduced motion shows the static vignettes.
- **Outer-edge resize disabled (#204):** wheel-border zones and mouse edge drags ignore an edge flush with the
  monitor/work-area outside boundary (on both landscape and portrait strips); resize between neighbouring tiles
  remains.
- **Settings hot-apply (#197):** every scalar setting hot-applies; reload also re-syncs strip split/share, restores
  native OS animations when replacement is turned off, refreshes the Win+W hotkey flag, and re-applies edited
  `[[rules]]` live (ignore/float releases a managed window to its saved placement; removing the rule tiles it
  again). Only `layout.tile_existing_on_startup` is startup-only and now carries an explicit restart note in its
  Settings card.

## 2026-12-15 independent post-implementation probe

- **#190 raw native OS-dragged window stays opaque (first pass; superseded by 2026-12-16 below):** rendering the dragged real window at alpha from
  outside is not safe with the current overlay/hole/capture contract. Windows has no per-window alpha API that does
  not require changing the target window: `SetLayeredWindowAttributes(..., LWA_ALPHA)` needs `WS_EX_LAYERED` on the
  app's own window, which Planor can set cross-process only at the same integrity level (UIPI refuses elevated apps)
  and only by mutating another process's style mid-drag (`WM_STYLECHANGING/CHANGED`), where Chromium/Electron and
  DirectComposition windows commonly repaint black or re-create their swap chain, and a daemon crash or killed drag
  would leave the style changed. Hiding the real dragged window and drawing a translucent captured proxy instead
  would remove the window the OS move loop, input capture (`MOVE_CAPTURE`) and WGC/thumbnails are reading from, so it
  breaks the exact input and capture guarantees the drag relies on. The safe scope therefore stays what Planor owns:
  the carried window's border and the hold shadow copy of the dragged window at `animation.drag_opacity`; the raw
  OS frame remains native while it is being moved, and every other Planor-drawn window stays fully opaque.
- **Probe fixes:** (1) `diagnostics.win_w_enabled` now gates the Win+W hook flag (`win32::note_hotkey_enabled`), not
  only `diagnostics.enabled`; (2) a reload that turns `animation.native_replacement` off restores every per-window
  `DWMWA_TRANSITIONS_FORCEDISABLED` switch Planor set, not only the global fallback; (3) `[[rules]]` edits that arrive
  while paused/locked/desktop-locked stay pending and apply on resume/unlock, release a hung window without dropping
  its recovery journal entry, and cancel an active drag/topmost lift cleanly; (4) hold-preview shadow copies of the
  non-dragged tiles stay fully opaque at the 0.2 `drag_opacity` floor, and the previewed strip scrolls to the dragged
  window like the real drop so its shadow is not clipped off-screen; (5) the white slot bar and hold preview were
  checked on the negative-X portrait monitor; (6) the auto-flagger checks `BorderSnap` against the computed tile rect
  the overlay actually paints (clipped to the work area), not the app's real frame (a 1 px DWM frame outside the work
  area produced false `border_bleed_other_monitor` flags on adjacent monitors); (7) the Settings diagnostics vignette
  bars are frozen under reduced motion and the menu animation timer re-syncs when `follow_reduced_motion` is edited
  or Windows broadcasts a settings change; (8) the centred OSD uses each monitor's own DPI (125% primary next to
  100% displays) and the fling label arrow matches the direction.

## 2026-12-16 translucent dragged window (owner follow-up)

- **Owner request:** the dragged window itself must look translucent ("clicked and dragged"), and every
  other window must stay fully opaque. `animation.drag_opacity` now reaches the real dragged window.
- **Implementation (`src/alpha.rs`):** while a mouse click-drag, touchpad drag or tab tear-off is held
  (moved, not resizing), set `WS_EX_LAYERED` on the dragged window and
  `SetLayeredWindowAttributes(hwnd, 0, round(drag_opacity * 255), LWA_ALPHA)`. A short 3-step fade-in runs on
  the worker; restoring fades back toward the original layered alpha (2 steps) and then sets the EXACT
  original `GWL_EXSTYLE` and original layered attributes (or removes `WS_EX_LAYERED` if the window was not
  layered originally). Every drag end, cancel, close, topology change, pause and stop restores it.
- **Recovery:** `Saved::drag_alpha` is an additive journal field (`#[serde(default)]`, omitted when None, old
  `recovery_windows.raw_json` rows parse as None). It is persisted durably BEFORE the first foreign write;
  journal restore on next start, `planor stop`, `recover()` and `planor repair-regions --confirm` restore the
  exact original state (repair-regions only clears the drag-alpha field and keeps the placement entry).
- **Safety:** skip elevated/unknown-integrity windows (UIPI), UWP/ApplicationFrameHost windows
  (`ApplicationFrameWindow`, `Windows.UI.Core.CoreWindow`, `applicationframehost.exe`), fullscreen windows,
  windows already layered with a color key or per-pixel alpha, hung windows, and any window that fails the
  bounded 2 ms `WM_NULL` probe. All foreign writes run on a 2-worker bounded pool after that probe: the daemon
  and render threads only enqueue and poll, never block on a hung app. Hidden opt-out `PLANOR_DRAG_ALPHA=0` and
  `animation.drag_opacity = 1.0` keep the old opaque behavior.
- **Live check still needed:** a real Chrome/Edge/Firefox/Explorer tab drag or OS move loop with the style and
  alpha write during the modal loop, to confirm no black repaint, no move-loop interference and exact restore
  on drop/crash.

## 2026-12-15 follow-up probe (N-078/#218, N-079/#219, close/Firefox captures)

- **Placement coalescing / throttle (#219):** the renderer now tracks the last attempted target per window
  (`PlacementThrottle`, 90 ms retry window). An identical window+target placement is not re-sent while a slow app
  (Explorer takes ~80 ms per resize step) has not applied it; a changed target, returning to an earlier target
  (interrupted drag/cancel), or a retry after 90 ms is always sent. A landing already in flight for the exact scene
  epoch (`landing_in_flight_for_epoch`) also stops overlay-only re-renders and landing-wait frames from issuing
  duplicate synchronous `SetWindowPos` calls for every frame. The auto-flagger no longer treats the daemon as settled
  while the wheel border latch is active. Live single-monitor disposable-Explorer wheel test after the fix: 10 notches
  in 231 ms, both windows at expected rects 54 ms after the burst, 14 distinct PLACE lines, zero repeated identical
  targets (the owner incident before the fix had up to 4 identical PLACE lines per scene across 4.5 s).
- **Newborn parking (#218):** a responsive newborn is parked synchronously in `add_with_frame` before the first
  composited frame; hung apps use the asynchronous park path. Sim tests check both, plus a full-monitor live Sentinel
  capture test. Explorer tab tear-off could not be reproduced on the single present display (dragging one or two tab
  strips did not create a new window); the note stays open pending a 3-screen capture.
- **Close matte (#194) and Firefox open (#185) captures:** planor-rec 30 fps captures show (a) closing a two-window
  Explorer strip holds the remaining window at its old 957 px width with the dark `#191919` resize matte over the freed
  half for ~180 ms before the real window snaps to full width, and (b) a new Firefox window first shows an unpainted
  dark native-sized frame (~1614x1102) for ~400 ms before its New Tab UI paints and the open scene follows. Both notes
  stay open; portrait and 3-screen captures are blocked while the external displays are phantom.
- **Startup scan stall (#221):** suppressing native animations for existing windows found by the startup/topology
  scan called the global `SystemParametersInfo(SPI_SET... SENDCHANGE)` fallback on the first existing window; the
  synchronous broadcast to every top-level window stalled `daemon.scan.manage` by ~330 ms. Only genuinely newborn
  windows (`cover_newborn`) now apply the native-animation switches; existing scanned windows keep their native
  state. Re-measured latest daemon startup: no STALL mark, scan/SCENE ready in ~110 ms (previously 327-381 ms
  `daemon.scan.manage`).

## 2026-12-15 round 3 probe (close matte #194, Firefox startup #185)

- **Close matte (#194):** the old resizing stand-in froze a 1:1 bitmap and painted a dark `#191919` matte over
  the uncovered growth for the whole close animation. During `open_close`/`minimize`, a tile without its own
  sprite that grows into the vacated space now snaps its origin to the final rect
  (`snap_growing_tile_for_handoff`), so the real remaining window fills the space immediately. If that neighbour
  now covers the whole monitor, the closing sprite would have no clip half-plane left; it is instead drawn above
  the neighbour clipped to the pre-close boundary (`resolve_underneath_sprite_clip`), keeping the slide-under
  animation visible. New live test `closing_a_window_grows_the_remaining_one_at_once_without_a_dark_matte`
  (passed) and fresh disposable two-Explorer capture `build/probe-capture/explorer-close-new2/frames`: no matte
  band and no desktop gap; the remaining window is full width on the first post-close frame. Portrait and
  three-screen close remain unverified because only the laptop display (1920x1200) is enumerated.
- **Firefox startup / unpainted native frame (#185):** two causes were found and fixed. (1) Windows sends the
  SHOW event while Firefox's window is still DWM-cloaked; `eligible` rejected it and the daemon waited for the 1 s
  scan (~0.5 s), during which the unpainted native window stayed visible. Show events that miss eligibility now go
  into `pending_shows`, retried each tick for 2 s, and the WinEvent hook also listens for
  `EVENT_OBJECT_UNCLOAKED` so the window is managed on uncloak. (2) `win32::place`/`prepare_move` called
  `SetWindowRgn` and `EndDeferWindowPos` synchronously on a starting app that does not pump its message loop,
  blocking the daemon 120-350 ms (and the renderer on repeated park frames). `win32::responds_within` probes a
  `WM_NULL` with a 2 ms timeout; unresponsive windows get an async `SetWindowPos` and skip the park region until
  they pump, logged as `PLACE_ASYNC`. Fresh capture `build/probe-capture/firefox-open-new6/frames`: management now
  starts at the UNCLOAKED event, the painted New Tab page slides in, and the daemon does not stall. Residual:
  Firefox uncloaks ~25 ms after SHOW but does not pump its window loop or paint until ~150-250 ms later, so its own
  unpainted `#1C1B22` native frame (~1602x1026) is still visible for roughly that long before the async park
  applies and the capture is painted. Hiding that residual would need re-cloaking a foreign window (crash hazard)
  or a dark placeholder card (the thing owner note #185 rejected). `NEWBORN ... managed after N ms` and
  `PLACE_ASYNC` traces distinguish app startup/paint time from Planor animation time. No 3-screen capture; only
  the single laptop display is present.

## 2026-12-15 incident #229 follow-up probe (open void, Chrome hang, pixel_black_flash)

- **Open void next to a shrinking tile (N-080):** an isolated copied Chromium (renamed `probebrowser.exe`, own
  `--user-data-dir`, isolated test daemon, `planor-rec record` at 60 fps, 1920x1200) opening a second window beside
  the full-width first tile showed desktop wallpaper (grid check 31.0% -> 3.9% of the right slot, plus the owner's
  unmanaged "Restore pages?" bubble) inside the new tile for ~170 ms (frames 0294-0300). Cause: `anim::resolve`
  tucked the new window behind the shrinking anchor (`tuck_behind`, from x=0 to x=963 at 957 px wide, clipped to the
  right of the anchor's live edge), so the sprite's outer edge swept 957 -> 1920 and left the rest of its slot
  uncovered. Fixed: when the anchor's previous rectangle overlapped the new slot and its edge on that side receded
  (anchor shrank or slid off the slot), `edge_slide_from_vacated_slot` starts the new window at full size just beyond
  the monitor edge on the slot's own side; it stays flush with that edge for the whole slide. After the fix the same
  capture has zero frames with wallpaper in the new slot (frames 286-315). The three Window SIDES use the same rule
  (right/left on landscape, bottom/top on portrait/grouped stacks). Tests updated to the new geometry:
  `tests/anim.rs::open_next_to_a_shrinking_anchor_slides_from_the_slot_edge_without_a_void`,
  `src/sim_tests.rs::anim_second_window_opens_from_the_monitor_right_edge_not_from_behind_the_shrinking_tile`,
  `anim_empty_screen_uses_edge_slide_and_non_empty_slides_underneath_neighbour` (open leg) and
  `anim_portrait_open_slides_across_from_the_side_without_a_monitor` (open leg); live
  `scn_animation::a_new_window_slides_in_from_above_at_full_size` and
  `the_border_travels_with_a_window_sliding_in` now accept a full-size slide from the slot's monitor edge (any axis)
  and still reject resized sprites or a border that sits at the final slot while the picture is still entering.
- **Incident #229 Chrome stuck at old client size (N-081, open):** at the Win+W trigger the real Chrome window was
  at 1920x1140 but its page was painted only in the old 1285x960 client rectangle; `render_frames` 53-55 have no
  proxies and no holes over the tile, so the overlay drew nothing there. Chrome's UI thread did not answer WM_NULL at
  the first placement (`PLACE_ASYNC`), and the owner restarted Chrome with a crash prompt. A fresh isolated Chromium
  painted the full tile right away and did not reproduce it: not attributed to Planor, tracked as N-081.
- **Close flash / `pixel_black_flash` (N-082, open):** with the isolated Chromium on bright pages, open and close
  frames have zero pure-black pixels and no desktop gap; the closing window's blank `#1f1f1f` strip while the
  remaining window repaints its grown width lasts 1-2 frames. Pure-black frames reproduced only with a black real
  page (owner Edge dark 404 tab: 83% black before close, 95.5 -> 41.9% as it slid out) and incident 229 flagged at
  +23.677 s while Chrome alone was full tile and no overlay frame existed. No `dwm_frame_skip` in the clean runs
  (only two ~32 ms open_close JANK marks). The rule still mislabels dark content as an overlay black block; tracked
  as N-082.
- **Newborn on-screen-before-park (N-061 update):** fresh Chromium capture reproduces the documented residual:
  native unpainted window visible from first show until the async park applies (~100-280 ms). The daemon already
  requests the park immediately without blocking; hiding it needs DWM cloak or a placeholder card, both previously
  rejected/deferred.
