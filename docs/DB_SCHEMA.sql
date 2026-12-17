-- =============================================================================
-- Planor Unified SQLite Schema (schema_version = 4)
-- =============================================================================
-- Single-file SQLite database (`planor.db`) holding ALL Planor runtime state:
--   1.  Metadata & versioning             (`meta`)
--   2.  Settings & window rules           (`settings`, `window_rules`)
--   3.  Crash recovery & OS tweaks backup (`recovery_windows`, `system_backup`)
--   4.  Daemon sessions & QPC clock sync  (`sessions`)
--   5.  Traces, logs, spans, marks,
--       OS/GPU counters & frame telemetry (`traces`, `spans`, `marks`, `counters`, `frame_telemetry`)
--   6.  Overlay render frames & geometry  (`render_frames`, `render_placed`, `render_proxies`,
--                                          `render_holes`, `render_borders`)
--   7.  Embedded DXGI video recorder      (`video_monitors`, `video_frames`)
--   8.  Win+W notes & evidence windows    (`incidents`, `notes`)
--   9.  Recorded touchpad gestures        (`gesture_recordings`, `gesture_events`)
--  10.  Visual verification findings      (`verification_findings`)
--  11.  Hiding-region ownership           (`region_ownership`)
--
-- Database path resolution:
--   1. `PLANOR_DB_PATH` env var (isolated tests / overrides)
--   2. Installed (`%LOCALAPPDATA%\Planor\planor.exe`): `%LOCALAPPDATA%\Planor\planor.db`
--   3. Portable / dev build: `<exe_dir>\planor.db`
--   If the `.db` file does not exist on startup, Planor creates it, runs this
--   schema, and seeds all default `settings` and `window_rules`.
--
-- Continuous traces & Win+W evidence window:
--   - WAL mode + single dedicated DB writer thread batching inserts in transactions.
--   - When `diagnostics.continuous_traces = true`, traces/logs/spans/marks/counters/
--     render_frames/video_frames stream into SQLite with `pinned = 0`.
--   - A background pruner rotates the logs: unpinned rows older than the retention floor (at least the last
--     10 minutes, and at least `pre_window_sec + 5s` in continuous mode) are deleted, and while the database is
--     over `max_db_mb` (default 2048 = 2 GB) the oldest unpinned rows older than that floor are rotated out,
--     biggest evidence first. Nothing newer than the 10-minute floor and no `pinned = 1` row is ever deleted.
--   - Invoking Win+W at QPC `T` creates a `notes` row + an `incidents` row covering
--     `[T - pre_window_sec, T + post_window_sec]` (default `[T - 60s, T + 60s]`),
--     immediately sets `pinned = 1` on existing rows in `[T - 60s, T]`, and keeps
--     pinning incoming rows until `T + 60s` (then sets `incidents.status = 'complete'`).
--   - Overlapping Win+W windows work naturally without duplicating rows.
--
-- Schema migrations (additive & idempotent; applied by `open_or_create` before this file):
--   - v1 -> v2: `verification_findings` columns and `incidents.kind = 'flag'`.
--   - v2 -> v3: `incidents` and `notes` gain `app_version`, `build_commit` and `exe_path`
--     (the Planor build that created the row; existing rows are backfilled from `sessions`
--     where known, else stay NULL), and `v_incident_summary` is recreated with
--     `app_version` and `build_commit`.
--   - v3 -> v4: add `region_ownership` (persistent proof of every hiding region Planor installs on
--     a foreign window: window + process identity, the exact applied region rect list, window rect
--     and DPI at install, the Planor build, and the installing/installed/clearing/cleared state).
--
-- Export & Import:
--   - Export: online SQLite backup (`VACUUM INTO` / Backup API) -> clean single `.db`.
--   - Import: validates integrity & `schema_version`, pauses writer, backs up active DB,
--     replaces `planor.db` (clearing stale `-wal`/`-shm`), reopens & hot-reloads daemon.
--     Older databases (schema_version <= current) are migrated on reopen.
-- =============================================================================

-- auto_vacuum must be set before the journal mode and the first table: SQLite ignores it once the database
-- file has a header, so every database used to be created with auto_vacuum = NONE (freed pages never shrank).
PRAGMA auto_vacuum = INCREMENTAL;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;

-- -----------------------------------------------------------------------------
-- 1. Database Metadata
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Seeded keys:
--   'schema_version' -> '4'
--   'config_version' -> '1' (incremented on every settings/rules save or DB import)
--   'created_at_ms'  -> Unix epoch milliseconds
--   'app_version'    -> Cargo package version

-- -----------------------------------------------------------------------------
-- 2. Settings & Window Rules (replaces planor.toml)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS settings (
    section       TEXT NOT NULL,     -- layout | borders | animation | touchpad | mouse | diagnostics | hotkeys
    key           TEXT NOT NULL,
    value_type    TEXT NOT NULL CHECK (value_type IN ('bool', 'int', 'float', 'string')),
    value         TEXT NOT NULL,     -- canonical string form ("true", "48", "0.5", "#3B82F6")
    default_value TEXT,              -- built-in default for easy diffing & reset
    min_value     TEXT,              -- inclusive minimum (numeric settings)
    max_value     TEXT,              -- inclusive maximum (numeric settings)
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (section, key)
);

-- Seeded [diagnostics] settings (exposed in the Diagnostics section of the app menu):
--   diagnostics.enabled                (bool)   = true        -- master kill-switch for all debugging tools
--   diagnostics.traces_enabled         (bool)   = true        -- trace & log lines (`traces`)
--   diagnostics.spans_enabled          (bool)   = true        -- profiler spans, counters & frame telemetry
--   diagnostics.render_frames_enabled  (bool)   = false       -- overlay render frames & geometry
--   diagnostics.video_recorder_enabled (bool)   = false       -- embedded DXGI desktop video recorder (`video_frames`)
--   diagnostics.watchdog_enabled       (bool)   = true        -- freeze watchdog (`STALL` marks & stall incidents)
--   diagnostics.win_w_enabled          (bool)   = true        -- Win+W diagnostic note shortcut & popup
--   diagnostics.continuous_traces      (bool)   = false       -- rolling 1m pre + 1m post Win+W evidence capture
--   diagnostics.pre_window_sec         (int)    = 60          -- seconds of rolling evidence kept before Win+W
--   diagnostics.post_window_sec        (int)    = 60          -- seconds of evidence pinned after Win+W
--   diagnostics.video_fps              (int)    = 15          -- embedded recorder FPS (1..=60)
--   diagnostics.video_codec            (string) = 'lz4_delta' -- 'lz4_delta' | 'lz4_bgra' | 'png'
--   diagnostics.video_scale_percent    (int)    = 50          -- downscale % for rolling video (25..=100)
--   diagnostics.max_db_mb              (int)    = 2048        -- 2 GB budget for unpinned rolling rows (10-minute floor, pinned rows kept)

CREATE TABLE IF NOT EXISTS window_rules (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    priority        INTEGER NOT NULL,  -- lower runs first
    process_pattern TEXT,
    class_pattern   TEXT,
    action          TEXT NOT NULL CHECK (action IN ('ignore', 'float', 'tile')),
    enabled         INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at_ms   INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    CHECK (process_pattern IS NOT NULL OR class_pattern IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS idx_window_rules_priority ON window_rules(priority, id);

-- -----------------------------------------------------------------------------
-- 3. Crash Recovery & OS System Backup (replaces recovery.json & system-settings.json)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS recovery_windows (
    hwnd           INTEGER PRIMARY KEY,
    rect_left      INTEGER NOT NULL,
    rect_top       INTEGER NOT NULL,
    rect_right     INTEGER NOT NULL,
    rect_bottom    INTEGER NOT NULL,
    show_cmd       INTEGER NOT NULL,
    was_maximized  INTEGER NOT NULL DEFAULT 0 CHECK (was_maximized IN (0, 1)),
    desktop_id     TEXT,
    raw_json       TEXT NOT NULL,
    captured_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS system_backup (
    key            TEXT PRIMARY KEY, -- e.g. 'animations', 'snap_assist'
    original_json  TEXT NOT NULL,
    modified_at_ms INTEGER NOT NULL
);

-- Persistent ownership proof for every hiding region Planor installs on a foreign window. The row
-- is written BEFORE SetWindowRgn (state = 'installing') so a crash can never leave a Planor region
-- whose rect list is not recorded; after SetWindowRgn succeeds the exact rect list GetWindowRgn
-- returns is stored (state = 'installed'). Clears move it to 'clearing' and then 'cleared'.
CREATE TABLE IF NOT EXISTS region_ownership (
    hwnd             INTEGER PRIMARY KEY,
    pid              INTEGER NOT NULL,
    process_created  INTEGER NOT NULL DEFAULT 0, -- process creation FILETIME (identity with pid)
    rects_json       TEXT NOT NULL,              -- canonical window-relative rects [[l,t,r,b], ...]
    window_left      INTEGER,
    window_top       INTEGER,
    window_right     INTEGER,
    window_bottom    INTEGER,
    dpi              INTEGER,
    app_version      TEXT NOT NULL DEFAULT '',
    build_commit     TEXT NOT NULL DEFAULT '',
    state            TEXT NOT NULL CHECK (state IN ('installing', 'installed', 'clearing', 'cleared')),
    recorded_at_ms   INTEGER NOT NULL,
    updated_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_region_ownership_state ON region_ownership(state);

-- -----------------------------------------------------------------------------
-- 4. Daemon Sessions (anchors QPC microsecond clocks to wall-clock time)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS sessions (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    pid            INTEGER NOT NULL,
    instance       TEXT NOT NULL DEFAULT '',
    exe_path       TEXT NOT NULL,
    working_dir    TEXT NOT NULL DEFAULT '',
    app_version    TEXT NOT NULL,
    is_installed   INTEGER NOT NULL DEFAULT 0 CHECK (is_installed IN (0, 1)),
    is_elevated    INTEGER NOT NULL DEFAULT 0 CHECK (is_elevated IN (0, 1)), -- was Planor running as Administrator
    os_build       TEXT NOT NULL DEFAULT '',
    cpu_cores      INTEGER,
    total_ram_mb   INTEGER,
    monitor_count  INTEGER,
    dark_mode      INTEGER CHECK (dark_mode IN (0, 1)),
    reduced_motion INTEGER CHECK (reduced_motion IN (0, 1)),
    qpc_frequency  INTEGER NOT NULL,
    started_at_ms  INTEGER NOT NULL,
    started_qpc_us INTEGER NOT NULL,
    ended_at_ms    INTEGER,
    ended_qpc_us   INTEGER,
    exit_reason    TEXT,             -- 'clean' | 'panic_hotkey' | 'ctrl_break' | 'crash_recovered' | NULL
    obs_emitted    INTEGER NOT NULL DEFAULT 0,
    obs_written    INTEGER NOT NULL DEFAULT 0,
    obs_dropped    INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_sessions_started ON sessions(started_at_ms);

-- -----------------------------------------------------------------------------
-- 5. Traces, Logs, Profiler Spans, Marks, OS/GPU Counters & Frame Telemetry
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS traces (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    qpc_us     INTEGER NOT NULL,
    tid        INTEGER NOT NULL,
    level      TEXT NOT NULL DEFAULT 'info' CHECK (level IN ('trace', 'debug', 'info', 'warn', 'error')),
    category   TEXT NOT NULL DEFAULT 'diag', -- 'diag' | 'daemon' | 'render' | 'input' | 'recorder' | 'db' | 'watchdog'
    message    TEXT NOT NULL,
    pinned     INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_traces_session_t ON traces(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_traces_unpinned_t ON traces(qpc_us) WHERE pinned = 0;

CREATE TABLE IF NOT EXISTS spans (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    qpc_us          INTEGER NOT NULL,
    dur_us          INTEGER NOT NULL,
    name            TEXT NOT NULL,
    cat             TEXT NOT NULL,
    tid             INTEGER NOT NULL,
    arg             INTEGER NOT NULL DEFAULT 0,
    render_frame_id INTEGER NOT NULL DEFAULT 0,
    pinned          INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_spans_session_t ON spans(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_spans_session_frame ON spans(session_id, render_frame_id) WHERE render_frame_id > 0;
CREATE INDEX IF NOT EXISTS idx_spans_unpinned_t ON spans(qpc_us) WHERE pinned = 0;

CREATE TABLE IF NOT EXISTS marks (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    qpc_us     INTEGER NOT NULL,
    name       TEXT NOT NULL,        -- 'SLOW' | 'STALL' | 'INVARIANT' | 'JANK' | 'NOTE' | 'RELOAD'
    cat        TEXT NOT NULL,
    tid        INTEGER NOT NULL,
    detail     TEXT NOT NULL,
    pinned     INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_marks_session_t ON marks(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_marks_unpinned_t ON marks(qpc_us) WHERE pinned = 0;

CREATE TABLE IF NOT EXISTS counters (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    qpc_us         INTEGER NOT NULL,
    cpu_pct        REAL,
    ram_bytes      INTEGER,
    gdi_objs       INTEGER,
    user_objs      INTEGER,
    handles        INTEGER,
    gpu_draw_us    REAL,
    gpu_engine_pct REAL,
    vram_bytes     INTEGER,
    dwm_fps        REAL,
    refresh_hz     REAL,
    sample_json    TEXT NOT NULL,
    pinned         INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_counters_session_t ON counters(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_counters_unpinned_t ON counters(qpc_us) WHERE pinned = 0;

CREATE TABLE IF NOT EXISTS frame_telemetry (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id          INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    qpc_us              INTEGER NOT NULL,
    input_to_present_us INTEGER,
    render_us           INTEGER NOT NULL,
    interval_us         INTEGER NOT NULL,
    placement_us        INTEGER NOT NULL,
    thumbnail_us        INTEGER NOT NULL,
    retries             INTEGER NOT NULL DEFAULT 0,
    pinned              INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_frame_telemetry_session_t ON frame_telemetry(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_frame_telemetry_unpinned_t ON frame_telemetry(qpc_us) WHERE pinned = 0;

-- -----------------------------------------------------------------------------
-- 6. Overlay Render Frames & Geometry (replaces obs.jsonl FrameRecord)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS render_frames (
    session_id         INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    frame_id           INTEGER NOT NULL,
    qpc_us             INTEGER NOT NULL,
    start_qpc_us       INTEGER NOT NULL,
    flushed_qpc_us     INTEGER NOT NULL,
    scene_epoch        INTEGER NOT NULL,
    dwm_frame          INTEGER NOT NULL DEFAULT 0,
    dwm_refresh        INTEGER NOT NULL DEFAULT 0,
    dwm_compose_qpc_us INTEGER NOT NULL DEFAULT 0,
    dwm_missed         INTEGER NOT NULL DEFAULT 0,
    dwm_dropped        INTEGER NOT NULL DEFAULT 0,
    holes_age_us       INTEGER NOT NULL DEFAULT 0,
    retries            INTEGER NOT NULL DEFAULT 0,
    pinned             INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    PRIMARY KEY (session_id, frame_id)
);

CREATE INDEX IF NOT EXISTS idx_render_frames_flushed ON render_frames(session_id, flushed_qpc_us);
CREATE INDEX IF NOT EXISTS idx_render_frames_unpinned_t ON render_frames(qpc_us) WHERE pinned = 0;

CREATE TABLE IF NOT EXISTS render_placed (
    session_id INTEGER NOT NULL,
    frame_id   INTEGER NOT NULL,
    hwnd       INTEGER NOT NULL,
    x          INTEGER NOT NULL,
    y          INTEGER NOT NULL,
    w          INTEGER NOT NULL,
    h          INTEGER NOT NULL,
    FOREIGN KEY (session_id, frame_id) REFERENCES render_frames(session_id, frame_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_render_placed_frame ON render_placed(session_id, frame_id);

CREATE TABLE IF NOT EXISTS render_proxies (
    session_id INTEGER NOT NULL,
    frame_id   INTEGER NOT NULL,
    hwnd       INTEGER NOT NULL,
    x          INTEGER NOT NULL,
    y          INTEGER NOT NULL,
    w          INTEGER NOT NULL,
    h          INTEGER NOT NULL,
    sx         INTEGER NOT NULL,
    sy         INTEGER NOT NULL,
    kind       INTEGER NOT NULL,     -- 0 = DWM thumbnail, 1 = captured picture
    FOREIGN KEY (session_id, frame_id) REFERENCES render_frames(session_id, frame_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_render_proxies_frame ON render_proxies(session_id, frame_id);

CREATE TABLE IF NOT EXISTS render_holes (
    session_id INTEGER NOT NULL,
    frame_id   INTEGER NOT NULL,
    x          INTEGER NOT NULL,
    y          INTEGER NOT NULL,
    w          INTEGER NOT NULL,
    h          INTEGER NOT NULL,
    FOREIGN KEY (session_id, frame_id) REFERENCES render_frames(session_id, frame_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_render_holes_frame ON render_holes(session_id, frame_id);

CREATE TABLE IF NOT EXISTS render_borders (
    session_id INTEGER NOT NULL,
    frame_id   INTEGER NOT NULL,
    x          INTEGER NOT NULL,
    y          INTEGER NOT NULL,
    w          INTEGER NOT NULL,
    h          INTEGER NOT NULL,
    clip_x     INTEGER NOT NULL,
    clip_y     INTEGER NOT NULL,
    clip_w     INTEGER NOT NULL,
    clip_h     INTEGER NOT NULL,
    color_rgb  INTEGER NOT NULL,
    solid_w_px INTEGER NOT NULL,
    radius_px  INTEGER NOT NULL,
    FOREIGN KEY (session_id, frame_id) REFERENCES render_frames(session_id, frame_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_render_borders_frame ON render_borders(session_id, frame_id);

-- -----------------------------------------------------------------------------
-- 7. Embedded DXGI Video Recorder (Monitors & Captured Frames)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS video_monitors (
    session_id    INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    monitor_index INTEGER NOT NULL,
    device_name   TEXT NOT NULL,
    x             INTEGER NOT NULL,
    y             INTEGER NOT NULL,
    w             INTEGER NOT NULL,
    h             INTEGER NOT NULL,
    rotation      INTEGER NOT NULL DEFAULT 0, -- 0 | 90 | 180 | 270
    refresh_hz    REAL,
    dpi           INTEGER,
    is_primary    INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0, 1)),
    PRIMARY KEY (session_id, monitor_index)
);

CREATE TABLE IF NOT EXISTS video_frames (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id         INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    monitor_index      INTEGER NOT NULL,
    seq                INTEGER NOT NULL,        -- monotonic per-monitor frame sequence
    qpc_us             INTEGER NOT NULL,        -- acquire timestamp (QPC µs)
    present_qpc_us     INTEGER NOT NULL,        -- DXGI LastPresentTime (QPC µs)
    accumulated_frames INTEGER NOT NULL DEFAULT 1,
    width              INTEGER NOT NULL,        -- stored pixel width (after optional downscale)
    height             INTEGER NOT NULL,        -- stored pixel height
    stride             INTEGER NOT NULL,        -- bytes per row when decoded
    pixel_format       TEXT NOT NULL DEFAULT 'bgra8', -- 'bgra8' | 'rgba8'
    codec              TEXT NOT NULL CHECK (codec IN ('lz4_bgra', 'lz4_delta', 'png', 'raw_bgra')),
    is_keyframe        INTEGER NOT NULL DEFAULT 1 CHECK (is_keyframe IN (0, 1)),
    keyframe_id        INTEGER REFERENCES video_frames(id) ON DELETE SET NULL,
    dirty_rects_json   TEXT,                    -- optional JSON array [[x,y,w,h], ...] for delta frames
    raw_size           INTEGER NOT NULL,        -- uncompressed byte length
    payload            BLOB NOT NULL,           -- compressed frame bytes
    pinned             INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    UNIQUE (session_id, monitor_index, seq)
);

CREATE INDEX IF NOT EXISTS idx_video_frames_session_present
    ON video_frames(session_id, monitor_index, present_qpc_us);
CREATE INDEX IF NOT EXISTS idx_video_frames_session_t
    ON video_frames(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_video_frames_keyframe
    ON video_frames(keyframe_id) WHERE keyframe_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_video_frames_unpinned_t
    ON video_frames(qpc_us) WHERE pinned = 0;
-- Pinning invariant: whenever delta frames are pinned, their referenced `keyframe_id`
-- rows are pinned too so every pinned incident window decodes cleanly without orphans.

-- -----------------------------------------------------------------------------
-- 8. Evidence Windows (`incidents`) & Win+W User Notes (`notes`)
--    (replaces %LOCALAPPDATA%\planor\bundles\ & stalls\)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS incidents (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id          INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    kind                TEXT NOT NULL CHECK (kind IN ('note', 'stall', 'manual', 'crash', 'flag')),
    slug                TEXT NOT NULL,
    app_version         TEXT,                   -- Planor crate version when the incident was created
    build_commit        TEXT,                   -- short git commit (+ '-dirty'), or 'unknown' without git
    exe_path            TEXT,                   -- running planor.exe path (installed vs dev build)
    created_at_ms       INTEGER NOT NULL,
    trigger_qpc_us      INTEGER NOT NULL,
    window_start_qpc_us INTEGER NOT NULL,       -- default trigger_qpc_us - 60_000_000
    window_end_qpc_us   INTEGER NOT NULL,       -- default trigger_qpc_us + 60_000_000
    status              TEXT NOT NULL DEFAULT 'capturing_post'
                        CHECK (status IN ('capturing_post', 'complete', 'interrupted')),
    state_json          TEXT,                   -- `planor state --json` snapshot at trigger
    perf_json           TEXT,                   -- `planor perf --json` snapshot at trigger
    screenshot_png      BLOB,                   -- full virtual-desktop PNG captured at trigger
    screenshot_w        INTEGER,
    screenshot_h        INTEGER,
    thread_name         TEXT,                   -- populated for kind = 'stall'
    stall_ms            INTEGER,                -- populated for kind = 'stall'
    stall_span          TEXT                    -- populated for kind = 'stall'
);

CREATE INDEX IF NOT EXISTS idx_incidents_session_trigger ON incidents(session_id, trigger_qpc_us);
CREATE INDEX IF NOT EXISTS idx_incidents_status ON incidents(status) WHERE status = 'capturing_post';
CREATE INDEX IF NOT EXISTS idx_incidents_created ON incidents(created_at_ms DESC);

CREATE TABLE IF NOT EXISTS notes (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    incident_id     INTEGER REFERENCES incidents(id) ON DELETE SET NULL,
    created_at_ms   INTEGER NOT NULL,
    trigger_qpc_us  INTEGER NOT NULL,
    slug            TEXT NOT NULL,
    text            TEXT NOT NULL,
    app_version     TEXT,                   -- Planor crate version when the note was filed
    build_commit    TEXT,                   -- short git commit (+ '-dirty'), or 'unknown' without git
    exe_path        TEXT,                   -- running planor.exe path (installed vs dev build)
    status          TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'triaged', 'resolved', 'archived')),
    tags_json       TEXT NOT NULL DEFAULT '[]'
    -- Trigger snapshot (screenshot_png, state_json, perf_json) lives once on `incidents`.
);

CREATE INDEX IF NOT EXISTS idx_notes_created ON notes(created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_notes_incident ON notes(incident_id) WHERE incident_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_notes_status ON notes(status);

-- -----------------------------------------------------------------------------
-- 9. Recorded Touchpad Gestures (replaces %LOCALAPPDATA%\planor\gestures\*.jsonl)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS gesture_recordings (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id    INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    name          TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    duration_ms   INTEGER NOT NULL DEFAULT 0,
    passive       INTEGER NOT NULL DEFAULT 0 CHECK (passive IN (0, 1)),
    source        TEXT NOT NULL DEFAULT 'record', -- 'record' | 'guide' | 'import'
    meta_json     TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS gesture_events (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id INTEGER NOT NULL REFERENCES gesture_recordings(id) ON DELETE CASCADE,
    seq          INTEGER NOT NULL,
    qpc_us       INTEGER NOT NULL,
    kind         TEXT NOT NULL,       -- 'contact' | 'mark' | 'swipe' | 'meta'
    payload_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_gesture_events_rec ON gesture_events(recording_id, seq);

-- -----------------------------------------------------------------------------
-- 10. Auto-Flagger & Visual Verification Findings
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS verification_findings (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id         INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    monitor_index      INTEGER NOT NULL DEFAULT 0,
    seq                INTEGER NOT NULL DEFAULT 0,
    present_qpc_us     INTEGER NOT NULL,
    kind               TEXT NOT NULL,
    severity           TEXT NOT NULL DEFAULT 'warning' CHECK (severity IN ('info', 'warning', 'error')),
    layer              TEXT NOT NULL DEFAULT 'geometry' CHECK (layer IN ('geometry', 'os_state', 'pixel')),
    effort_level       TEXT NOT NULL DEFAULT 'standard',
    rule_code          TEXT NOT NULL DEFAULT '',
    window_hwnd        INTEGER,
    process_name       TEXT,
    expected_rect_json TEXT,
    actual_rect_json   TEXT,
    detail             TEXT NOT NULL,
    incident_id        INTEGER REFERENCES incidents(id) ON DELETE SET NULL,
    occurrences        INTEGER NOT NULL DEFAULT 1,
    first_qpc_us       INTEGER NOT NULL DEFAULT 0,
    last_qpc_us        INTEGER NOT NULL DEFAULT 0,
    status             TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'acknowledged', 'resolved', 'false_positive'))
);

CREATE INDEX IF NOT EXISTS idx_findings_session_t ON verification_findings(session_id, present_qpc_us);
CREATE INDEX IF NOT EXISTS idx_findings_session_rule ON verification_findings(session_id, rule_code, window_hwnd, last_qpc_us DESC);
CREATE INDEX IF NOT EXISTS idx_findings_status ON verification_findings(status, id DESC);

-- -----------------------------------------------------------------------------
-- Helpful Views
-- -----------------------------------------------------------------------------

-- Pairs each captured video frame with the newest render frame flushed before it.
CREATE VIEW IF NOT EXISTS v_frame_latency AS
SELECT
    vf.id AS video_frame_id,
    vf.session_id,
    vf.monitor_index,
    vf.seq,
    vf.present_qpc_us,
    (
        SELECT rf.frame_id
        FROM render_frames rf
        WHERE rf.session_id = vf.session_id
          AND rf.flushed_qpc_us <= vf.present_qpc_us
        ORDER BY rf.flushed_qpc_us DESC
        LIMIT 1
    ) AS render_frame_id,
    vf.present_qpc_us - (
        SELECT MAX(rf.flushed_qpc_us)
        FROM render_frames rf
        WHERE rf.session_id = vf.session_id
          AND rf.flushed_qpc_us <= vf.present_qpc_us
    ) AS flush_to_present_us
FROM video_frames vf;

-- Summarizes each Win+W note or stall incident along with its 2-minute evidence counts.
CREATE VIEW IF NOT EXISTS v_incident_summary AS
SELECT
    i.id,
    i.session_id,
    i.kind,
    i.slug,
    n.text AS note_text,
    i.created_at_ms,
    i.status,
    i.trigger_qpc_us,
    i.window_start_qpc_us,
    i.window_end_qpc_us,
    (i.screenshot_png IS NOT NULL) AS has_screenshot,
    (SELECT COUNT(*) FROM traces t
      WHERE t.session_id = i.session_id
        AND t.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us) AS trace_count,
    (SELECT COUNT(*) FROM marks m
      WHERE m.session_id = i.session_id
        AND m.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us) AS mark_count,
    (SELECT COUNT(*) FROM render_frames rf
      WHERE rf.session_id = i.session_id
        AND rf.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us) AS render_frame_count,
    (SELECT COUNT(*) FROM video_frames vf
      WHERE vf.session_id = i.session_id
        AND vf.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us) AS video_frame_count,
    i.app_version,
    i.build_commit
FROM incidents i
LEFT JOIN notes n ON n.incident_id = i.id;

-- -----------------------------------------------------------------------------
-- 11. Observed Windows & App Metadata (exe path, admin/UIPI, min/max constraints)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS windows_seen (
    session_id       INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    hwnd             INTEGER NOT NULL,
    pid              INTEGER NOT NULL DEFAULT 0,
    process_name     TEXT NOT NULL DEFAULT '',
    exe_path         TEXT NOT NULL DEFAULT '',  -- full application executable path
    window_class     TEXT NOT NULL DEFAULT '',
    title            TEXT NOT NULL DEFAULT '',
    is_elevated      INTEGER CHECK (is_elevated IN (0, 1)), -- 1 = elevated/admin process (UIPI)
    is_cloaked       INTEGER NOT NULL DEFAULT 0 CHECK (is_cloaked IN (0, 1)),
    dpi              INTEGER,
    style            INTEGER,
    ex_style         INTEGER,
    min_w            INTEGER,                   -- WM_GETMINMAXINFO / measured minimum width
    min_h            INTEGER,                   -- minimum height
    max_w            INTEGER,                   -- maximum width
    max_h            INTEGER,                   -- maximum height
    rule_action      TEXT,                      -- matched rule: 'tile' | 'float' | 'ignore' | NULL
    first_seen_qpc   INTEGER NOT NULL,
    last_seen_qpc    INTEGER NOT NULL,
    PRIMARY KEY (session_id, hwnd)
);

CREATE INDEX IF NOT EXISTS idx_windows_seen_proc ON windows_seen(process_name);
CREATE INDEX IF NOT EXISTS idx_windows_seen_elevated ON windows_seen(is_elevated) WHERE is_elevated = 1;

-- -----------------------------------------------------------------------------
-- 12. Exceptions, Panics, Win32/D3D Errors & UIPI Denials (replaces crash.log)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS exceptions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id    INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    qpc_us        INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('panic', 'win32_error', 'd3d_error', 'ipc_error', 'uipi_denied', 'db_error', 'other')),
    thread_name   TEXT NOT NULL DEFAULT '',
    location      TEXT NOT NULL DEFAULT '',     -- file:line:col or subsystem
    error_code    INTEGER,                      -- Win32 GetLastError / HRESULT if applicable
    hwnd          INTEGER,
    exe_path      TEXT,                         -- offending app exe path if window-related
    message       TEXT NOT NULL,
    backtrace     TEXT NOT NULL DEFAULT '',
    pinned        INTEGER NOT NULL DEFAULT 1 CHECK (pinned IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_exceptions_session_t ON exceptions(session_id, qpc_us);
CREATE INDEX IF NOT EXISTS idx_exceptions_kind ON exceptions(kind, created_at_ms DESC);

-- -----------------------------------------------------------------------------
-- Learned Application Limits
-- -----------------------------------------------------------------------------
-- Minimum window size an app reported through WM_GETMINMAXINFO, per process name (lowercase exe file name) and
-- window class. Used when a window of that app does not answer the query (hung or still starting), so its column
-- keeps its real minimum instead of collapsing to the 1 px fallback. Updated when the app reports a new value.
CREATE TABLE IF NOT EXISTS app_min_sizes (
    process_name  TEXT NOT NULL,
    window_class  TEXT NOT NULL,
    min_w         INTEGER NOT NULL,
    min_h         INTEGER NOT NULL,
    first_learned_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    samples       INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (process_name, window_class)
);

-- -----------------------------------------------------------------------------
-- Min / Avg / Max Aggregate Views (spans & OS/GPU counters per session)
-- -----------------------------------------------------------------------------
CREATE VIEW IF NOT EXISTS v_span_stats AS
SELECT
    session_id,
    name,
    cat,
    COUNT(*) AS sample_count,
    MIN(dur_us) AS min_us,
    CAST(AVG(dur_us) AS INTEGER) AS avg_us,
    MAX(dur_us) AS max_us
FROM spans
GROUP BY session_id, name, cat;

-- Aggregated rule-violation flags by session, rule, layer, and app.
CREATE VIEW IF NOT EXISTS v_flag_summary AS
SELECT
    session_id,
    rule_code,
    severity,
    layer,
    process_name,
    COUNT(*) AS episodes,
    SUM(occurrences) AS total_hits,
    MIN(first_qpc_us) AS first_qpc_us,
    MAX(last_qpc_us) AS last_qpc_us,
    COUNT(incident_id) AS pinned_incidents
FROM verification_findings
GROUP BY session_id, rule_code, severity, layer, process_name;

CREATE VIEW IF NOT EXISTS v_counter_stats AS
SELECT
    session_id,
    COUNT(*) AS samples,
    MIN(cpu_pct) AS min_cpu_pct,
    ROUND(AVG(cpu_pct), 2) AS avg_cpu_pct,
    MAX(cpu_pct) AS max_cpu_pct,
    MIN(ram_bytes) AS min_ram_bytes,
    MAX(ram_bytes) AS max_ram_bytes,
    MAX(gdi_objs) AS max_gdi_objs,
    MAX(user_objs) AS max_user_objs,
    MAX(handles) AS max_handles,
    MAX(vram_bytes) AS max_vram_bytes,
    MIN(dwm_fps) AS min_dwm_fps,
    ROUND(AVG(dwm_fps), 1) AS avg_dwm_fps,
    MAX(dwm_fps) AS max_dwm_fps
FROM counters
GROUP BY session_id;


-- -----------------------------------------------------------------------------
-- 13. Screen / Monitor Topology (captured on startup & every WM_DISPLAYCHANGE)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS screens (
    session_id    INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    monitor_index INTEGER NOT NULL,
    qpc_us        INTEGER NOT NULL,
    device_name   TEXT NOT NULL,
    x             INTEGER NOT NULL,
    y             INTEGER NOT NULL,
    w             INTEGER NOT NULL,
    h             INTEGER NOT NULL,
    work_x        INTEGER NOT NULL,
    work_y        INTEGER NOT NULL,
    work_w        INTEGER NOT NULL,
    work_h        INTEGER NOT NULL,
    dpi           INTEGER NOT NULL DEFAULT 96,
    scale_pct     INTEGER NOT NULL DEFAULT 100,
    refresh_hz    REAL,
    orientation   TEXT NOT NULL CHECK (orientation IN ('landscape', 'portrait')),
    is_primary    INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0, 1)),
    taskbar_edge  TEXT NOT NULL DEFAULT 'none' CHECK (taskbar_edge IN ('bottom', 'top', 'left', 'right', 'none')),
    taskbar_px    INTEGER NOT NULL DEFAULT 0,
    park_edge     TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (session_id, monitor_index)
);

CREATE INDEX IF NOT EXISTS idx_screens_session_t ON screens(session_id, qpc_us);
