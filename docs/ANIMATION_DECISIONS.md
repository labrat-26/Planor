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

## Open items

- How often the per-window DWM path fails for Chrome/Electron (measure in Phase C).
- Per-browser PiP detection signals.
- Whether DWM live thumbnails keep a parked window painting (re-measure).
