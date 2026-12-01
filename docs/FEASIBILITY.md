# Feasibility spike results

Plan: `docs/VISUAL_VERIFICATION_PLAN.md` section 9. Probe binary: `tools/planor-rec/src/bin/planor-feas.rs`
(throwaway). Raw data: `build/feas/` (not committed).

## Machine as measured (2026-11-30)

| Monitor | Native | Rotation | Refresh now | Max offered |
| --- | --- | --- | --- | --- |
| DISPLAY1 (primary) | 1920x1200 | identity | 60 Hz | 60 Hz |
| DISPLAY2 | 2560x1440 | identity | 60 Hz | 75 Hz |
| DISPLAY3 | 2560x1440 panel, shown 1440x2560 | 90° | 60 Hz | 75 Hz |

GPU: AMD Radeon 780M (integrated). **No monitor runs or offers 120 Hz**, so every number below is at 60 Hz.
The plan's 120 Hz figures are not reachable on this hardware; 75 Hz is the ceiling on two monitors.

## P1 — missed frames: PASS at 60 Hz (75 Hz not tested)

Method: one 256x256 window per monitor changes colour once per DWM frame (`DwmFlush`), so every composition
changes pixels; one capture thread per monitor, all three at once; `AcquireNextFrame` + GPU copy, no CPU readback.
Missed = `AccumulatedFrames > 1` after the first two warm-up acquisitions (they carry the backlog since
`DuplicateOutput`: 17-25 frames, expected).

| Run | DISPLAY1 | DISPLAY2 | DISPLAY3 |
| --- | --- | --- | --- |
| idle + compare, 15 s | 901 frames, 0 missed | 811, 0 missed | 814, 0 missed |
| Planor Alt+Left/Right every 300 ms + compare, 15 s (50 render.scene) | 901, 0 missed | 891, 0 missed | 890, 0 missed |

Present-time gaps over 1.5 refresh (max 37 ms) on DISPLAY2/3 are **not capture misses**: 89 of 90 coincide with
the probe window's counter advancing by 2, i.e. the GDI painter missed a composition on that monitor and DWM had
nothing new to present there. Duplication delivers no frame when nothing changed, so "no update" must be told
apart from "update not seen" by AccumulatedFrames, which stayed 1. Consequence for P4: a GDI painter is not
frame-exact; the pattern window must be a flip-model swap chain checked with its own present statistics.

## P2 — GPU compare: PASS at 60 Hz

Compute shader (16x16 groups) compares the whole captured frame with a reference texture and writes mismatch
count + bounding box; readback 4 frames later, never blocking. Timed with D3D11 timestamp queries.

| | DISPLAY1 1920x1200 | DISPLAY2 2560x1440 | DISPLAY3 2560x1440 (native) |
| --- | --- | --- | --- |
| GPU copy p50 / p99 / max (ms) | 0.27 / 0.89 / 2.93 | 0.41 / 0.95 / 1.48 | 0.41 / 0.59 / 0.65 |
| GPU compare p50 / p99 / max (ms) | 0.27 / 0.84 / 0.98 | 0.40 / 0.52 / 0.71 | 0.39 / 0.44 / 0.70 |
| CPU submit p99 (ms) | 0.62 | 0.44 | 0.66 |
| Readbacks late / missing | 0 / 0 | 0 / 0 | 0 / 0 |

Correctness smoke check: on DISPLAY2 813 of 891 frames reported exactly 65,536 mismatched pixels (the 256x256
probe square, the only thing changing) and 76 reported 65,568; 2 frames reported 0.
The rotated monitor was compared in native orientation with no CPU rotation.

Planor during the driven run: render.scene p99 39 µs (max 77 µs), daemon.layout p99 2.3 ms, 0 stalls. No
baseline without the probe was taken, so the probe's effect on Planor is **not measured** yet.

## Probe status (updated 2026-12-01)

P1–P5 were run as separate probes (below). P6–P11 were folded into the build as gates of `planor-rec verify`; their
results are in "P6–P11 as build gates" at the end of this file.

## P2 addendum — effect on Planor (9 paired runs)

Each pair: 15 s of the same Planor drive (Alt+Left/Right every 300 ms, 50 scenes) without the probe (`--baseline`),
then with the probe (3 painter windows + capture + GPU compare). Planor's own profiler, reset before each run.

| | without probe (9 runs) | with probe (9 runs) |
| --- | --- | --- |
| Animation frames per run (avg) | 581.2 | 576.8 (-0.8%) |
| Late frames, total | 1 | 2 |
| Dropped frames, total | 0 | 0 |
| Frame interval p95 (avg) | 17.84 ms | 18.78 ms (+0.94 ms) |
| Worst frame interval avg / max | 21.3 / 30.2 ms | 23.0 / 35.2 ms |
| render.scene p99 | 35-94 µs | 26-99 µs (no difference) |
| daemon.tick p99 (avg) | 2.56 ms | 2.71 ms |
| Missed capture frames | — | 0 in all 27 monitor-runs |

Verdict: **no measurable cost to Planor's own work** (render.scene, ticks); a small loss of frame regularity
(+0.9 ms at p95, under 1% fewer frames). Not separated: how much comes from the three painter windows (which
repaint every frame through DWM) versus capture + compare. The verifier will run with pattern windows anyway, so the
number to beat in the build is this one: the report records it and flags a run whose p95 shift exceeds 1.5 ms.

## P3 — exact colours: PASS (pointer is in the image)

Probe: `tools/planor-rec/src/bin/planor-feas-pattern.rs`. One 512x512 flip-model window per monitor
(`FLIP_DISCARD`, `DWMWCP_DONOTROUND`, `WS_EX_NOREDIRECTIONBITMAP`), presenting once per vblank. Every pixel is
predictable: pattern pixel = (x & 0xFF, y & 0xFF, 0x80 | id<<4 | high bits), plus an 8-px counter column. Each
captured frame is read back over the window and checked pixel by pixel against the formula.

| Run (8-10 s) | DISPLAY1 | DISPLAY2 | DISPLAY3 (portrait) |
| --- | --- | --- | --- |
| idle, cursor parked away | 482/482 frames exact | 471/471 exact | 475/475 exact |
| Planor driven (Alt+Left/Right) | 483/483 exact | 483/483 exact | 483/483 exact |

Every R and G value 0-255 and every high-bit combination appears, so colour is passed through bit-exact on all
three monitors, including the rotated one (no colour management, Night light or HDR interference at the time of
the run). Not tried: turning Night light/HDR/ACM on to prove they are detected (P10), DPI 125/150 % (P10).

**The pointer is composited into the duplicated image on this machine**: with the cursor over window 0, every
frame mismatched exactly under the cursor (bounding boxes 9-12 px wide, 19-21 px tall, following the cursor),
and `DXGI_OUTDUPL_FRAME_INFO.PointerPosition.Visible` stayed 0. So the "pointer is not in the image" assumption
in the plan is wrong here; a software/composited cursor must be masked. Masking the box `cursor - 32 .. cursor +
64` (from `GetCursorInfo` sampled after acquire) left mismatches outside it on 4 of 601 frames: the cursor sample
lags the composed image when the cursor moves. The mask must come from the frame's own pointer data or be widened
by the cursor's travel between frames; or the cursor must be hidden/parked during verification runs (default).

## P4 — every frame shown: PASS with a known window-side jitter

Counter steps between consecutive captured frames (idle and driven): +1 on 99.4-100 %. Repeats (step 0) occurred
only on DISPLAY1 (10-13 per run), never a skip larger than +1 after the warm-up. Present statistics show the cause
is on the pattern window's side: `PresentRefreshCount` steps of 0 (31-68) and 2 (28-78) per run, i.e. the test
window itself sometimes presented twice in one refresh and then skipped one. The capture saw exactly what was
presented. Consequence: the verifier compares against the counter it decodes (not an assumed one), and treats
a pattern-window repeat as the test window's fault, attributed via its present statistics, not Planor's.
One torn frame in ~1,800 (counter column top != bottom) on DISPLAY1, while the cursor crossed the column at that
moment (cursor at 763,851, mismatch 768,855): a cursor artefact, not tearing. 0 torn frames otherwise.

## P5 — move timing: PASS (deterministic)

Window 0 jumps 64 px every 10 presents (52 moves in 8 s). 48 of 52 observed (4 at the run's edges). In every one,
**the new position appears in the same captured frame as the first counter value presented after the move**
(`frames_after_counter = 0` for 48/48). Measured from `SetWindowPos` returning: 4 refresh periods for 43, 5 for 4,
10 for 1 (that is the window's own present queue depth, not DWM). Rule for the verifier: a window move is visible
from the frame that carries the window's next presented content; no "one of two frames" fallback needed.
For Planor's moves the equivalent anchor is the frame_id/present link (P7).

## P6–P11 as build gates (2026-12-01, branch `feature/visual-verify`)

All numbers come from `scripts/verify-visual-faults.ps1 -Seconds 8 -Only <fault>` (10 faults, run one at a time) and
5 consecutive `scripts/verify-visual.ps1 -Seconds 8 -Drive -Privileged` clean runs (each with the always-on-top pattern
window).

| Probe | Status | Evidence |
|---|---|---|
| P6 exact overlay | **Done (straight edges + stray check).** `obs::FrameRecord` emits every drawn border's desktop rect, work-area clip, RGB colour, DPI-scaled solid stroke width and corner radius. The shader checks every straight solid border pixel pixel-exactly (excluding corners and privileged holes), increasing certified share to **95.5%**, and flags stray Planor border colours on unfocused windows. `wrong_border` fault caught (`border_mismatch`); 0 mismatches across 5/5 clean runs. | #124, `gpu_border_exact_mismatch_and_stray` |
| P7 frame id ↔ captured frame | **Done.** Each obs `frame` record carries the frame id, flush time, DWM counters, placements, stand-ins and borders. Every captured frame is judged against the frames flushed between one refresh before and one refresh after its `LastPresentTime`. `run.db` has a `latency` view and `planor-rec rundb --correlate` joins findings to nearby spans and render frames. | `rundb::tests` |
| P8 profiler stream | **Done in part.** `obs.jsonl` holds trace, spans, marks, counters and frame records on one QPC clock, with a writer heartbeat every 5 ms. 0 dropped records in every run. The 5 min touchpad flood was not run. | obs footer |
| P9 fault injection | **Done.** **10 of 10 faults caught**: `offset`, `proxy_offset`, `stall`, `drop_handoff`, `stray_border`, `taskbar_border`, `skip_step`, `no_holes`, `no_park_wait`, `wrong_border`. **5 of 5 clean driven runs pass** with 0 Planor findings and 0 missed compositions (4,170 frames across all 3 monitors). | `final-clean-1..5` |
| P10 environment guard | **Done.** Detects foreign windows above the scene (`keep_below_patterns`, `foreign_window`), Windows notifications/flyouts (`Windows.UI.Core.CoreWindow` / `NotifyIconOverflowWindow`), HDR (`IDXGIOutput6`), Windows Night light (CloudStore blob), and mid-run monitor topology/DPI/refresh changes; masks the user's own Planor daemon overlay read-only from its state. | `p10_night_light_blob_and_display_snapshot` |
| P11 privileged windows | **Done in the non-elevated form.** An always-on-top pattern window sits under Planor's overlay; every pixel over it must be its own content. A clean run gives 0 `privileged_covered`, and the `no_holes` fault is caught. An elevated (UAC) pattern window was not tested: this session has no admin rights. | `--privileged` |

Findings in Planor raised by the verifier:

- **#121 (fixed on this branch):** at scroll end one composition showed wallpaper with only the border; the stand-ins were dropped before the landed windows were composed. The fix keeps stand-ins until the windows arrive plus 2 compositions. `drop_handoff` restores the bug and is caught every time.
- **#122:** the capture load costs Planor about one missed refresh, 2–4 times per 8 s driven run; with `--no-capture`, 0. Stalls up to 2.5 refresh periods are reported as `render_stall_minor` (non-blocking); longer ones fail the run.
- **#123 (fixed on this branch):** keyboard scroll holds t=0 until parked windows have left the screen (≤100 ms); `no_park_wait` restores the bug and is caught (`stand_in_misplaced`).
- **#129 (addressed on this branch):** scroll-start parks windows only after the first stand-in frame is flushed, and the verifier masks the user's own Planor daemon's peeks and borders read-only.

**#125 (fixed on this branch):** clean runs used to end **unverified**, because DISPLAY1 lost 1–5 compositions per
8 s while the GPU compare ran. The classifier now re-checks only the 64×64 groups that DXGI reports as dirty or
moved, plus groups whose plan changed (window or stand-in rect, cursor box, taskbar, privileged rect). Every other
group keeps its cached result. About 45 % of groups are re-checked during a driven run. Result: 0 missed
compositions, and 5/5 clean runs pass. A second cause was the z-order guard never confirming the order while a
full-screen app re-raised itself every 50 ms. The guard now confirms right after its own repair; frames the app
reaches are still re-labelled `foreign_window`.
