# Visual verification plan: frame-exact pixels, timing, profiler, privileged apps

Status: **plan, nothing built**. Gate before any build work: the feasibility spike (section 9) on branch
`spike/visual-feasibility`, with `docs/FEASIBILITY.md` recording measured numbers and a go/no-go per probe.

## 1. Goal

Every captured frame on every monitor is compared with what Planor planned for that frame. Any difference is
flagged with the frame, the pixels, and the cause chain (input, trace, profiler spans, GPU, compositor,
stalls) on one clock. One command runs it. A run is never reported clean unless every frame was seen and
checked.

What is certified:

- **Timing:** no late, missed or repeated frame; animation steps follow the planned curve.
- **Motion:** windows are where Planor placed them on every frame, with no jumps or backward steps.
- **Pixels:** every unmasked pixel on every monitor equals the expected frame (wallpaper, windows, borders, cues).
- **Window interiors:** test windows show their exact pattern, with no tearing, shift, scaling error, stale
  paint or blank areas.
- **Privileged apps:** no Planor paint over elevated, always-on-top or UI-access windows.
- **Profiler:** frame budgets, stalls, compositor misses and leaks, linked to the frames they affect.

## 2. Scope and rules

| Rule | Why |
| --- | --- |
| Pixel-exact certification applies to **test pattern windows** only | Real-app content cannot be predicted |
| Real apps get a weaker check: content moves with its window, no tearing or flashes, no Planor colours inside privileged apps | Stated as weaker in every report |
| Expected values come from Planor's plan (trace) and the pattern formula, **never from captured frames** | Otherwise the capture would only be checked against itself |
| Any missed frame, lost profiler span or lost capture makes the run **unverified**, never pass | A frame that was not seen cannot be called clean |
| Masks are explicit and counted; every report states the certified share (e.g. "certified 99.2%: taskbar 0.7%, pointer 0.1%") | No silent gaps |
| Test windows have no rounded corners and no shadow | Removes pixels that cannot be predicted |
| Every check has an injected fault it must catch, plus a clean run that must stay clean | Proves the checker can fail |
| Wallpaper stays RGB(0,0,90) | Existing recorder rule |

### Default masks (optional)

| Area | Default | Turn on | Still checked while ignored |
| --- | --- | --- | --- |
| Mouse pointer | ignored | `--include-pointer` / `include_pointer = true` | Planor hover feedback. Normally the captured image has no pointer; when Windows draws it in software, only the pointer box (from the reported position and shape) is masked |
| Taskbar areas | ignored | `--include-taskbar` / `include_taskbar = true` | Planor border and cue colours must not appear there; trace rects must not overlap it |
| Taskbar pop-ups (thumbnails, window list), found by window class | ignored while shown | same as taskbar | Anything left after they close is flagged |
| Notifications and other pop-ups | **not** ignored | — | Run marked unverified |

## 3. Architecture

```
Test pattern windows ──► DWM ◄── Planor overlay (scene, ANIM, borders, cues, HOLES)
                          │              │
                  DXGI duplication    trace + profiler stream (QPC µs, frame_id)
                          │              │
                          ▼              ▼
               planor-rec verify: expected-frame builder + GPU compare (live)
                          │
                          ▼
         run.db (SQLite, one clock) ──► report + cause chains ──► viewer
```

- **Live verification, not video-then-analyze.** Each frame is compared on the GPU as it is captured (compute
  shader, mismatch count + bounding box read back). Only failing frames plus a short rolling window of exact
  frames go to disk. Lossless video of 3 monitors at 120 Hz (~1.15 Gpx/s) is not assumed to be feasible.
- **Portrait monitor:** compare in native orientation by rotating the expected image, not the captured frame
  (today's CPU rotation costs 20-70 ms per frame under load).
- **Expected frame:** wallpaper, each window at the last PLACE before the frame's present time, the pattern
  at the window's frame counter, and borders and cues rendered by Planor's own D2D code off-screen.
- **Missed-frame proof:** `DXGI_OUTDUPL_FRAME_INFO.AccumulatedFrames > 1` or a present-time gap means a frame
  was not seen; the run becomes unverified.

## 4. Checks

| Check | Fails when |
| --- | --- |
| Missed frame | More than 1 screen update since the last capture, or a present-time gap |
| Frame delay | Frame interval over 1.5× refresh, or a RENDER longer than one refresh |
| App smoothness | Pattern counter repeats (stutter) or skips (dropped present) |
| Frame jump | Window position differs from the last PLACE before the frame, or PLACE steps leave the ANIM curve, go backwards or skip |
| Tearing | Cells of one window show different counters in one frame |
| Frame escape | Decoded window ID or cell x,y does not match the pixel's screen position (wrong monitor, stale copy, ghost) |
| Unexpected pixel | Any unmasked pixel differs from the expected frame |
| Interior perfect | Any pixel inside a test window differs from its pattern |
| Plan vs. result | Windows, z-order, borders or cues differ from Planor's scene |
| Privileged overlap | See section 7 |
| Latency chain | input → SCENE → first PLACE → first correct frame over budget at any step |
| Profiler gates | See section 6 |
| Scaled previews (peeks) | Decoded cell by cell: right order, current counter, no tearing (not pixel-exact; stated) |

## 5. Test pattern window

`tests/common/pattern.rs`: flip-model D3D11 window presenting once per refresh. 8×8 cells, each encoding window
ID, cell x,y and frame counter in RGB, plus a moving gradient and a counter strip (a "video" that makes any
skipped, repeated or torn frame visible). `DWMWA_WINDOW_CORNER_PREFERENCE = DONOTROUND`, no shadow. Encoder and
decoder share one formula with unit tests. Variants: normal, always-on-top, elevated (section 7).

## 6. Diagnostics and profiler in the same base

All Planor profiler data already uses QPC µs (`src/perf.rs`). Gaps to close:

1. **Lossless span streaming.** Today spans sit in a 16,384 queue and a 32,768 ring that overwrite silently.
   During a run a writer thread drains them to the run file; overflow is counted. Any loss makes the run unverified.
2. **frame_id linkage.** Each render increments `frame_id`; `render.*`, `gpu.draw`, `render.dwm_flush` and the
   trace's RENDER/HOLES lines carry it. The verifier joins it to the captured frame via the DWM present count.
3. **Compositor per frame.** `DwmGetCompositionTimingInfo` every render frame instead of 250 ms totals.
4. **Counters at 50 ms during runs** (CPU, working set, private MB, GDI/USER, handles, GPU engine %, VRAM).
5. **Profiler self-cost** measured; over 2% of render.scene p99 marks timing verdicts as affected.
6. **Win+W bundles** during a run add a mark row linking the bundle.

`run.db` tables: `frames`, `verdicts`, `spans`, `threads`, `counters`, `gpu`, `compositor_frames`, `trace`,
`events`, `stalls`, `markers`, `holes`, `windows`, `findings`, `budgets`. Raw CSV/JSONL stay as inputs.

Profiler gates:

| Gate | Fails when |
| --- | --- |
| Span completeness | lost spans > 0 (run unverified) |
| Frame budget | render.scene or gpu.draw over one refresh on any frame |
| Input latency | gesture.to_place > 16 ms, hook > 5 ms |
| Compositor | any late, dropped or missed DWM frame while Planor animates |
| Stall | any STALL |
| Leak | handles, GDI/USER or private memory grow after warm-up |
| Self-cost | over 2% of render.scene p99 (timing marked affected) |

Each failing frame gets a cause chain: the input that started it, every span with its frame_id, trace lines,
GPU time, compositor row, counters and stalls.

## 7. Borders over privileged apps

Today Planor cuts holes for unmanaged windows (`src/daemon.rs:1877`). Known weak spots:

- During touchpad scroll or inertia holes refresh only every 150 ms (`src/daemon.rs:1886`): up to ~18 frames at
  120 Hz of paint over a window that moved, opened or rose.
- A non-elevated Planor cannot inspect elevated processes (`src/win32.rs:735`) and infers.

Detection:

| Check | Fails when | Exactness |
| --- | --- | --- |
| Plan coverage | A privileged window's visible area is not fully covered by the frame's HOLES | exact |
| Hole freshness | A hole older than 1 refresh while the privileged window moved, opened or rose | exact |
| Test privileged window pixels | Any pixel differs from its pattern | exact |
| Real elevated app pixels | Planor border, cue or blended overlay pixels inside its visible area, thin lines included | colour-based |
| Secure desktop (UAC) | Capture lost: reported unverified | — |

Needs: the recorder runs elevated and records per window `elevated` (or unknown), always-on-top, UI-access and
z-order changes as they happen; Planor logs `HOLES frame_id=N` with each rect and its age; an elevated pattern
window launched without a prompt through a pre-registered highest-privilege scheduled task. Scenarios: open,
move and focus the elevated window during scroll, drag, group roll and border animation; always-on-top over a
tile; Task Manager over a peek; elevated window on the portrait monitor.

## 8. Phases

| # | Phase | Gate |
| --- | --- | --- |
| 0 | Settle `drag_to_other_landscape_monitor` findings (lag 81/50/68 ms with 0 ms animation, 2 stray_paint, 1 flicker): real bug or analyzer false positive, fix | Clean recorded run 5/5 |
| 1 | Test pattern window + decoder | Still capture decodes exactly |
| 2 | Planor trace on QPC: ANIM, PLACE per move, RENDER, Z-ORDER, CUE, HOLES, frame_id | Key press vs. trace line within 1 ms |
| 3 | Missed-frame proof in the recorder | 0 missed frames idle and animated, or the load that causes them identified |
| 4 | Live GPU verifier (`planor-rec verify`), per-frame verdicts | ~1 ms per frame per monitor |
| 5 | Expected overlay from Planor's own D2D code | Pixel match on still scenes |
| 6 | Profiler streaming, frame_id, compositor per frame, run.db | 0 lost spans, self-cost < 2% |
| 7 | Privileged-app detection | P11 passes |
| 8 | Smoothness, jump and latency checks | Fault suite green |
| 9 | Fault injection suite in the unit tier + pre-commit | Every fault caught, clean run 0 findings |
| 10 | `scripts/verify-visual.ps1` + viewer reading run.db | One command end to end |

## 9. Feasibility spike (do first)

Throwaway code on `spike/visual-feasibility`, ~2-3 days, real daemon running, machine not in use. Monitors:
1920×1200, 2560×1440, 1440×2560 (~9.6 Mpx per refresh).

| Probe | How | Pass | Fallback |
| --- | --- | --- | --- |
| P1 Missed frames | 60 s duplication at 120 Hz on 3 monitors, idle then scroll/drag loops, no encoding; read AccumulatedFrames and gaps | 0 missed on every monitor | Certify 1-2 monitors per run; report says which |
| P2 GPU compare | Compute shader vs. expected texture, read back count + bbox; portrait in native orientation; measure GPU time and Planor render.scene p99 | ≤ 1 ms per frame per monitor; render.scene p99 +< 5% | Exact every 2nd frame, cell code every frame (stated weaker) |
| P3 Exact colours | Pattern window on each monitor; HDR, Night light, auto colour management, DPI 100/125/150%; pointer over the window unmasked | 100% pixels match; interfering settings detected; pointer absent or exactly maskable | Require settings, refuse to start otherwise |
| P4 Every frame shown | Present once per refresh with counter; window frame statistics + decoded counter | Counter +1 per frame for 60 s | Lower pattern rate, or count OS-side skips separately |
| P5 Move timing | 500 timed moves of a test window; first frame showing each | Next composited frame or a fixed 1-frame window | Rule becomes "one of 2 frames" |
| P6 Border match | Off-screen render of a known scene via a test hook vs. capture | 0 mismatched pixels over 20 scenes (focused, stacked, pinned, drop target, group hover) | Structural border compare (position, colour core, ±1 px AA edge) |
| P7 Frame link | frame_id + DWM present count/timing matched to captures | 100% renders linked to one frame | Timing match within 1 refresh; chains marked "likely" |
| P8 Profiler streaming | 5 min touchpad flood + scroll loop | 0 lost spans, < 2% self-cost | Bigger queue + writer thread; else timing marked affected |
| P9 Live faults | Test-only switch: 1 px offset, stale frame, stray border on another monitor, border over taskbar, 40 ms render stall, skipped animation step | Each caught on the right frame and monitor; clean run 0 findings 5× | Fix detector before building |
| P10 Environment | Notification, cursor over a tile, Night light, HDR, foreign window, refresh change, taskbar thumbnail pop-up | Each detected and run unverified; pop-up masked, nothing left after close | Add a guard rule per miss |
| P11 Privileged apps | Elevated pattern window via scheduled task; recorder reads its flags; capture pixel-exact; hole disabled for one frame | Starts without prompt; flags read; caught on that frame | Colour-based check only (stated weaker) |

Order: day 1 P1 + P2 (decide the architecture; if both fail, rethink scope); day 1-2 P3, P4, P5, P10, P11;
day 2 P6, P7, P8 (small Planor hooks behind `PLANOR_TEST_MODE`); day 3 P9 and `docs/FEASIBILITY.md`.

## 10. Risks

- **P1/P2:** capture or compare throughput on 3 monitors at 120 Hz. Fallback reduces certified monitors per run.
- **P6:** exact off-screen reproduction of D2D anti-aliasing. Fallback is structural border comparison.
- **P11:** UIPI and secure desktop limit what can be observed; a UAC prompt is always unverified.
- Whatever falls back is stated in every report; nothing claims 100% outside what was certified.

## Status and usage (2026-12-01)

**Corrections to the assumptions above.**
- The hardware tops out at 60 Hz (DISPLAY1) and 75 Hz (DISPLAY2/3), so the 120 Hz targets do not apply. Everything was measured at 60 Hz; 75 Hz is untested.
- The mouse pointer **is** composited into the DXGI image (P3). Runs park the cursor, and the verifier masks a box around it widened for its shadow.

**Run it.**

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-visual.ps1 -Seconds 10 -Drive -Privileged   # one run
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-visual-faults.ps1 -Seconds 8 -Clean 5       # self-test
```

Each run starts an isolated test-mode Planor that tiles only the pattern windows and never touches the user's daemon. It writes to `build\visual\<stamp>\`:

- `verify.json`: the verdict (`pass` / `fail` / `unverified`), reasons, notes, the certified share and the findings
- `frames.jsonl`: one row per captured frame per monitor
- `obs.jsonl`: Planor's trace, spans, marks, counters and frame records, all on the QPC µs clock
- `run.db`: everything above in SQLite, with a `latency` view
- `evidence-*.png`: the first frames that showed a hole or unexpected pixels

**Finding kinds.**

| Fails the run | Reported only |
|---|---|
| `off_plan`, `interior_mixed`, `torn`, `content_skipped`, `content_backwards`, `unexpected_pixels`, `window_missing`, `stand_in_misplaced`, `stand_in_torn`, `stand_in_hole`, `stand_in_content_torn`, `border_mismatch`, `stray_border`, `border_on_taskbar`, `privileged_covered`, `render_stall` (> 2.5 refresh periods), `plan_late`, `proxy_overflow` | `test_window_skip`, `capture_gap_skip`, `foreign_window`, `render_stall_minor` |

A missed composition (`missed_frame`), a foreign window or Windows notification/flyout reaching the scene, HDR or Night light active, a mid-run display topology/DPI/refresh change, or a capture error makes the run `unverified`, never `pass`.

**Injected faults** (10/10 caught):
- Planor side, through `PLANOR_FAULT` (test mode only): `offset`, `proxy_offset`, `stall`, `drop_handoff`, `no_holes`, `no_park_wait`, `wrong_border`
- Verifier side, through `--inject`: `stray_border`, `taskbar_border`, `skip_step`

**Completed on `feature/visual-verify`:**
- Zero missed compositions while comparing (#125): dirty 64×64 group classification; 5/5 clean driven runs pass at 95.5% certified share.
- Pixel-exact straight-edge border verification and unfocused stray-border check, P6 (#124): `obs::FrameRecord` emits desktop border rects, clips, colours, solid stroke widths and corner radii; `wrong_border` fault caught.
- P10 environment guards: HDR (`IDXGIOutput6`), Windows Night light (CloudStore blob), mid-run display topology/DPI/refresh-rate changes, and Windows toast notifications/flyouts.
- Live scenario-test contract verifier (`planor-rec watch`), `planor-rec rundb <dir> [--obs <path>] --correlate`, `scripts/digest.ps1 -Verify <dir>`, and full #127 retirement: `Recording::start` runs `planor-rec watch` unconditionally for all 6 recorded scenario tests, `diag::trace` / Win+W / watchdog / `planor perf --bundle` write `obs.jsonl` (no `trace.log` on disk), `planor perf --from-obs <obs.jsonl>` computes reports and Chrome traces offline, and legacy `analyze.rs` / `review.rs` / `trace.rs` / `unexpected.rs` / `config.rs` / `correlate.ps1` / `planor-feas*` have been removed.

**Completed follow-ups:**
- P6 rounded corners: the fully covered core of each corner arc is certified (shader `in_solid_corner`); only the anti-aliased fringe stays masked.
- P8: `verify-visual.ps1 -Flood` replays a recorded touchpad fixture for the whole run; 300 s: 18746 frames, 0 missed, obs 53275 emitted/written, 0 dropped.
- P11: `verify-visual.ps1 -Elevated` hosts the always-on-top window in an elevated `planor-rec priv-window` process started with inline `sudo` (needs Windows sudo in Inline mode). Clean run passes; `-Inject no_holes` fails with `privileged_covered`.

**Remaining for follow-up:**
- none
