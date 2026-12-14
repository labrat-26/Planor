# Planor: Mandatory Rules & Agent Playbook

Planor is a Windows 11 headless scrolling tiling window manager (**Rust 2024**).
Crate root: `src/` (daemon, core layout, SQLite DB, embedded DXGI recorder, render overlay, win32, tray, settings UI), `tests/` (unit `core.rs` + live scenario tests), `tools/planor-rec/` (screen capture library & visual verifier), `scripts/` (Node.js native TypeScript `.mts` automation), `docs/` (schemas, playbooks, notes).

## Strict Two-Language & Single-DB Policy (Mandatory for All Agents)

1. **App = Rust only.** All daemon, layout, Win32, UI, recorder, and SQLite code lives in Rust (`src/`, `tools/planor-rec/`).
2. **Scripting = Node.js native TypeScript (`.mts`) only.** Node runs `.mts` directly without compiling (`node scripts/planor.mts <cmd>`).
   - **Never create `.ps1`, `.bat`, `.cmd`, `.py`, or loose shell scripts.** The pre-commit hook blocks staged `.ps1` files.
   - Add reusable tooling as subcommands under `scripts/planor.mts` / `scripts/lib/*.mts` using Node built-ins only (`node:sqlite`, `node:fs`, `node:path`, `node:child_process`) — zero `npm install`, zero `node_modules`.
3. **Persistence = Single portable SQLite database (`planor.db`) only.**
   - Store **all** runtime state, settings, rules, crash recovery, OS backups, sessions, screen topology, observed apps (`windows_seen`), panics/errors (`exceptions`), traces, profiler spans, marks, OS/GPU counters, render frames, embedded video frames, Win+W notes, 2-minute continuous-trace incidents, and recorded gestures in `planor.db` (`docs/DB_SCHEMA.sql`).
   - **Never introduce new `.toml`, `.json`, `.log`, or bundle directories on disk for runtime data.**
   - Path resolution (`src/db.rs::resolve_db_path`): `PLANOR_DB_PATH` → `%LOCALAPPDATA%\planor\planor.db` (isolated `PLANOR_INSTANCE`) → `%LOCALAPPDATA%\Planor\planor.db` (installed) → `<exe_dir>\planor.db` (portable/dev). Auto-created with defaults if missing.
4. **Always query `planor.db` with premade queries — never dump raw logs.**

## Essential Commands (Always Use `node scripts/planor.mts`)

```bash
# Build & test (owner rule: rebuilds & restarts target/release/planor.exe first; --no-restart only if asked)
node scripts/planor.mts verify --tier unit --parallel   # seconds: core, prop_core, anim, sim_tests, bin, lib, planor-rec
node scripts/planor.mts verify --tier fast              # unit + 4 quick live smoke checks
node scripts/planor.mts verify --changed --tier unit    # only tests mapped in scripts/test-map.json
node scripts/planor.mts verify --tier live --only scn_drag     # a whole file, or file::test; no --only = every live file
                                                        # tests that need the desktop alone (browsers, hotkeys; see EXCLUSIVE_LIVE_TESTS) run
                                                        # with planor.exe stopped, which is started again afterwards
node scripts/planor.mts frames --rec <planor-rec record dir>   # every frame of a recording as PNGs named after the action (marker); _dup = unchanged screen
node scripts/planor.mts rebuild                         # safe stop -> cargo build --release -> start hidden -> verify ready

# Portable SQLite tracing & premade agent queries (works via Node node:sqlite OR planor.exe db)
node scripts/planor.mts doctor [--db path/to/planor.db] # 1-shot health: integrity, daemon, screens, crashes, stalls, spans
node scripts/planor.mts q list                          # list all 15 built-in diagnostic presets
node scripts/planor.mts q health                        # same as doctor
node scripts/planor.mts q screens                       # resolution, work area, DPI/scale%, Hz, orientation, taskbar, park edge
node scripts/planor.mts q apps                          # observed windows: exe_path, is_elevated (admin), DPI, min/max bounds
node scripts/planor.mts q elevated                      # elevated/admin windows only (UIPI triage)
node scripts/planor.mts q crashes                       # panics & errors from exceptions table (with backtraces)
node scripts/planor.mts q stalls                        # watchdog STALL / SLOW / JANK / INVARIANT marks
node scripts/planor.mts q spans                         # min / avg / max profiler span latencies (v_span_stats)
node scripts/planor.mts q counters                      # min / avg / max CPU, RAM, GDI, USER, handles, VRAM, DWM FPS
node scripts/planor.mts q notes                         # Win+W notes & 2m incident evidence counts
node scripts/planor.mts q incident --incident 1         # relative-ms trace & mark timeline around incident #1
node scripts/planor.mts q latency                       # render flush-to-present latency (v_frame_latency)
node scripts/planor.mts q settings                      # non-default settings (with min/max/default) & window_rules
node scripts/planor.mts q timeline                      # unified chronological timeline (exceptions + marks + notes)
node scripts/planor.mts sql "SELECT ..." [--db <file>]  # read-only SQL query (compact JSON)
node scripts/planor.mts digest --db [path]              # <=60-line LLM summary (also --verify / --perf / --log)

# Work journal, tracked notes, cleanup & hooks
node scripts/planor.mts journal show                    # run first when resuming or picking up dirty work
node scripts/planor.mts journal log --step "..." --status working|done|blocked|handoff --agent pi --details "..." --verified "..."
node scripts/planor.mts notes check                     # verify docs/notes.json <-> docs/NOTES_OPEN.md & regression links
node scripts/planor.mts notes generate                  # regenerate docs/NOTES_OPEN.md
node scripts/planor.mts clean --keep-verify 3           # prune stale build/verify runs & temp test dirs
node scripts/planor.mts hooks install                   # install .git/hooks/pre-commit
```

The Rust binary exposes the exact same portable DB interface without Node:
`target\release\planor.exe db path | doctor | summary | q <preset> | incidents | dump-incident <id> --out <dir> [--frames] | sql "<SELECT>" | export <dest.db> | import <src.db> | prune | set-diag <key> <val>`.

## Core Rules

- **Owner rule — rebuild & restart before tests**: `node scripts/planor.mts verify` always runs `rebuild` first and aborts if the daemon does not answer `state --json`. Use `--no-restart` only when asked.
- **Journal every batch of steps**: Run `node scripts/planor.mts journal show` when starting/resuming and `journal log` before/after edits, test runs, and before stopping.
- **Test isolation**: Test daemons default to `PLANOR_TEST_MODE=1` and PID-scoped `PlanorSentinel_p<pid>` rules, with DB isolated inside the test temp dir (`PLANOR_INSTANCE`). Live tests (`--ignored --test-threads=1`) use the real desktop: do not touch mouse/keyboard while they run.
- **No weakening tests**: Never weaken or delete a test to make it pass. Change an assertion only when provably stale vs intended behaviour, and explain why.
- **Report only what you ran**: "Not verified" is valid and required. Give exact pass/fail counts.
- **Headless daemon logging**: Put debugging output behind `diag::trace` (flows into SQLite `traces`), panics into the `exceptions` table via `db::install_panic_hook`, and Win32/placement failures, D3D device loss and UIPI (access-denied) refusals via `db::record_error` (rate-limited per error; `q crashes` lists them); never add `println!` to daemon/runtime modules (enforced by pre-commit hook).
- **No LLM in visual verifier**: `tools/planor-rec` must never call an LLM. Wallpaper stays `RGB(0,0,90)`.
- **Pre-commit hook** (`node scripts/planor.mts hooks install`): enforces `cargo fmt --all -- --check`, blocks `.ps1` additions, blocks `println!` in runtime modules, runs `core`, `prop_core`, `anim`, `sim_tests`, and runs `node scripts/planor.mts notes check`.

## Diagnostics, Embedded Video Recorder & Export/Import

- **App Menu & Settings Controls**: Both **Tray Icon → Diagnostics** (`src/tray.rs`) and **Settings → Diagnostics** (`src/settings_ui.rs`) toggle every debugging tool live (`enabled`, `continuous_traces`, `video_recorder_enabled`, `traces_enabled`, `spans_enabled`, `render_frames_enabled`, `watchdog_enabled`, `win_w_enabled`) and provide **Export DB...** (online `VACUUM INTO`) and **Import DB...** (validated replace + live hot-reload).
- **Continuous Traces (1m pre + 1m post Win+W)**: Unpinned rolling rows auto-prune past `pre_window_sec + 5s` (default 65s) and `max_db_mb`. Triggering Win+W or a watchdog stall creates an `incidents` row spanning `[T - 60s, T + 60s]`, pins all pre-window rows + referenced video keyframes immediately, and keeps pinning incoming rows until `T + 60s`.
- **Embedded DXGI Video Recorder** (`src/recorder.rs`): Uses `planor_rec::capture` inside `planor.exe` (no external `planor-rec.exe` or `ffmpeg`) with `lz4_delta` / `lz4_bgra` / `png` codecs and configurable FPS & scale.

## Key References

- Full LLM playbook & SQL recipes: `docs/LLM_DIAGNOSTICS_GUIDE.md`
- Unified 26-table SQLite schema: `docs/DB_SCHEMA.sql`
- Architecture & state contracts: `docs/ARCHITECTURE.md`, `docs/STATE_SCHEMA.md`, `docs/TEST_PLAN.md`, `tests/core.rs` (`docs/scroll_states_spec.json`)
