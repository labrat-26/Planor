# Browser parking experiments: does a parked browser keep painting?

Standalone Win32 measurements for Planor, 2026-12-16. The question: when Planor parks a browser
window (Chrome, Edge, Firefox) so it is not visible, which parking method keeps the page painting
(a playing video keeps advancing frames), hides every browser pixel, does not take mouse input, and
restores the window exactly?

**Answer in one line:** On this machine the current method (A: 1 px park at the monitor's bottom
edge behind a `SetWindowRgn` hiding region) does **not** keep painting in the standalone probe — the
1 px strip sits on the taskbar row (`y = 1199`, taskbar `y = 1140..1199`), and Chrome/Edge produce
0 frames per 2 s while Firefox produces about 1 frame per 2 s. Moving the same 1 px strip to the
bottom edge of the work area just above the taskbar (A3, `y = 1139`) or to the top edge (A2,
`y = 0`) keeps painting on all three browsers. The layered-window method (D) also keeps painting on
all three, with no visible pixel and no input. No method hides the browser **and** keeps it painting
with zero foreign writes across all three browsers: G1 does it without an extra window write on
Chrome/Edge only by requiring browser launch flags, and F has no browser write but only works by
leaving a visible opaque cover window over the screen area (and swallowing clicks). Details, ranking
and raw data below.

**Final decision (lead, after the measurements):** implement **A3** in Planor as the production
fix — park the 1 px strip on the edge of the monitor **work area** (above the taskbar) instead of
the monitor bounds, keeping the existing hardened region code. `physical_park_rect` now takes the
work rect and monitor bounds for each monitor, prefers the work-area bottom edge (`y = work.bottom
- 1`), then the work-area top edge, then the right and left work-area edges, still rejecting any
candidate that touches a neighbouring monitor. In the live Planor tests (isolated test daemon,
throwaway Chrome/Edge profiles) the parked window now sits at `y = 1139` on the 1920×1200 monitor
with work area `1920×1140` and paints at 116/116/127 frames per 2 s (Chrome) and 111/117/130
frames per 2 s (Edge); before the fix the same live tests parked at `y = 1199` (work-area geometry
check failed) with 117/116/129 (Chrome) and 99/117/117 (Edge) frames per 2 s. The 1 px DWM shadow
line remains visible with A3; **D (layered alpha 0) is the follow-up candidate if the 1 px shadow
line is not acceptable**.

## Environment and method

- OS: Windows 11 26H2, build `10.0.26300.10251`, x64.
- Display: one monitor `1920x1200` at 60 Hz, **125 % scale (120 DPI)**; work area `1920x1140`;
  taskbar at the bottom, `60 px` high (`Shell_TrayWnd` rect `[0,1140,1920,60]`).
- Browsers: Chrome `159.0.8154.59`, Edge `159.0.4402.55`, Firefox `162.0`.
- Caller: standalone `tools/parking-probe` crate, per-monitor-v2 DPI aware; Chrome/Edge/Firefox
  each launched with a unique throwaway profile (`--user-data-dir=<unique>` / Firefox `-profile
  <unique>`), never an existing browser process. The main Planor daemon was stopped before the
  browser runs (after confirming no non-disposable browser window was visible) and restarted at the
  end. The probe itself does not use Planor.
- Probe page (`frames.html`): solid `#ff00ff` page with a `requestAnimationFrame` counter (`P`), a
  real `<video>` fed by `canvas.captureStream(30)` with `requestVideoFrameCallback` (`V`), and a
  `mousedown` counter (`C`), all written to `document.title` as `P<raf> V<video> C<clicks>`. The
  browser window starts at visible rect `(100,100,900,700)`.
- A helper UI thread owns three probe windows: a full-screen solid-green sentinel behind the
  browser (reference backdrop for screenshots), a small gray "control" focus window at
  `(1400,80,160,100)`, and on demand a solid-blue cover window. The desktop is captured with GDI
  `BitBlt` of the screen; before launching a browser a reference screenshot is taken with the
  sentinel showing.
- Each run: place the browser on-monitor → foreground it → baseline 2 s sample → foreground the
  control window → snapshot window state → apply the parking method → wait 1.6 s → screenshot,
  visibility analysis, 3 × 2 s frame samples → hit-test + real left click → taskbar/Alt+Tab probe →
  restore → wait 1 s → snapshot again and compare with the pre-park snapshot → foreground browser
  and sample 2 s after restore.
- **Repeat policy:** every method × browser was run **3 independent times** with a fresh browser
  process/profile. B4 on Chrome was repeated 3 more times (6 runs) after one freeze appeared. A
  sample is 2 s; numbers below are frames per 2 s. On-screen baseline is about 117–130 rAF frames
  per 2 s (≈60 fps) and 57–65 video frames per 2 s on Chrome/Edge; Firefox rAF is 120 per 2 s and
  its video callback alternates between ≈40 and ≈60 per 2 s in both the baseline and parked runs
  (same as baseline in every painting run).
- **Visible pixels** are pixels inside the window's on-monitor visible-frame rectangle (DWM
  `DWMWA_EXTENDED_FRAME_BOUNDS`) that differ from the reference backdrop (or from the cover) in the
  parked screenshot, excluding pixels covered by the topmost taskbar. DWM drop-shadow pixels over
  the green sentinel are counted separately (`shadow`). A parked method that still shows page
  content has magenta pixels (`#ff00ff`); none of the hidden candidates did.
- **Input taken** = the real left click at the tested point either reached the browser page (page
  click counter increased) or made the browser the foreground window. Clicks landing on the probe
  sentinel/cover (pass-through or cover) count as "browser did not take input". A/H were clicked at
  the old on-screen center (now sentinel); the taskbar strip itself was never clicked. A3 was
  clicked at the strip point `(200,1139)`; A2/B/B4 at `(200,0)`.
- **Taskbar / Alt+Tab** was read by UI Automation (taskbar button names, compared with a pre-launch
  baseline) and by opening the real Alt+Tab switcher, capturing its thumbnail UI, and counting the
  page's magenta pixels in that screenshot; the switcher was cancelled with Esc. (The modern
  Windows 11 Alt+Tab switcher exposes no UIA list items.)
- **Restore exact** compares outer rect, DWM extended bounds, style, ex-style, visible, iconic,
  cloaked bits, window region kind/box, desktop GUID and `WINDOWPLACEMENT` show/normal rect against
  the pre-park snapshot. All 168 runs that made a change restored with zero field differences
  (including style/region/desktop state); post-restore frames were back at baseline.
- **Foreign write** in the table means a write to the foreign browser window beyond normal
  `SetWindowPos` placement (region, style, layered attribute, show state, desktop membership, DWM
  cloak). The exact APIs are in the last column.
- **DPI:** 100 % was **not tested**: this machine is fixed at 125 % scale and changing display
  scaling safely would require changing the owner's display settings/signing out. All measurements
  are at 125 % (120 DPI). The 1 px geometry and DWM shadow margins are physical pixels; verify at
  100 % before rollout.

## Main table (method × browser × DPI)

`rAF / video` = min / median frames per 2 s over all samples (3 runs × 3 samples = 9 samples;
B4 Chrome has 18 samples from 6 runs). `visible` is from the parked screenshot. `input` is
`yes` when the browser took the click. For F methods the browser itself took no input, but the
cover window swallowed the click (see text).

| Method | Browser | DPI | rAF frames / 2 s parked (min / median) | Video frames / 2 s parked (min / median) | Browser pixels visible while parked | Input taken by browser? | Taskbar / Alt+Tab | Restore exact | Foreign write needed |
|---|---|---:|---:|---:|---|---|---|---|---|
| A | chrome | 125% | 0 / 0 | 0 / 0 | 0 browser content (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A | edge | 125% | 0 / 0 | 0 / 0 | 0 browser content (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A | firefox | 125% | 0 / 1 | 0 / 1 | 0 browser content (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A2 | chrome | 125% | 114 / 117 | 57 / 59 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A2 | edge | 125% | 117 / 117 | 58 / 59 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A2 | firefox | 125% | 119 / 120 | 56 / 60 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A3 | chrome | 125% | 114 / 117 | 57 / 59 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A3 | edge | 125% | 117 / 117 | 58 / 59 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| A3 | firefox | 125% | 120 / 120 | 40 / 60 | 0 content; 900 px DWM shadow line | no (0/3) | yes / yes | yes (3/3) | Yes: SetWindowRgn |
| B | chrome | 125% | 113 / 117 | 57 / 58 | 0 content; 900 px DWM shadow line | yes (3/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| B | edge | 125% | 116 / 117 | 58 / 59 | 0 content; 900 px DWM shadow line | yes (3/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| B | firefox | 125% | 119 / 120 | 40 / 59 | 0 content; 900 px DWM shadow line | yes (3/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| B4 | chrome | 125% | 0 / 116 | 0 / 58 | 2672 px content (3 rows); 928 shadow | yes (6/6) | yes / yes | yes (6/6) | No extra (SetWindowPos only) |
| B4 | edge | 125% | 114 / 116 | 58 / 58 | 2672 px content (3 rows); 928 shadow | yes (3/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| B4 | firefox | 125% | 119 / 120 | 40 / 41 | 2672 px content (3 rows); 928 shadow | yes (3/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| C | chrome | 125% | 0 / 0 | 0 / 0 | 0 (off monitor) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| C | edge | 125% | 0 / 0 | 0 / 0 | 0 (off monitor) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| C | firefox | 125% | 0 / 1 | 0 / 1 | 0 (off monitor) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| D | chrome | 125% | 114 / 117 | 58 / 59 | 0 (fully invisible) | no (0/3) | no / no | yes (3/3) | Yes: SetWindowLongPtrW(GWL_EXSTYLE) + SetLayeredWindowAttributes(LWA_ALPHA=0) |
| D | edge | 125% | 116 / 117 | 58 / 59 | 0 (fully invisible) | no (0/3) | no / no | yes (3/3) | Yes: SetWindowLongPtrW(GWL_EXSTYLE) + SetLayeredWindowAttributes(LWA_ALPHA=0) |
| D | firefox | 125% | 119 / 120 | 40 / 60 | 0 (fully invisible) | no (0/3) | no / no | yes (3/3) | Yes: SetWindowLongPtrW(GWL_EXSTYLE) + SetLayeredWindowAttributes(LWA_ALPHA=0) |
| E | chrome | 125% | 114 / 117 | 57 / 59 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (attempt refused): IVirtualDesktopManager::MoveWindowToDesktop (public) |
| E | edge | 125% | 114 / 116 | 57 / 58 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (attempt refused): IVirtualDesktopManager::MoveWindowToDesktop (public) |
| E | firefox | 125% | 119 / 120 | 40 / 41 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (attempt refused): IVirtualDesktopManager::MoveWindowToDesktop (public) |
| E2 | chrome | 125% | 0 / 0 | 0 / 0 | 0 (other desktop) | no (0/3) | no / no | yes (3/3) | Yes: winvd::move_window_to_desktop (IApplicationView private) |
| E2 | edge | 125% | 0 / 0 | 0 / 0 | 0 (other desktop) | no (0/3) | no / no | yes (3/3) | Yes: winvd::move_window_to_desktop (IApplicationView private) |
| E2 | firefox | 125% | 0 / 1 | 0 / 1 | 0 (other desktop) | no (0/3) | no / no | yes (3/3) | Yes: winvd::move_window_to_desktop (IApplicationView private) |
| F | chrome | 125% | 115 / 117 | 57 / 59 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F | edge | 125% | 114 / 117 | 57 / 59 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F | firefox | 125% | 119 / 120 | 40 / 41 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F2 | chrome | 125% | 114 / 116 | 57 / 58 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F2 | edge | 125% | 116 / 117 | 58 / 59 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F2 | firefox | 125% | 119 / 120 | 55 / 59 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F3 | chrome | 125% | 116 / 117 | 57 / 58 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F3 | edge | 125% | 116 / 117 | 58 / 59 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F3 | firefox | 125% | 119 / 120 | 40 / 41 | 0 browser; opaque cover window visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F4 | chrome | 125% | 0 / 0 | 0 / 0 | 0 browser; 27000 px cover caption/border visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F4 | edge | 125% | 0 / 0 | 0 / 0 | 0 browser; 27000 px cover caption/border visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| F4 | firefox | 125% | 0 / 0 | 0 / 0 | 0 browser; 27000 px cover caption/border visible | no (0/3) | yes / yes | yes (3/3) | None (browser untouched; own cover) |
| G0 | chrome | 125% | 0 / 0 | 0 / 0 | 0 (minimized) | no (0/3) | yes / yes | yes (3/3) | Yes: ShowWindow(SW_SHOWMINNOACTIVE) |
| G0 | edge | 125% | 0 / 0 | 0 / 0 | 0 (minimized) | no (0/3) | yes / yes | yes (3/3) | Yes: ShowWindow(SW_SHOWMINNOACTIVE) |
| G0 | firefox | 125% | 0 / 0 | 0 / 0 | 0 (minimized) | no (0/3) | yes / yes | yes (3/3) | Yes: ShowWindow(SW_SHOWMINNOACTIVE) |
| G1 | chrome | 125% | 114 / 117 | 57 / 59 | 0 (off monitor) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| G1 | edge | 125% | 117 / 117 | 58 / 58 | 0 (off monitor) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| G2 | chrome | 125% | 0 / 0 | 0 / 0 | 0 (minimized) | no (0/3) | yes / yes | yes (3/3) | Yes: ShowWindow(SW_SHOWMINNOACTIVE) |
| G2 | edge | 125% | 0 / 0 | 0 / 0 | 0 (minimized) | no (0/3) | yes / yes | yes (3/3) | Yes: ShowWindow(SW_SHOWMINNOACTIVE) |
| H | chrome | 125% | 0 / 0 | 0 / 0 | 0 (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| H | edge | 125% | 0 / 0 | 0 / 0 | 0 (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| H | firefox | 125% | 0 / 1 | 0 / 1 | 0 (taskbar hides row) | no (0/3) | yes / yes | yes (3/3) | No extra (SetWindowPos only) |
| I | chrome | 125% | 116 / 117 | 57 / 59 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (refused): DwmSetWindowAttribute(DWMWA_CLOAK) |
| I | edge | 125% | 114 / 115 | 55 / 58 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (refused): DwmSetWindowAttribute(DWMWA_CLOAK) |
| I | firefox | 125% | 119 / 120 | 40 / 41 | 626730 (window still visible) | yes (3/3) | yes / yes | yes (3/3) | Yes (refused): DwmSetWindowAttribute(DWMWA_CLOAK) |
| J | chrome | 125% | 0 / 0 | 0 / 0 | 0 | no (0/3) | no / no | yes (3/3) | Yes: ShowWindow(SW_HIDE) |
| J | edge | 125% | 0 / 0 | 0 / 0 | 0 | no (0/3) | no / no | yes (3/3) | Yes: ShowWindow(SW_HIDE) |
| J | firefox | 125% | 119 / 120 | 40 / 41 | 0 | no (0/3) | no / no | yes (3/3) | Yes: ShowWindow(SW_HIDE) |

## What each candidate did

### A — baseline: 1 px on-monitor park behind hiding region (Planor current method)

Parked visible rect `(0,1199,900,700)` (1 px row at the monitor's bottom edge, inside the taskbar
area `y=1140..1199`) plus a `SetWindowRgn` region cutting every monitor rect out of the outer rect
(region kind `COMPLEXREGION`, box `[0,0,916,708]`), with the region cutting the visible 1 px row.

- Chrome: **0 / 0** rAF and **0 / 0** video frames per 2 s in 3/3 runs.
- Edge: **0 / 0**, **0 / 0** in 3/3 runs.
- Firefox: **0 / 1**, **0 / 1** in 3/3 runs (typically `[1,0,1]` per run — a stray frame; far below
  the 60-per-2 s criterion).
- 0 visible content pixels (the taskbar covers the row); no browser input; taskbar/Alt+Tab present;
  restore exact 3/3; writes: `SetWindowPos` + `SetWindowRgn`.
- **Flaky? No — consistently frozen** on all three browsers in this environment. H (same geometry
  without region) froze identically, and A3/A2 (same region on an exposed edge) painted, so the
  failure is caused by the 1 px strip being on the taskbar/outside the visible work area, not by
  the region shape itself. (The existing `browser_keeps_painting_while_parked` test was not run
  here; its comment says the bottom edge was preferred after right-edge freezes. On this taskbar
  layout the bottom monitor row is the taskbar row.)

### A2 — top 1 px + hiding region; A3 — work-area bottom 1 px + hiding region (fix to A)

- A2 parks visible rect `(0,-699,900,700)` (row `y=0`, top edge) + the same hiding region.
- A3 parks visible rect `(0,1139,900,700)` (row `y=1139`, immediately above the taskbar at
  `y=1140`) + the same hiding region.
- Chrome/Edge: **114–117** rAF min/median (video 57–59) in 3/3 runs for both; Firefox **119–120**
  rAF (video 40–60 = same as its baseline) in 3/3.
- Visible: **0 browser content pixels**; a **900 px DWM shadow line** remains visible along the
  edge (gradient pixels such as `(47,132,47)` over the green sentinel; screenshots
  `parking_shots/A2-top-edge-crop.png`, `parking_shots/A3-bottom-edge-crop.png`). Magenta content
  pixels = 0.
- Input: click at the strip point hits the sentinel (pass-through), not the browser, because the
  region removes the strip from hit-testing; browser took input **no** (3/3).
- Taskbar / Alt+Tab: browser still listed (`yes / yes`). Restore exact 3/3. Foreign write:
  `SetWindowRgn` (+ `SetWindowPos`).

### B — 1 px top strip without region (control); B4 — 4 px top strip without region (diagnostic)

- B: **113–117** (Chrome), **116–117** (Edge), **119–120** (Firefox) rAF per 2 s — painting.
  Visible: only the 900 px DWM shadow line, **0 content pixels** (the 1 px row renders shadow, not
  page pixels). **Input taken: yes 3/3** — click at `(200,0)` reached the page (page click delta 1)
  and made the browser foreground. So a 1 px exposed strip is not click-through even though it
  shows no content.
- B4 (4 px strip): rows show 2672 content pixels (3 magenta rows) + 928 shadow pixels; takes
  input; paints. **One flake:** Chrome run 2 of 6 froze completely (`[0,0,0]` rAF and video) while
  the same visible 4 px strip was on screen in the parked screenshot; the other 5/6 Chrome runs and
  3/3 Edge and 3/3 Firefox runs painted. Flake rate 1/6 on Chrome — consistent with occasional
  Chromium occlusion/paint pauses even on a visible strip. Restore exact 6/6, taskbar/Alt+Tab
  present, writes: `SetWindowPos` only (no extra write).

### C — fully off-screen far right (control)

Visible rect `(2942,100,900,700)`, touching no monitor. Chrome/Edge **0/0**, Firefox **0/1** in
3/3 — frozen. 0 visible, no input, taskbar/Alt+Tab listed, restore exact 3/3, only `SetWindowPos`.

### D — layered window: `WS_EX_LAYERED` alpha 0 + `WS_EX_TRANSPARENT|WS_EX_NOACTIVATE|WS_EX_TOOLWINDOW`, real rect

Window stays at `(100,100,900,700)`; set ex-style bits, `SetLayeredWindowAttributes(hwnd, 0, 0,
LWA_ALPHA)` (alpha 0), `SWP_FRAMECHANGED`. Restored by setting the saved original ex-style back and
`SWP_FRAMECHANGED`.

- Painting: Chrome **114–117** rAF (video 58–59); Edge **116–117** (video 58–59); Firefox
  **119–120** (video 40–60 = baseline). 3/3 all three.
- Visible: **0 pixels, including 0 shadow** (`parking_shots/D-chrome-r1-parked.png` — only the
  green sentinel and gray control window). Input: **no** (click goes through to sentinel; page
  click 0). Taskbar / Alt+Tab: **no / no** (window leaves both while parked). Restore exact 3/3:
  outer `[92,100,916,708]`, ext `[100,100,900,700]`; ex-style `0x00200100 -> 0x082801A0` on
  Chrome/Edge and `0x00000100 -> 0x080801A0` on Firefox, unchanged over the 6 s park on all runs
  (`style_exstyle_persisted_over_6s = true`), restored to the original value exactly.
- Foreign writes: `SetWindowLongPtrW(GWL_EXSTYLE)` + `SetLayeredWindowAttributes(LWA_ALPHA=0)`.
  Note: while parked the window is not recoverable from taskbar/Alt+Tab; crash recovery must save
  and restore the original ex-style before writing, and the strategy document currently rejects
  foreign style/alpha-zero writes without such a recovery contract.

### E — `IVirtualDesktopManager::MoveWindowToDesktop` (public) to a new desktop; E2 — private winvd move (extra)

- E: a new virtual desktop was created (desktop count 4 → 5), then public COM
  `IVirtualDesktopManager::MoveWindowToDesktop` on the foreign browser HWND returned
  **`0x80070005` (`E_ACCESSDENIED`)** in 3/3 runs on all three browsers. Window stayed visible
  (626730 px visible, input taken), desktop ID unchanged; the created desktop was removed again
  (count back to 4) and restore exact was 3/3.
- E2 (extra diagnostic, private `winvd` / `IApplicationView` `MoveViewToDesktop`): move returned
  `S_OK` (hr `0x00000000`), window moved to the created desktop, then **0/0** rAF and **0/1**
  Firefox frames per 2 s — frozen; 0 visible, no input, absent from taskbar/Alt+Tab, moved back
  (`hr 0x00000000`), desktop removed (count 4), restore exact 3/3. Private Shell COM is not a
  usable/supported path and it also stops painting.

### F — on-monitor window covered by a Planor-owned topmost cover

Cover rect `[84,92,932,724]` covers the browser outer `[92,100,916,708]` plus 8 px; browser not
moved.

- F (topmost `WS_EX_TOOLWINDOW|WS_EX_NOACTIVATE` borderless cover), F2 (plain topmost borderless
  cover), F3 (plain non-topmost borderless cover raised above the browser): all keep painting
  (Chrome 114–117, Edge 114–117, Firefox 119–120 rAF per 2 s), 0 browser pixels visible, browser
  took no input, restore exact 3/3, **no foreign write at all**. But the **cover window itself is a
  fully visible opaque blue rectangle** over the browser's 932×724 area (screenshot
  `parking_shots/F4-chrome-r1-parked.png` shows the ordinary-window variant; F is a borderless
  blue block), and the click hits the cover (`cover_click_delta=1`, `page_click_delta=0` — it
  swallows input instead of passing it through). Chromium did **not** treat these borderless
  `WS_POPUP` covers as occluders; the browser kept painting.
- F4 (ordinary `WS_OVERLAPPEDWINDOW` topmost cover with caption/thickframe): browser froze
  **0/0** on all three browsers in 3/3 (Chromium recognises an ordinary overlapped window as an
  occluder), but the cover is itself a large visible window with a title bar (27000 px
  caption/border inside the watch rect; 0 magenta browser pixels) and swallows clicks. It fails
  the purpose: the screen area is still occupied by an opaque visible window, and the page is
  frozen.
- **Conclusion: F refuted as a parking method.** A borderless cover leaves the browser painting
  only by being ignored by Chromium, while hiding the screen area behind a visible Planor block
  that eats clicks; an ordinary window cover freezes the browser and is itself visibly obvious.

### G — browser launch flags (`--disable-backgrounding-occluded-windows --disable-features=CalculateNativeWinOcclusion`)

- G1 (flags + off-screen C): Chrome **114–117** rAF (video 57–59), Edge **117 / 117** (video
  58 / 58) — painting, 3/3; 0 visible, no input, taskbar/Alt+Tab listed, restore exact 3/3, only
  `SetWindowPos` (no extra foreign write). Firefox: **not applicable** (no equivalent launch flag
  tested; skipped, N/A). Edge needed `--disable-fre --no-service-autorun --disable-sync
  --disable-features=msEdgeFirstRunExperience,msEdgeSyncPromo,msEdgeSigninPromo` added to suppress
  an Edge first-run Windows-account sync modal window that otherwise covered the page (the flag's
  `--disable-features` value is merged with `CalculateNativeWinOcclusion`).
- G2 (flags + `ShowWindow(SW_SHOWMINNOACTIVE)`): **0/0** on Chrome and Edge 3/3 — frozen.
- G0 (extra: minimize `SW_SHOWMINNOACTIVE` without flags): **0/0** Chrome/Edge/Firefox 3/3 —
  frozen; taskbar/Alt+Tab present; restore exact 3/3; write `ShowWindow`.

### H — bottom 1 px park with no region (1 px row under the taskbar)

Same geometry as A without the region. Chrome/Edge **0/0**, Firefox **0/1** in 3/3 — frozen; 0
visible (taskbar covers row), no input, taskbar/Alt+Tab listed, restore exact 3/3, only
`SetWindowPos`. Confirms A's freeze is tied to the covered strip, not the region.

### I — `DwmSetWindowAttribute(DWMWA_CLOAK)` on the foreign window

- Foreign browser window: **`0x80070005` (`E_ACCESSDENIED`)** in 3/3 on Chrome, Edge, Firefox;
  `DWMWA_CLOAKED` stayed 0; window remained visible, painting (116–120 rAF/2 s), took input;
  restore exact 3/3.
- Control (own helper control window): set returned `S_OK` (`0x00000000`), `DWMWA_CLOAKED` = 1,
  restore returned `S_OK`. So the API works on our own window and is rejected on foreign ones.

### J — `ShowWindow(SW_HIDE)` (extra)

- Chrome: **0/0** 3/3; Edge: **0/0** 3/3 — frozen; 0 visible, no input, absent from
  taskbar/Alt+Tab, restore exact 3/3, write `ShowWindow(SW_HIDE)`.
- Firefox: **119–120** rAF per 2 s (video 40–41 = baseline) in 3/3! Firefox keeps painting a
  hidden window; 0 visible, no input, absent from taskbar/Alt+Tab, restore exact 3/3. Single
  foreign write (`ShowWindow(SW_HIDE)`). Browser-specific and removes the taskbar/Alt+Tab escape
  route; the strategy warns against hide by default.

## Ranking and recommendation

Ranked by (1) keeps rAF and video painting on all tested browsers, (2) hides all browser content
and shadow, (3) click-through / does not take input, (4) exact restore, (5) invasiveness/reversibility
of foreign writes.

1. **D — layered alpha 0 + transparent/noactivate/toolwindow at the real on-monitor rect.**
   Works on Chrome, Edge and Firefox (114–120 rAF / 2 s, video at baseline), **0 visible pixels
   and 0 shadow**, click-through, absent from taskbar and Alt+Tab, restore exact 3/3 on all
   browsers, Chrome/Edge/Firefox did not reset the ex-style over 6 s, and no geometry/DPI change.
   Foreign writes: `SetWindowLongPtrW(GWL_EXSTYLE)` + `SetLayeredWindowAttributes(LWA_ALPHA=0)`.
   Risk: foreign style mutation; save the original ex-style first and persist recovery before
   writing (crash while parked leaves an invisible window without a taskbar/Alt+Tab entry). The
   current strategy document rejects foreign style/alpha-zero writes unless a committed recovery
   intent + verified inverse is implemented.
2. **A3 (preferred over A2) — 1 px at the work-area bottom edge (`y=1139`, above the taskbar) +
   existing hiding region.** Fixes the current method with a one-coordinate geometry change; works
   on all three (114–120 rAF / 2 s, video at baseline), 0 browser content pixels visible
   (a 900 px DWM shadow line remains visible), click-through, taskbar/Alt+Tab present, restore
   exact 3/3. Foreign write: `SetWindowRgn` only (same API and existing Planor region
   coordinator/marker/hash/recovery machinery as today). A2 (top edge `y=0` + region) measured
   identically; A3 keeps Planor's horizontal-bottom edge preference. Risk: the known foreign-region
   ownership race/crash-stranding risk remains, plus the faint 1 px shadow line.
3. **G1 — browser launch flags + off-screen park (Chrome and Edge only).** Painting (114–117 rAF /
   2 s), 0 visible, no input, restore exact, **no extra foreign write** (`SetWindowPos` only).
   Requires the browser to be launched with `--disable-backgrounding-occluded-windows
   --disable-features=CalculateNativeWinOcclusion` (owner-visible configuration change), changes
   background/occlusion behavior browser-wide, and has no Firefox equivalent. Lowest window
   mutation risk where flags are acceptable; strategy says not to make browser flags a production
   dependency.
4. **J (Firefox only) — `ShowWindow(SW_HIDE)`.** Firefox keeps painting (119–120 rAF / 2 s, video
   at baseline), 0 visible, click-through, absent from taskbar/Alt+Tab, restore exact; one
   `ShowWindow` write. Chrome and Edge freeze (0/0). Firefox-only; hide removes the user's
   taskbar/Alt+Tab recovery route and changes the app's visibility state; strategy warns against
   hide by default.
5. **B4 / B — exposed 1 px/4 px strip without region.** Paint (B4 Chrome flaked 1/6 frozen) but
   visible and **takes input**; B's 1 px strip shows only shadow yet still takes input. Controls
   only.
6. **F / F2 / F3 — borderless covers.** No foreign write and the browser keeps painting, but the
   cover is a large visible opaque window that swallows clicks (and does not pass clicks through).
   Not a parking method; F4 (ordinary overlapped cover) freezes the browser but is an even larger
   visible window.
7. **Fail / unavailable:** A (current bottom-edge park + region; frozen on all 3), H (frozen),
   C (far off-screen; frozen), E (public `MoveWindowToDesktop` `E_ACCESSDENIED`), E2 (private
   desktop move works but freezes 0/0), F4 (frozen), G0/G2 (minimize freezes), I (foreign
   `DWMWA_CLOAK` `E_ACCESSDENIED`).

**Recommendation.** The lead chose **A3** as the production fix (see Final decision above): change
the existing 1 px park from the monitor's bottom edge (`y=1199`, behind the taskbar) to the work-area
bottom edge (`y=1139`) — or use A2 top edge — keeping the existing hiding region and its recovery
machinery. If the 1 px DWM shadow line is not acceptable, **D** is the follow-up candidate: if
foreign style writes are allowed with a committed recovery contract (save/restore the original
ex-style), D is the only method that works on all three browsers with truly zero visible pixels (no
shadow line), no input and no taskbar/Alt+Tab entry. For Chrome/Edge only, G1 is the
lowest-mutation option if the owner accepts the launch flags.

**No-foreign-write answer.** No method both hides the browser without leaving a visible opaque
cover on the screen and keeps it painting with zero foreign writes across Chrome, Edge and
Firefox. G1 achieves it for Chrome/Edge with launch flags and `SetWindowPos` only; F has zero
browser writes but only "works" because Chromium ignores borderless covers as occluders while the
cover blocks the screen and eats clicks. Among actual writes, A3 is the smallest and most
reversible with the existing machinery (one `SetWindowRgn`, cleared by `SetWindowRgn(NULL)`,
already tracked by Planor's region tokens/markers); D needs two writes (ex-style + layered
attribute) and needs explicit crash recovery for the ex-style/toolwindow change.

## Flakiness and caveats

- Only one flake in the main matrix: **Chrome B4 run 2 of 6 froze** (0/0) with the 4 px strip
  visible; the other 5/6 B4 Chrome runs painted. No other method/browser showed a run with
  min rAF < 60 where painting was expected. All A/C/E2/F4/G0/G2/H runs were consistently frozen
  (Firefox reports 0–1 stray frame per 2 s in those states).
- The current method A was measured standalone (no Planor daemon/preview running). Planor's real
  daemon was stopped for the measurements and restarted afterwards. The existing
  `browser_keeps_painting_while_parked` test was not run in this work; A is measured with the
  exact geometry Planor's `physical_park_rect` uses (bottom monitor edge `y=1199`, 1 px overlap,
  region cutting monitors from the outer rect). Confirm with the daemon before changing policy.
- 100 % DPI was not tested (see Environment); all rows are 125 %.
- Firefox video callback rate varies between about 20 and 30 fps (40–60 callbacks per 2 s) in both
  baseline and parked runs; rAF was a stable 120 per 2 s whenever Firefox painted.
- Screenshots are GDI `BitBlt` captures of the composed screen. DWM shadow pixels were separated
  from content pixels by colour (darkened green sentinel); a faint shadow line is genuinely drawn
  by DWM at the edge of A2/A3/B parks even though no window content is drawn there.
- Edge requires first-run suppression flags in a fresh profile; without them Edge opens an owned
  "We are now syncing your browsing data across all your devices" modal window that covered the
  probe page and polluted the first Edge trial (visibility/input) before the flags were added.
  Final Edge data use `--disable-fre --no-service-autorun --disable-sync` plus
  `--disable-features=msEdgeFirstRunExperience,msEdgeSyncPromo,msEdgeSigninPromo` (merged with
  `CalculateNativeWinOcclusion` for G1/G2).
- The probe does not touch non-disposable browsers: every run refuses to start if a visible window
  of the target browser exe exists or any `planor.exe` is running, launches a throwaway profile,
  verifies process identity (exe + unique profile path on the command line) before closing or
  killing, and leaves no browser process behind. (Some throwaway profile directories stayed on
  disk when a verified child vanished between identity check and `taskkill`; they were removed
  after the matrix.)

## Raw numbers

Each cell: `r<repeat>: [3 × 2 s samples]`; `visible` = `content/shadow/magenta` pixels per repeat.
`Input` = `Y` if the browser took the click; `Taskbar / Alt+Tab` = `Y/N` per repeat; `Restore` =
`Y/N` exact-match per repeat. All screenshots are in the temporary run directory
`C:\Users\rmand\AppData\Local\Temp\planor-exp\shots_full` (not committed); representative crops
are in `docs/parking_shots/`.

| Browser | Method | Repeats | rAF samples parked per repeat (3 × 2 s) | Video samples parked per repeat | Baseline on-screen median rAF / video | Post-restore min rAF / video | Visible px (content / shadow / magenta) | Input took? | Taskbar / Alt+Tab | Restore exact |
|---|---|---:|---|---|---|---|---|---|---|---|
| chrome | A | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 117 / 58 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | A2 | 3 | r1: [128,114,127]<br>r2: [128,117,117]<br>r3: [117,117,130] | r1: [65,57,64]<br>r2: [64,58,59]<br>r3: [59,59,64] | 130 / 64 | 116 / 58 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| chrome | A3 | 3 | r1: [117,129,117]<br>r2: [127,114,127]<br>r3: [116,130,117] | r1: [59,64,59]<br>r2: [64,57,63]<br>r3: [58,65,58] | 128 / 64 | 115 / 57 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| chrome | B | 3 | r1: [130,117,117]<br>r2: [113,127,115]<br>r3: [129,115,115] | r1: [65,58,59]<br>r2: [57,64,57]<br>r3: [65,58,58] | 127 / 63 | 116 / 58 | 0/900/0, 0/900/0, 0/900/0 | YYY | YYY / YYY | YYY |
| chrome | B4 | 6 | r1: [126,115,127]<br>r2: [0,0,0]<br>r3: [127,116,117]<br>r4: [128,113,115]<br>r5: [125,116,116]<br>r6: [111,125,115] | r1: [63,57,64]<br>r2: [0,0,0]<br>r3: [64,58,58]<br>r4: [65,57,57]<br>r5: [63,58,58]<br>r6: [56,62,58] | 128 / 64 | 115 / 57 | 2672/928/2662, 2672/928/2662, 2672/928/2662, 2672/928/2662, 2672/928/2662, 2672/928/2662 | YYYYYY | YYYYYY / YYYYYY | YYYYYY |
| chrome | C | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 130 / 64 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | D | 3 | r1: [115,125,114]<br>r2: [128,117,117]<br>r3: [129,117,117] | r1: [58,62,58]<br>r2: [64,59,59]<br>r3: [65,58,59] | 129 / 63 | 115 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| chrome | E | 3 | r1: [128,114,126]<br>r2: [129,116,114]<br>r3: [117,130,117] | r1: [64,57,64]<br>r2: [65,58,58]<br>r3: [59,65,59] | 129 / 64 | 113 / 57 | 626730/3270/582132, 626730/3270/582207, 626730/3270/582207 | YYY | YYY / YYY | YYY |
| chrome | E2 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 129 / 63 | 125 / 61 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| chrome | F | 3 | r1: [127,115,127]<br>r2: [117,117,130]<br>r3: [117,130,117] | r1: [64,57,64]<br>r2: [59,58,65]<br>r3: [59,65,59] | 129 / 64 | 115 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | F2 | 3 | r1: [116,116,129]<br>r2: [115,114,127]<br>r3: [115,129,116] | r1: [58,58,64]<br>r2: [58,57,64]<br>r3: [58,64,58] | 130 / 64 | 114 / 58 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | F3 | 3 | r1: [116,130,117]<br>r2: [116,130,116]<br>r3: [117,129,116] | r1: [57,65,59]<br>r2: [58,65,58]<br>r3: [58,65,58] | 129 / 64 | 116 / 58 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | F4 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 129 / 63 | 114 / 57 | 27000/0/0, 27000/0/0, 27000/0/0 | NNN | YYY / YYY | YYY |
| chrome | G0 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 129 / 64 | 126 / 63 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | G1 | 3 | r1: [130,114,117]<br>r2: [115,129,117]<br>r3: [117,128,117] | r1: [65,57,58]<br>r2: [57,65,59]<br>r3: [58,64,59] | 129 / 64 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | G2 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 116 / 57 | 126 / 64 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | H | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 129 / 64 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| chrome | I | 3 | r1: [117,128,117]<br>r2: [116,128,117]<br>r3: [127,116,116] | r1: [59,64,59]<br>r2: [57,65,58]<br>r3: [64,59,58] | 128 / 63 | 115 / 58 | 626730/3270/582207, 626730/3270/582207, 626730/3270/582207 | YYY | YYY / YYY | YYY |
| chrome | J | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 129 / 64 | 113 / 56 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| edge | A | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 117 / 58 | 115 / 56 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | A2 | 3 | r1: [130,117,117]<br>r2: [129,117,117]<br>r3: [117,117,117] | r1: [65,58,59]<br>r2: [65,59,58]<br>r3: [59,59,58] | 118 / 58 | 115 / 57 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| edge | A3 | 3 | r1: [117,117,130]<br>r2: [127,117,117]<br>r3: [117,130,117] | r1: [58,59,65]<br>r2: [63,59,58]<br>r3: [58,66,58] | 128 / 64 | 117 / 59 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| edge | B | 3 | r1: [117,117,116]<br>r2: [130,117,117]<br>r3: [128,117,117] | r1: [59,58,58]<br>r2: [65,59,58]<br>r3: [64,59,58] | 129 / 64 | 114 / 56 | 0/900/0, 0/900/0, 0/900/0 | YYY | YYY / YYY | YYY |
| edge | B4 | 3 | r1: [114,116,116]<br>r2: [115,129,117]<br>r3: [116,128,116] | r1: [58,58,58]<br>r2: [58,65,59]<br>r3: [59,64,58] | 117 / 58 | 116 / 58 | 2672/928/2662, 2672/928/2662, 2672/928/2662 | YYY | YYY / YYY | YYY |
| edge | C | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 117 / 59 | 113 / 56 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | D | 3 | r1: [117,130,117]<br>r2: [117,117,116]<br>r3: [117,117,130] | r1: [59,65,58]<br>r2: [58,59,58]<br>r3: [59,58,65] | 117 / 58 | 116 / 58 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| edge | E | 3 | r1: [129,114,115]<br>r2: [116,115,116]<br>r3: [117,129,116] | r1: [65,57,58]<br>r2: [58,58,59]<br>r3: [59,64,58] | 130 / 64 | 115 / 58 | 626730/3270/582132, 626730/3270/582207, 626730/3270/582132 | YYY | YYY / YYY | YYY |
| edge | E2 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 128 / 63 | 115 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| edge | F | 3 | r1: [117,117,130]<br>r2: [117,117,130]<br>r3: [127,114,116] | r1: [59,58,66]<br>r2: [59,59,65]<br>r3: [64,57,58] | 116 / 58 | 116 / 58 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | F2 | 3 | r1: [118,129,116]<br>r2: [116,117,130]<br>r3: [117,117,117] | r1: [59,65,58]<br>r2: [58,59,65]<br>r3: [59,59,58] | 117 / 58 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | F3 | 3 | r1: [117,130,117]<br>r2: [117,129,117]<br>r3: [129,117,116] | r1: [59,65,59]<br>r2: [58,65,59]<br>r3: [65,59,58] | 117 / 58 | 116 / 58 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | F4 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 117 / 57 | 116 / 58 | 27000/0/0, 27000/0/0, 27000/0/0 | NNN | YYY / YYY | YYY |
| edge | G0 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 116 / 57 | 126 / 63 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | G1 | 3 | r1: [117,117,117]<br>r2: [117,117,129]<br>r3: [117,117,117] | r1: [59,58,58]<br>r2: [59,58,65]<br>r3: [58,59,58] | 116 / 58 | 115 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | G2 | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 116 / 58 | 117 / 59 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | H | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 117 / 58 | 114 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| edge | I | 3 | r1: [115,127,115]<br>r2: [126,115,114]<br>r3: [115,115,127] | r1: [58,63,58]<br>r2: [64,58,55]<br>r3: [59,58,63] | 117 / 59 | 115 / 58 | 626730/3270/582207, 626730/3270/582132, 626730/3270/582132 | YYY | YYY / YYY | YYY |
| edge | J | 3 | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | r1: [0,0,0]<br>r2: [0,0,0]<br>r3: [0,0,0] | 116 / 58 | 115 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| firefox | A | 3 | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | 120 / 60 | 120 / 57 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | A2 | 3 | r1: [120,120,119]<br>r2: [120,120,120]<br>r3: [120,120,120] | r1: [60,60,59]<br>r2: [59,58,56]<br>r3: [60,60,60] | 120 / 60 | 119 / 55 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| firefox | A3 | 3 | r1: [120,120,120]<br>r2: [120,120,120]<br>r3: [120,120,120] | r1: [60,60,59]<br>r2: [60,60,60]<br>r3: [40,41,41] | 119 / 60 | 120 / 41 | 0/900/0, 0/900/0, 0/900/0 | NNN | YYY / YYY | YYY |
| firefox | B | 3 | r1: [120,120,120]<br>r2: [120,120,119]<br>r3: [120,120,119] | r1: [40,41,40]<br>r2: [60,59,60]<br>r3: [60,59,60] | 120 / 59 | 119 / 41 | 0/900/0, 0/900/0, 0/900/0 | YYY | YYY / YYY | YYY |
| firefox | B4 | 3 | r1: [120,120,120]<br>r2: [119,120,120]<br>r3: [120,120,119] | r1: [60,60,59]<br>r2: [40,40,41]<br>r3: [41,40,41] | 120 / 41 | 120 / 40 | 2672/928/2662, 2672/928/2662, 2672/928/2662 | YYY | YYY / YYY | YYY |
| firefox | C | 3 | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | 120 / 41 | 120 / 41 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | D | 3 | r1: [120,120,120]<br>r2: [120,119,120]<br>r3: [119,120,120] | r1: [41,41,40]<br>r2: [60,59,60]<br>r3: [60,60,60] | 119 / 59 | 120 / 41 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| firefox | E | 3 | r1: [119,120,120]<br>r2: [120,120,119]<br>r3: [120,119,120] | r1: [60,60,60]<br>r2: [40,41,41]<br>r3: [41,40,40] | 120 / 41 | 119 / 40 | 626734/3266/534538, 626734/3266/534538, 626734/3266/534613 | YYY | YYY / YYY | YYY |
| firefox | E2 | 3 | r1: [1,0,1]<br>r2: [1,1,0]<br>r3: [1,1,0] | r1: [1,0,1]<br>r2: [1,1,0]<br>r3: [1,1,0] | 120 / 59 | 119 / 40 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |
| firefox | F | 3 | r1: [120,120,120]<br>r2: [120,120,120]<br>r3: [119,120,120] | r1: [41,41,40]<br>r2: [60,60,59]<br>r3: [40,41,40] | 120 / 41 | 119 / 40 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | F2 | 3 | r1: [120,119,120]<br>r2: [120,119,120]<br>r3: [120,120,120] | r1: [60,59,59]<br>r2: [57,55,58]<br>r3: [60,60,60] | 119 / 59 | 119 / 53 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | F3 | 3 | r1: [120,120,120]<br>r2: [120,119,120]<br>r3: [120,120,119] | r1: [55,53,56]<br>r2: [41,40,40]<br>r3: [40,41,40] | 120 / 41 | 120 / 41 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | F4 | 3 | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [0,0,0] | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [0,0,0] | 120 / 60 | 119 / 41 | 27000/0/0, 27000/0/0, 27000/0/0 | NNN | YYY / YYY | YYY |
| firefox | G0 | 3 | r1: [0,0,0]<br>r2: [1,0,1]<br>r3: [1,0,1] | r1: [0,0,0]<br>r2: [1,0,1]<br>r3: [1,0,1] | 120 / 60 | 120 / 59 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | H | 3 | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | r1: [1,0,1]<br>r2: [1,0,1]<br>r3: [1,0,1] | 119 / 40 | 119 / 40 | 0/0/0, 0/0/0, 0/0/0 | NNN | YYY / YYY | YYY |
| firefox | I | 3 | r1: [119,120,120]<br>r2: [120,120,119]<br>r3: [120,120,120] | r1: [40,40,41]<br>r2: [41,41,40]<br>r3: [60,59,60] | 120 / 40 | 120 / 40 | 626734/3266/534613, 626734/3266/534688, 626734/3266/534688 | YYY | YYY / YYY | YYY |
| firefox | J | 3 | r1: [119,120,120]<br>r2: [120,120,120]<br>r3: [120,120,120] | r1: [41,40,41]<br>r2: [60,60,60]<br>r3: [40,41,40] | 120 / 41 | 120 / 40 | 0/0/0, 0/0/0, 0/0/0 | NNN | NNN / NNN | YYY |

## Representative screenshots

- Current A (bottom monitor edge, 1 px hidden behind taskbar; Chrome): `parking_shots/A-chrome-r1-parked.png`
- A2 top edge + region (faint 900 px DWM shadow line visible at top): `parking_shots/A2-chrome-r1-parked.png`, crop `parking_shots/A2-top-edge-crop.png`
- A3 work-area bottom edge + region (shadow line at y=1139 just above taskbar): `parking_shots/A3-chrome-r1-parked.png`, crop `parking_shots/A3-bottom-edge-crop.png`
- B4 4 px visible strip (3 magenta content rows): `parking_shots/B4-chrome-r1-parked.png`, crop `parking_shots/B4-top-4px-crop.png`
- D layered alpha 0 (completely invisible; only sentinel + control): `parking_shots/D-chrome-r1-parked.png`
- F4 ordinary overlapped cover (browser frozen, giant visible cover window with title bar): `parking_shots/F4-chrome-r1-parked.png`

## Exact commands

Working directory: `C:\Users\rmand\.pi-pocket\worktrees\deepseek-measure-which-parking-methods-k-aedf2c`.

Build the standalone probe (own workspace, cached deps):

```bash
cd tools/parking-probe
cargo build --offline
```

Check the virtual-desktop API and current desktop count (4 before, 5 during, 4 after):

```bash
./target/debug/parking-probe.exe vdcheck
```

Single run (browser, method, repeat; writes one JSON object to stdout, screenshots to `--out`):

```bash
./target/debug/parking-probe.exe --browser chrome --method D --repeat 1 \
  --out C:/Users/rmand/AppData/Local/Temp/planor-exp/shots
```

Full matrix (sequential; each run launches and kills its own throwaway browser):

```bash
BASE=/c/Users/rmand/AppData/Local/Temp/planor-exp
mkdir -p $BASE/shots_full
for b in chrome edge firefox; do
  for m in A A2 B B4 C D E E2 F F2 F3 F4 G0 G1 G2 H I J; do
    if [ "$b" = firefox ] && { [ "$m" = G1 ] || [ "$m" = G2 ]; }; then continue; fi
    for r in 1 2 3; do
      ./target/debug/parking-probe.exe --browser $b --method $m --repeat $r \
        --out $BASE/shots_full >> $BASE/results.jsonl 2>> $BASE/errors.log
    done
  done
done
```

Extras after the matrix (work-area bottom edge A3 on all three browsers, and three more B4 Chrome
repeats):

```bash
for b in chrome edge firefox; do
  for r in 1 2 3; do
    ./target/debug/parking-probe.exe --browser $b --method A3 --repeat $r \
      --out $BASE/shots_full >> $BASE/extra.jsonl 2>> $BASE/errors.log
  done
done
for r in 4 5 6; do
  ./target/debug/parking-probe.exe --browser chrome --method B4 --repeat $r \
    --out $BASE/shots_full >> $BASE/extra.jsonl 2>> $BASE/errors.log
done
```

Main daemon handling (only when no non-disposable Chrome/Edge/Firefox window is visible;
restarted after the measurements):

```powershell
C:\Users\rmand\Projects\PlanorV2\target\release\planor.exe stop
# ... measurements ...
C:\Users\rmand\Projects\PlanorV2\target\release\planor.exe start
```

System facts recorded before the measurements (main repo):

```powershell
C:\Users\rmand\Projects\PlanorV2\target\release\planor.exe state --json
C:\Users\rmand\Projects\PlanorV2\target\release\planor.exe db q screens
```

`node scripts/planor.mts verify` and `rebuild` were not run.
