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

## Not yet run

P3-P11. Open questions raised: whether DWM composes DISPLAY2/3 on the primary's clock (gaps only appear there), and
the 32-pixel extra mismatch on 76 frames (cursor or another window; to be identified in P3/P10).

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
