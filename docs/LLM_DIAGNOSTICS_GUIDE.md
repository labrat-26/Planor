# Planor Diagnostics, Testing, Scripting & Portable SQLite Tracing (LLM Playbook)

This guide is the canonical reference for all LLMs and developers working on Planor.

- **App language**: **Rust** (`src/`, `tools/planor-rec/`).
- **Scripting language**: **Node.js native TypeScript (`.mts`)** executed directly by Node without compilation or `node_modules` (`node scripts/planor.mts <cmd>`). All legacy PowerShell `.ps1` scripts have been retired and `.git/hooks/pre-commit` blocks adding new `.ps1` files.
- **Persistence**: **One portable SQLite file (`planor.db`)** holds all runtime state — settings (with default/min/max bounds), window rules, crash recovery, OS backups, sessions (admin elevation, OS build, CPU cores, monitors, theme), full screen topology (`screens`), observed windows (`windows_seen` with exe path, admin/UIPI, DPI, styles, min/max bounds), panics/errors (`exceptions`), traces, profiler spans, marks, OS/GPU counters, frame telemetry, overlay render frames, embedded DXGI video frames, Win+W notes, 2-minute continuous-trace incidents, recorded gestures, and verification findings.

Full schema DDL: [`docs/DB_SCHEMA.sql`](DB_SCHEMA.sql) (26 tables, 36 indexes, 4 views, schema_version 3).

Every Win+W note and incident records the running build: `app_version` (crate version), `build_commit` (short git commit embedded by `build.rs`, `-dirty` when tracked files had changes, `unknown` without git) and `exe_path` (installed vs dev executable). Existing rows are backfilled from `sessions` where known when an older database is opened; older exports import and migrate on reopen.

---

## 1. The 4 Daily Commands

| Goal | Command |
| --- | --- |
| **Rebuild & restart daemon** | `node scripts/planor.mts rebuild` |
| **Run tests** (unit / fast / changed / single live) | `node scripts/planor.mts verify --tier unit --parallel` |
| **One-shot health & portable DB triage** | `node scripts/planor.mts doctor [--db path/to/planor.db]` |
| **AI work journal** | `node scripts/planor.mts journal show` / `journal log ...` |

---

## 2. Where `planor.db` Lives

`src/db.rs::resolve_db_path()` resolves the database in this order:

1. `PLANOR_DB_PATH` environment variable (tests / offline overrides).
2. Isolated test instance (`PLANOR_INSTANCE` set): `%LOCALAPPDATA%\planor\planor.db` inside the test temp dir.
3. Installed executable (`%LOCALAPPDATA%\Planor\planor.exe`): `%LOCALAPPDATA%\Planor\planor.db`.
4. Portable / dev binary (any other folder, e.g. `target\release\planor.exe`): `<exe_dir>\planor.db`.

If `planor.db` is absent on startup, Planor automatically creates it, executes `docs/DB_SCHEMA.sql`, and seeds all default settings (including `default_value`, `min_value`, `max_value`) and default `window_rules` (`Taskmgr.exe -> ignore`).

---

## 3. Premade Agent Queries (Zero Boilerplate SQL)

Run any preset via **Node TypeScript** (`node scripts/planor.mts q <preset>`) or **Rust CLI** (`target\release\planor.exe db q <preset>`). Both accept `--db <path>`, `--limit <N>`, and `--incident <id>` and work offline on **any** exported `planor.db`.

| Preset | What It Returns |
| --- | --- |
| `list` | Catalog of all built-in diagnostic presets |
| `health` | Same as `doctor`: integrity, size, daemon status, latest session, screens, elevated apps, crashes, stalls, recent flags/notes with build version, counter peaks, worst spans |
| `screens` | Full display topology: resolution, work area, DPI/scale%, refresh Hz, orientation (`landscape`/`portrait`), primary flag, taskbar edge & thickness px, park edge |
| `apps` | Observed windows (`windows_seen`): `hwnd`, `pid`, `process_name`, full `exe_path`, `is_elevated` (admin), DPI, styles, min/max size bounds, rule |
| `elevated` | Elevated/Administrator windows only (instant UIPI triage) |
| `crashes` | Panics, Win32/D3D/DXGI errors, and UIPI denials from `exceptions` (with location & backtrace head) |
| `stalls` | Watchdog `STALL`, `SLOW`, `JANK`, and `INVARIANT` marks |
| `spans` | Min / avg / max profiler span latencies (`v_span_stats`) |
| `counters` | Min / avg / max CPU %, RAM, GDI/USER/handles, VRAM, DWM compose FPS (`v_counter_stats`) |
| `notes` | Win+W notes and incidents with 2-minute evidence counts (`v_incident_summary`), the creating build (`app_version`, `build_commit`), the stall thread/span, and for an `interrupted` incident `interrupted_by`: how the session ended and how long after the trigger (a `planor stop` right after a stall is a clean exit, not a lost incident) |
| `incident` | Relative-ms trace & mark timeline around `--incident <id>`, including the incident's `app_version` and `build_commit` |
| `latency` | Worst render-flush to screen-present latencies (`v_frame_latency`) |
| `settings` | Non-default settings (value vs default/min/max) and active `window_rules` |
| `timeline` | Unified chronological timeline of exceptions, marks, and notes |
| `sessions` | Recent daemon sessions (pid, version, installed, elevated, OS build, monitors, exit reason, obs written/dropped) |

### Examples

```bash
# Instant triage of active or exported DB
node scripts/planor.mts doctor --db path/to/planor.db
node scripts/planor.mts digest --db path/to/planor.db

# Check monitor setup, elevated apps, crashes, and worst spans
node scripts/planor.mts q screens
node scripts/planor.mts q elevated
node scripts/planor.mts q crashes
node scripts/planor.mts q spans --limit 15

# Inspect Win+W note incident #1 and extract screenshot + decoded video frames
node scripts/planor.mts q incident --incident 1 --limit 80
target\release\planor.exe db dump-incident 1 --out build\inc-1 --frames

# Custom read-only SQL when presets are not enough
node scripts/planor.mts sql "SELECT hwnd, process_name, exe_path, is_elevated, min_w, min_h FROM windows_seen"
```

---

## 4. Controlling Diagnostic Tools, Continuous Traces & Export/Import

Toggle every debugging tool live from **Tray Icon → Diagnostics**, **Settings → Diagnostics**, or CLI:

```bash
target\release\planor.exe db set-diag enabled true                  # master kill-switch
target\release\planor.exe db set-diag continuous_traces true       # rolling 1m pre + 1m post Win+W retention
target\release\planor.exe db set-diag video_recorder_enabled true  # embedded DXGI frame recorder
target\release\planor.exe db set-diag traces_enabled true          # diag traces & logs
target\release\planor.exe db set-diag spans_enabled true           # profiler spans, counters & frame telemetry
target\release\planor.exe db set-diag render_frames_enabled true   # overlay render frame geometry
target\release\planor.exe db set-diag watchdog_enabled true        # freeze stall detector
target\release\planor.exe db set-diag win_w_enabled true           # Win+W diagnostic note shortcut

# Safe online export (SQLite VACUUM INTO) and validated import (replaces DB + hot-reloads daemon)
target\release\planor.exe db export C:\temp\planor-share.db
target\release\planor.exe db import C:\temp\planor-share.db
target\release\planor.exe db prune
```

### How Continuous Traces (1m Pre + 1m Post Win+W) Work

- When `diagnostics.continuous_traces = true`, traces, spans, marks, counters, render frames, and embedded DXGI video frames write continuously to SQLite in WAL mode with `pinned = 0`.
- The logs rotate: every 5 seconds the writer deletes `pinned = 0` rows older than the retention floor, which is always at least the last 10 minutes (in continuous mode at least `pre_window_sec + 5s`). While `planor.db` is over `max_db_mb` (default 2048 = 2 GB) the oldest unpinned rows older than that 10-minute floor are rotated out, biggest evidence first (embedded video frames, render frames, traces, spans, telemetry, counters, marks). The floor always wins: the last 10 minutes are never rotated out, and `pinned = 1` evidence (Win+W notes, watchdog STALL and auto-flagger flag incidents) is kept until its notes are removed.
- Pressing **Win+W** (or a watchdog **STALL**) at QPC `T` inserts an `incidents` row spanning `[T - 60s, T + 60s]` with desktop `screenshot_png`, `state_json`, `perf_json`, and a linked `notes` row, immediately sets `pinned = 1` on `[T - 60s, T]` (+ referenced video keyframes), and keeps pinning incoming rows until `T + 60s`.

---

## 5. Unified Scripting Architecture (`scripts/`)

Every script in `scripts/` is native Node.js TypeScript (`.mts`) — zero compile step, zero `npm`, zero PowerShell:

| File | Role |
| --- | --- |
| `scripts/planor.mts` | Single CLI entry point (`rebuild`, `verify`, `compare`, `doctor`, `q`, `sql`, `digest`, `journal`, `notes`, `clean`, `hooks`) |
| `scripts/lib/db.mts` | Read-only `node:sqlite` query engine (`doctor`, 15 premade `q` presets, `sql`, DB digest) |
| `scripts/lib/verify.mts` | Daemon rebuild/restart, tiered parallel test runner, run comparison, session cleanup |
| `scripts/lib/workflow.mts` | AI work journal, SQLite note-schema/no-JSON check, compact digests, pre-commit hook installer |
| `scripts/scan-frames.mts` | Frame anomaly scanner for recorded video captures |
| `scripts/lib/frames.mts` | `planor.mts frames --rec <dir>`: every frame of a `planor-rec record` run as a PNG named after the marker (action) it belongs to, for going through by eye |
| `scripts/test-map.json` | File-to-test map consumed by `node scripts/planor.mts verify --changed` |

---

## 6. Mandatory Rules for Future Agents

1. Never add `.ps1`, `.bat`, `.cmd`, `.py`, or `node_modules` scripts — extend `scripts/planor.mts` / `scripts/lib/*.mts`.
2. Never add new loose runtime files (`.toml`, `.json`, `.log`, bundle directories) — add tables/columns to `docs/DB_SCHEMA.sql` and `src/db.rs`.
3. Never dump raw logs into context — start with `doctor`, `digest --db`, or `q <preset>`.
4. Always run `node scripts/planor.mts verify --tier unit --parallel`, `cargo fmt --all -- --check`, and `node scripts/planor.mts notes check` before finishing. The last check ensures Win+W reports use SQLite and no JSON tracker exists; it does not inspect live incident content.
