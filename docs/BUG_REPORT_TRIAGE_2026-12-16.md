# Win+W bug report triage, 2026-12-16

Read-only analysis of six Win+W reports (#2-#7) filed on 2026-12-16 between 13:16:36 and 13:21:00
local (08:16-08:21 ET), plus the older stall incident #1 and the single `exceptions` row.

## Environment and evidence

- Live database copied with `target\release\planor.exe db export C:\temp\inc-copy.db`; every query and
  `dump-incident` ran on that copy. The live DB was never written.
- All six notes belong to **session 36**: app version **v0.16.0**, pid 12588, not elevated, portable
  (`target\release\planor.exe`), single monitor `LEN403A` 1920x1200 at 0,0, work area 1920x1140.
- Settings: all default (`q settings` reports no non-default keys). Diagnostics:
  `traces_enabled=true`, `watchdog_enabled=true`, `win_w_enabled=true`; **`continuous_traces=false`,
  `render_frames_enabled=false`, `video_recorder_enabled=false`**, auto-flagger off
  (`auto_flagger_level=off`, `auto_flagger_flags=0`). Only screenshots, traces, marks, spans and
  perf snapshots exist; every incident has `render_frame_count=0` and `video_frame_count=0`.
- The screen was never captured during motion. Every "flash"/"glitch" below is reconstructed from
  traces, marks, spans and the single trigger-time screenshot.

## Report table

| Report | Evidence | Cause / unknown | Duplicate of | Proposed fix | Confidence |
|---|---|---|---|---|---|
| **#2** "when an app opens, it flashes briefly the middle of the screen before being placed" (13:16:36, trigger QPC 18365698616) | 60 s window but traces cover only -29.1..-3.5 s (10 min floor pruned unpinned rows). Two new `Chrome_WidgetWin_1` windows appeared: 5113180 SHOW at -25.294 s and 3081550 SHOW at -21.694 s. Both show→EXPECT/park gaps exist: 58.4 ms (5113180) and 19.5 ms (3081550). Spans: `daemon.tick` 25.6 ms at +32.3 ms, journal 32 us, park `win32.place` 1.2 ms at +33.3 ms, scene/EXPECT at +58.4 ms. Parked rect preserves native 1287x999 at y=66 (OS default center size/position). Screenshot shows settled 3-tile layout. No frames/video. | Native newborn window is visible at its OS-default centered rect between SHOW and Planor's synchronous park (about 1-2 compositor frames here). The v0.15.0 startup placeholder (#179 / N-061) only covers once the Open sprite/overlay exists and ends when parked; it does not cover the event→park gap (journal/eligibility/tick + `win32.place`). Residual documented as N-061/#185; hiding the foreign window before show needs DWM cloak or pre-show placeholder, both previously rejected/deferred. | **N-061 / #185** (newborn on-screen-before-park). Same family as N-078 Explorer tear-off flash. | No safe small code fix found (would require cloaking/hiding a foreign window before its message loop pumps, a documented crash hazard). Recommend capturing with `render_frames_enabled` and video on; verify whether the gap can be shortened without parking before the durable journal capture. | High cause; exact pixels unverified |
| **#3** "on closing also there is a flash" (13:16:49, trigger 18379054409) | Close of UWP Keep Awake hwnd 984628 (`ApplicationFrameHost`, tile 1199..1920, middle of 3): mouse down -10017 ms, HIDE -9885.6 ms, DESTROY -9826.5 ms (59 ms into the 180 ms close animation), `REMOVE 984628 reason=hide`. Scene 22 moves terminal 66586 to clipped/parked (-236..957) and slides Chrome 3081550 in from 1565 to 963 using DWM thumbnails (`THUMB` 66586/3081550); closing sprite of 984628 tucks under left neighbour. No render frames, no video, no flagger flags. Screenshot is the settled 2-tile layout. | Close-frame handoff; the same class/process (`ApplicationFrameHost`) as the N-068 witness. With render frames and video off, the flashed pixels cannot be identified, so the specific close-frame defect (missing/blank closing snapshot, placeholder card, or native frame) is unproven. Consistent with N-068 close flash still open. | **N-068** (close flashes; recurrence on v0.16.0, main monitor). | None implemented (needs live capture). Keep N-068 open; next report must have `render_frames_enabled=true`, `video_recorder_enabled=true` and ideally pixel auto-flagger. | Medium |
| **#4** "there are positions where the graphic glitch very hard. even after its still glitched" (13:17:35, trigger 18424605789) | 14.6 s wheel-over-border resize burst (-34.07..-19.44 s): hundreds of `EV wheel`, ~1510 instant `resize` scenes, split widths oscillating down to 156/157 px (Firefox 5375324) and up to ~1900 px (Chrome 132132). Column minimum cached as **1 px** for Firefox (`state` column minimum=1; no `firefox.exe` row in `app_min_sizes`). `EV rejected` for Firefox at seq 63 w=830, seq 272 w=627, seq 1539 w=627; each grew the column but the column minimum stayed 1, so the next wheel notches shrank below 627 again. 58 `PLACE_ASYNC` lines in the window; slowest `win32.place` 54.4 ms (burst) and 19.3 ms near the end. Final scene 1540 at -19.44 s sets Firefox 0..627, Chrome 633..1920. Screenshot 20 s later shows Firefox at 627 px with a **solid #404040 vertical band x=469..512, y=1..1138** covering its content (previous target width was 470); #404040 is not a Planor source color. No render frames/video. | **Clear Planor defect:** wheel resize is allowed below the app's real minimum because the column's cached minimum is 1 (WM_GETMINMAXINFO timed out/never learned when Firefox was tiled), and `Event::Rejected` grows the column without raising that minimum, so the app is driven below its minimum repeatedly (156-627 px). That can leave browser content/repaint glitched and persisting. The exact #404040 band could not be attributed between Firefox stale surface and a Planor overlay artifact without render frames/video (new evidence needed; related N-081 stuck browser content). | **New** (Planor minimum-size defect). Possibly related to N-081 (browser content stuck at old client size) for the band. | **Implemented:** `Strip::raise_minimum` (`src/core.rs`) and the `Event::Rejected` grow branch (`src/daemon.rs`) now raise the column minimum to the verified refused length (when below the strip length), so later wheel/border resizes clamp at the app's real minimum. Regression test: `sim_tests::a_rejected_growing_frame_raises_the_column_minimum_so_resize_cannot_shrink_below_it`. | High for Planor defect; medium for glitch link |
| **#5** "when closing, the closing animation sometimes goes below the other window" (13:18:09, trigger 18458294039) | Only close in window: Chrome profile window 132132 HIDE at -28.218 s (scene 1541); remaining Firefox 5375324 grows 627→1920 snapped instantly (`PLACE 5375324 (0,0,627,1140) -> (0,0,1920,1140)` at -28.216 s). `close_neighbour` picks Firefox as anchor; `anim::resolve` tucks closing Chrome sprite from 633..1920 to -660..627 with `RightOf` clip on Firefox. Firefox covers the monitor after the snap, so `resolve_underneath_sprite_clip` falls back to drawing the sprite on top but clipped to the pre-close boundary x>=627: as the sprite slides left, its visible width shrinks from the left at x=627, appearing to go under/behind Firefox. No frames/video. | Closing animation slide-under design combined with #194's growing-neighbour fallback: the closing sprite is clipped to the neighbour's old edge, so it disappears beneath the other window instead of staying visible. Existing test `tests/anim.rs::non_empty_close_slides_underneath_neighbour_and_last_close_keeps_edge_slide` encodes this slide-under behavior; the owner now reports it as wrong. | **Related to N-068/#194**, not the same as the close flash; new owner complaint against slide-under when the neighbour fills the monitor. | Not implemented: changing it reverses a tested design (`Close mirrors open`, slide under neighbour) and needs an owner decision. Option: when the neighbour's final slot covers the monitor, use the top-layer edge slide (as for the last window) instead of `underneath`, and update the test. | Medium-high cause; fix needs decision |
| **#6** "when selecting a profile in chrome, the app really glitches out" (13:20:26, trigger 18595841280) | New Chrome window 4327012 SHOW at -22.7008 s, FG managed=false; scene 1545 (2 tiles: profile picker 263200 left, 4327012 right, 180 ms) at -22.590 s; old 263200 HIDE/DESTROY -22.583 s; scene 1546 (4327012 full width 0..1920, 180 ms) only **12.6 ms later** (-22.574 s). Render spans: 1545 at -22.5866 s, 1546 at -22.5740 s. During 1546 the overlay draws 4327012 as a DWM thumbnail **957 px wide at x=1508, 1089, 671, 464, 216** (`THUMB id=4327012 tile=...,0,957,1140`) while the real window is parked at 2944 and final slot is 0..1920: 0..1089, 1628..1920 etc. show desktop/behind for ~95 ms until landing at -22.391 s. Origin for 4327012 came from `self.current` of the in-flight Open scene (x=1508..2465, 957 wide), so `snap_growing_tile_for_handoff` (`intersect(target, origin) == Some(origin)`) returned false and the growing tile was not snapped. Also 110 ms show→EXPECT newborn gap and 16.2 ms `win32.place`; screenshot at trigger is a normal full-width Chrome. | **Clear Planor defect:** profile selection closes the picker and opens the browser window back-to-back; the second scene interrupts the first while the growing tile's origin is its mid-open off-screen-crossing rect. Since that origin is not fully inside the full-width target, the #194 no-matte snap is skipped and the overlay paints an origin-sized proxy across the monitor, leaving most of the tile uncovered (desktop visible). | **New** (related to N-080 open void and N-061 newborn; not #171). | **Implemented:** `snap_growing_tile_for_handoff` now snaps when the in-flight origin merely overlaps the growing target (`intersect(...).is_some()`), so the real full-width window is placed at once instead of sliding a 957 px proxy. Added assertion in `render::tests::closing_neighbour_growth_snaps_the_real_window_and_keeps_the_sprite_visible` with origin x=1508 w=957. | High |
| **#7** "when a tab is dropped, the direction is from the original window to its position" (13:21:00, trigger 18629682223) | Two Chrome tab tear-offs: 327920 (`HELD` at -31.23 s, managed on release, scene 1547, closed -28.8 s) and 656806 (`HELD` at -27.13 s, cursor at 421,181, carried OS frame 1879x1110 at y=159, parked at 2944). Scene 1549 at -26.729 s: 4327012 shrinks to left 0..957, new 656806 takes right 963..1920, 180 ms. `release_held_births` sets `open_start = frame(id)` (drop rect); `anim::resolve` uses `last_rect(id)` as Open `from` (drop rect) to the right slot, no underneath. Traces do not log sprite geometry; no frames/video. Screenshot shows two side-by-side Chrome windows. | The open sprite starts at the carried drop rect (near the original full-screen window, because the drop was inside it) and eases to the right tile: this is the documented N-056/#188 behavior ("dropped should start from here they are when dropped", test `tearoff.rs::...` and `tests/anim.rs::a_dropped_window_opens_from_its_drop_rect_not_from_the_origin_neighbour`). The note accurately describes the direction; whether it is a defect (owner wants another direction) is an owner decision, not a code regression. | **Related to N-078/#171** (Explorer tab tear-off) and N-056/#188 (Chrome drop rect). Not a regression of #171. | None implemented; contradicts the N-056/#188 test. If the owner wants the new window to slide in from the monitor edge instead of the drop rect, that is an owner decision and a test update. | Medium cause; low on intended behavior |
| **#1** `stall-daemon` 2026-12-15 16:40 (session 16) | Session 16 is **v0.14.3** (old build, test-run sessions 14-20 with rapid restarts, obs_written 23362): 47 s of traces show a storm of child-window CREATE events, then `STALL daemon 326 ms span=daemon.layout` at trigger; no screenshot; session exit clean. v0.16.0 session 36 has no STALL marks (only JANK marks and later notes). | Old-build test-run burst (pre-v0.15.0). v0.15.0 included the bounded per-window startup scan / #221 (`bf496d7`) and v0.16.0 did not stall. | Historical, related to N-043/#221. | No action. | High |
| Single crash row `uipi_denied` `win32::place` "raising a window above the tiles failed: Access is denied. (os error 5)" | `exceptions` id 1, session 17 **v0.14.3**, 40 ms after session 17 started (16:44:32), hwnd 18090370, exe_path null; session 17 ran 1.5 min and exited clean. No traces or `windows_seen` row for session 17. | Non-elevated daemon cannot raise an elevated window due to UIPI; this is recorded by design (`backend::raise_unmanaged` -> `record_place_error` -> `record_error`), rate-limited, not a crash. Old test-session artifact. | No current defect. | No action; not a crash. | High |

## Code changes and checks

Branch base: local dev HEAD `17f5728` (v0.16.0 merge).

- `src/core.rs`: `Strip::raise_minimum` raises a column's per-window minimum (clamped to the strip
  length).
- `src/daemon.rs`: `Event::Rejected` grow branch raises the column minimum to the verified refused
  length when it is below the strip length.
- `src/render.rs`: `snap_growing_tile_for_handoff` accepts a partial overlap between an interrupted
  in-flight origin and the growing target; unit test assertion added for the #6 origin
  (x=1508, w=957 → full 1920).
- `src/sim_tests.rs`: regression test
  `a_rejected_growing_frame_raises_the_column_minimum_so_resize_cannot_shrink_below_it`.

Checks run:
- `cargo fmt --all -- --check`: clean.
- `cargo check --bin planor --tests`: clean, no warnings.
- `cargo test --bin planor a_rejected_growing_frame_raises_the_column_minimum`: 1 passed.
- `cargo test --bin planor closing_neighbour_growth_snaps_the_real_window`: 1 passed.
- `cargo test --lib`: 1 passed.
- Not run: `node scripts/planor.mts verify` / `rebuild`, live tests, daemon start/stop (read-only
  triage constraints).

## Missing evidence for the next report

1. **`diagnostics.continuous_traces = false`**: pinned pre-window rows are not kept. Incident #2's
   60 s window held only 29.1 s of traces because unpinned rows older than the 10 min floor were
   rotated out before the export. Turn `continuous_traces` on so Win+W pins `[T-60s, T+60s]`.
2. **`diagnostics.render_frames_enabled = false`**: 0 rows in `render_frames`, `render_placed`,
   `render_proxies`, `render_holes`, `render_borders`. The transient overlay geometry (sprites,
   proxies, thumbnails, matte/backdrop, hole cuts) cannot be seen.
3. **`diagnostics.video_recorder_enabled = false`**: 0 rows in `video_frames`; no motion frames for
   flashes/glitches.
4. **Auto-flagger off**: `auto_flagger_level=off`, `auto_flagger_flags=0`; no pixel flags for black
   flashes, blank tiles, desktop-colour voids or proxy stretch.
5. Export the DB within ~10 minutes of a report (or pin continuously) so unpinned traces are not
   rotated out. The screenshots are trigger-time only; transient effects need frames/video.

## Hashes (SHA-256)

- DB export copy `C:\temp\inc-copy.db`: `116d7d5482334e53ffae8fc87da598d413af7bf93867823a534c7164c69cf900`
- `build/inc-2/screenshot.png`: `6a064906a1abac3ceb9dac7b459732be08dbe32dda951efb97bb69a5426ed7f8`
- `build/inc-3/screenshot.png`: `2b3a7ae79c8e1dc45dfae36da1d807eaad20c75d462eb6ada682035c4d0597a1`
- `build/inc-4/screenshot.png`: `0170371f385868a7bd5972d59261e39af08f3d316df62c015721e69ba8408cbf`
- `build/inc-5/screenshot.png`: `e28cfed34b6a1068c04c0af2e2b7f47318b5964c63338c0bfa6ea5b044257931`
- `build/inc-6/screenshot.png`: `b3a303319a44246ae6fd967e274c4ea6513070c1c7c542d27ef36e27c911e98a`
- `build/inc-7/screenshot.png`: `b563ab385725074d7fef6a45053d0bb5bfa466ffc66432b99c18d2ac89d89827`
- `build/inc-1/incident.txt`: `ec70863ea89d3966ec352803adb527fc807ff2e82c4ec2d7368c08b478f721b5`

Console hashes (same build):
- inc-2 `incident.txt` `e4815a771b290f3429af333e565943f2ded4d19eb40cdd98a2da7d360fd9750d`
- inc-3 `incident.txt` `8caf1835f3159d81d7dbcad09de0644aaf9ce455100a138707ece380479570b9`
- inc-4 `incident.txt` `874b2c94740f9a991f91d1dd41c37e675a2eb4ec22eadfddb3ba5e63e3d1c5b0`
- inc-5 `incident.txt` `8623c42b943df00beb318fd3518804185611e89709d65afca2c58f4bc19a6e37`
- inc-6 `incident.txt` `0720faf2f10334ced57b3b37ca3ebecb7f9282a83876d358534363f6cd4afed7`
- inc-7 `incident.txt` `4453fb675b7d541d8959f9d5262820211caf47e4bc623a961c19bc43d02b62d0`
