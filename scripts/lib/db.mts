import fs from "node:fs";
import path from "node:path";
import { DatabaseSync, type SQLInputValue } from "node:sqlite";
import { execFileSync } from "node:child_process";

export type SqlCell = string | number | boolean | null;
export type SqlRow = Record<string, SqlCell>;

export interface QueryPreset {
  name: string;
  description: string;
}

export interface SqlQueryOutput {
  rows: SqlRow[];
  count: number;
  truncated: boolean;
}

export interface PresetRowsOutput {
  preset: string;
  count: number;
  rows: SqlRow[];
}

export interface SettingsQueryOutput {
  non_default_settings: SqlRow[];
  window_rules: SqlRow[];
}

export interface IncidentQueryOutput {
  incident: SqlRow | null;
  marks: SqlRow[];
  traces: SqlRow[];
}

export interface LiveDaemonStatus {
  running: boolean;
  pid?: number;
  uptime_ms?: number;
  paused?: boolean;
  stalls?: number;
  monitors?: number;
  tiles?: number;
}

export interface DbCounts {
  sessions: number;
  screens: number;
  windows_seen: number;
  notes: number;
  incidents: number;
  exceptions: number;
  traces: number;
  spans: number;
  marks: number;
  render_frames: number;
  video_frames: number;
  findings: number;
}

export interface DoctorReport {
  db_path: string;
  size_mb: number;
  wal_mb: number;
  integrity: string;
  live_daemon: LiveDaemonStatus;
  counts: DbCounts;
  latest_session: SqlRow | null;
  screens: SqlRow[];
  elevated_apps: SqlRow[];
  recent_exceptions: SqlRow[];
  recent_stalls: SqlRow[];
  recent_flags: SqlRow[];
  recent_notes: SqlRow[];
  worst_spans: SqlRow[];
  counter_peaks: SqlRow | null;
}

export type PremadeQueryOutput =
  | QueryPreset[]
  | DoctorReport
  | SettingsQueryOutput
  | IncidentQueryOutput
  | PresetRowsOutput
  | AnimAuditOutput;

export interface AnimAuditFinding {
  rule_code: string;
  severity: "error" | "warning";
  seq: number | null;
  hwnd: number | null;
  qpc_us: number;
  count: number;
  detail: string;
}

export interface AnimAuditOutput {
  preset: "anim-audit";
  session_id: number;
  pass: boolean;
  summary: Record<string, number>;
  findings: AnimAuditFinding[];
}

export const PREMADE_QUERIES: QueryPreset[] = [
  { name: "list", description: "List all built-in diagnostic query presets" },
  { name: "health", description: "One-shot health digest: session env, screens, crashes, stalls, worst spans, counter peaks" },
  { name: "screens", description: "Display topology: resolution, work area, DPI/scale%, refresh Hz, orientation, taskbar, park edge" },
  { name: "apps", description: "Observed windows: hwnd, pid, process, exe_path, is_elevated (admin), DPI, min/max bounds, rule" },
  { name: "elevated", description: "Elevated/Administrator windows only (instant UIPI triage)" },
  { name: "crashes", description: "Panics, Win32/D3D/DXGI errors, and UIPI denials from exceptions" },
  { name: "stalls", description: "Watchdog STALL, SLOW, JANK, and INVARIANT marks" },
  { name: "spans", description: "Min / avg / max timings per profiler span (v_span_stats)" },
  { name: "counters", description: "Min / avg / max CPU %, RAM, GDI/USER/handles, VRAM, and DWM compose FPS (v_counter_stats)" },
  { name: "notes", description: "Win+W notes and incidents with 2-minute evidence counts (v_incident_summary)" },
  { name: "incident", description: "Relative-ms trace & mark timeline around --incident <id>" },
  { name: "latency", description: "Worst render-flush to screen-present latencies (v_frame_latency)" },
  { name: "settings", description: "Non-default settings (with default/min/max) and active window rules" },
  { name: "timeline", description: "Unified chronological timeline of exceptions, marks, and notes" },
  { name: "flags", description: "Auto-flagger rule violations (border clipping, bad placement, overlaps, rule mismatches)" },
  { name: "anim-audit", description: "Audit animation health (edge-park stuck, async place storms, late manage, thumb snaps, proxy deformation) for --session <id> (default latest)" },
  { name: "sessions", description: "Recent daemon sessions (pid, version, installed, elevated, OS build, monitors, exit reason)" }
];

export function resolveDbPath(root: string, explicit?: string): string {
  if (explicit && explicit.trim().length > 0) return path.resolve(explicit);
  if (process.env.PLANOR_DB_PATH) return path.resolve(process.env.PLANOR_DB_PATH);
  const candidates = [
    path.join(root, "target", "release", "planor.db"),
    path.join(root, "target", "debug", "planor.db"),
    process.env.LOCALAPPDATA ? path.join(process.env.LOCALAPPDATA, "Planor", "planor.db") : "",
  ].filter(Boolean);
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return candidates[0];
}

function openReadOnly(dbPath: string): DatabaseSync {
  if (!fs.existsSync(dbPath)) {
    throw new Error(`planor.db not found at ${dbPath} (pass --db <path> or start planor.exe once)`);
  }
  const db = new DatabaseSync(dbPath, { readOnly: true });
  db.exec("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;");
  return db;
}

function sanitizeCell(v: unknown): SqlCell {
  if (v === null || v === undefined) return null;
  if (v instanceof Uint8Array) return `<blob ${v.byteLength} bytes>`;
  if (typeof v === "bigint") return Number(v);
  if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") return v;
  return String(v);
}

function queryRows(db: DatabaseSync, sql: string, params: SQLInputValue[] = [], limit = 100): SqlRow[] {
  try {
    const stmt = db.prepare(sql);
    const raw = stmt.all(...params) as Record<string, unknown>[];
    return raw.slice(0, limit).map((row) => {
      const out: SqlRow = {};
      for (const [k, v] of Object.entries(row)) {
        out[k] = sanitizeCell(v);
      }
      return out;
    });
  } catch (err: unknown) {
    const msg = err instanceof Error ? err.message : String(err);
    if (msg.includes("no such table") || msg.includes("no such column")) {
      return [];
    }
    throw err;
  }
}

function countQuery(db: DatabaseSync, sql: string): number {
  try {
    const r = db.prepare(sql).get() as { n?: number | bigint } | undefined;
    return Number(r?.n ?? 0);
  } catch {
    return 0;
  }
}

export function runReadOnlySql(dbPath: string, sql: string, limit = 100): SqlQueryOutput {
  const db = openReadOnly(dbPath);
  try {
    const stmt = db.prepare(sql);
    const raw = stmt.all() as Record<string, unknown>[];
    const truncated = raw.length > limit;
    const rows = raw.slice(0, limit).map((row) => {
      const out: SqlRow = {};
      for (const [k, v] of Object.entries(row)) out[k] = sanitizeCell(v);
      return out;
    });
    return { rows, count: rows.length, truncated };
  } finally {
    db.close();
  }
}

export function runDoctor(root: string, dbPath: string): DoctorReport {
  const db = openReadOnly(dbPath);
  try {
    const integrityRow = db.prepare("PRAGMA integrity_check").get() as Record<string, unknown> | undefined;
    const integrity = String(integrityRow?.integrity_check ?? "unknown");
    const sizeBytes = fs.statSync(dbPath).size;
    const walPath = `${dbPath}-wal`;
    const walBytes = fs.existsSync(walPath) ? fs.statSync(walPath).size : 0;

    let liveDaemon: LiveDaemonStatus = { running: false };
    const releaseExe = path.join(root, "target", "release", "planor.exe");
    if (fs.existsSync(releaseExe)) {
      try {
        const raw = execFileSync(releaseExe, ["state", "--json"], {
          encoding: "utf8",
          timeout: 2500,
          stdio: ["ignore", "pipe", "ignore"],
        });
        const st = JSON.parse(raw) as Record<string, unknown>;
        liveDaemon = {
          running: true,
          pid: Number(st.pid ?? 0),
          uptime_ms: Number(st.uptime_ms ?? 0),
          paused: Boolean(st.paused),
          stalls: Number(st.stalls ?? 0),
          monitors: Array.isArray(st.monitors) ? st.monitors.length : 0,
          tiles: Array.isArray(st.tiles) ? st.tiles.length : 0,
        };
      } catch {
        liveDaemon = { running: false };
      }
    }

    const latestSession =
      queryRows(
        db,
        `SELECT id, pid, app_version, is_installed, is_elevated, os_build, cpu_cores, monitor_count,
                dark_mode, reduced_motion, exit_reason, obs_written, obs_dropped
         FROM sessions ORDER BY id DESC LIMIT 1`,
        [],
        1,
      )[0] ?? null;

    const screens = queryRows(
      db,
      `SELECT monitor_index, device_name, x, y, w, h, dpi, scale_pct, refresh_hz,
              orientation, is_primary, taskbar_edge, taskbar_px, park_edge
       FROM screens WHERE session_id = (SELECT MAX(session_id) FROM screens)
       ORDER BY monitor_index`,
      [],
      16,
    );

    const elevatedApps = queryRows(
      db,
      `SELECT process_name, exe_path, hwnd FROM windows_seen WHERE is_elevated = 1 LIMIT 10`,
      [],
      10,
    );

    const recentExceptions = queryRows(
      db,
      `SELECT id, kind, thread_name, location, message FROM exceptions ORDER BY id DESC LIMIT 5`,
      [],
      5,
    );

    const recentStalls = queryRows(
      db,
      `SELECT name, cat, detail FROM marks WHERE name IN ('STALL', 'JANK', 'INVARIANT') ORDER BY id DESC LIMIT 5`,
      [],
      5,
    );

    const recentFlags = queryRows(
      db,
      `SELECT id, rule_code, severity, layer, effort_level, process_name, window_hwnd, occurrences, incident_id, detail
       FROM verification_findings ORDER BY id DESC LIMIT 8`,
      [],
      8,
    );
    // Attach the creating build when the database has the v3 columns (older exports stay readable).
    const flagIncidentIds = [
      ...new Set(recentFlags.map((f) => Number(f.incident_id)).filter((id) => Number.isFinite(id) && id > 0)),
    ];
    if (flagIncidentIds.length > 0) {
      const versions = queryRows(
        db,
        `SELECT id, app_version, build_commit FROM incidents WHERE id IN (${flagIncidentIds.join(",")})`,
        [],
        flagIncidentIds.length,
      );
      const byId = new Map(versions.map((v) => [Number(v.id), v]));
      for (const f of recentFlags) {
        const v = byId.get(Number(f.incident_id));
        if (v) {
          f.app_version = v.app_version;
          f.build_commit = v.build_commit;
        }
      }
    }

    let recentNotes = queryRows(
      db,
      `SELECT id, kind, slug, status, app_version, build_commit, created_at_ms
       FROM v_incident_summary ORDER BY created_at_ms DESC LIMIT 8`,
      [],
      8,
    );
    if (recentNotes.length === 0) {
      recentNotes = queryRows(
        db,
        `SELECT id, kind, slug, status, created_at_ms
         FROM v_incident_summary ORDER BY created_at_ms DESC LIMIT 8`,
        [],
        8,
      );
    }

    const worstSpans = queryRows(
      db,
      `SELECT name, sample_count, min_us, avg_us, max_us FROM v_span_stats
       WHERE session_id = (SELECT MAX(id) FROM sessions)
       ORDER BY max_us DESC LIMIT 6`,
      [],
      6,
    );

    const counterPeaks =
      queryRows(db, `SELECT * FROM v_counter_stats ORDER BY session_id DESC LIMIT 1`, [], 1)[0] ??
      null;

    return {
      db_path: dbPath,
      size_mb: Number((sizeBytes / (1024 * 1024)).toFixed(2)),
      wal_mb: Number((walBytes / (1024 * 1024)).toFixed(2)),
      integrity,
      live_daemon: liveDaemon,
      counts: {
        sessions: countQuery(db, "SELECT COUNT(*) AS n FROM sessions"),
        screens: countQuery(db, "SELECT COUNT(*) AS n FROM screens"),
        windows_seen: countQuery(db, "SELECT COUNT(*) AS n FROM windows_seen"),
        notes: countQuery(db, "SELECT COUNT(*) AS n FROM notes"),
        incidents: countQuery(db, "SELECT COUNT(*) AS n FROM incidents"),
        exceptions: countQuery(db, "SELECT COUNT(*) AS n FROM exceptions"),
        traces: countQuery(db, "SELECT COUNT(*) AS n FROM traces"),
        spans: countQuery(db, "SELECT COUNT(*) AS n FROM spans"),
        marks: countQuery(db, "SELECT COUNT(*) AS n FROM marks"),
        render_frames: countQuery(db, "SELECT COUNT(*) AS n FROM render_frames"),
        video_frames: countQuery(db, "SELECT COUNT(*) AS n FROM video_frames"),
        findings: countQuery(db, "SELECT COUNT(*) AS n FROM verification_findings"),
      },
      latest_session: latestSession,
      screens,
      elevated_apps: elevatedApps,
      recent_exceptions: recentExceptions,
      recent_stalls: recentStalls,
      recent_flags: recentFlags,
      recent_notes: recentNotes,
      worst_spans: worstSpans,
      counter_peaks: counterPeaks,
    };
  } finally {
    db.close();
  }
}

function auditSessionAnimations(db: DatabaseSync, sessionId: number, limit: number): AnimAuditOutput {
  const screens = queryRows(
    db,
    `SELECT x, y, w, h, work_x, work_y, work_w, work_h FROM screens WHERE session_id = ?`,
    [sessionId],
    16,
  );
  const monBottomEdges = screens.map((s) => Number(s.y) + Number(s.h) - 1);
  const isEdgeParkY = (y: number): boolean => monBottomEdges.some((b) => Math.abs(y - b) <= 2);

  const traces = queryRows(
    db,
    `SELECT qpc_us, message FROM traces
     WHERE session_id = ?
       AND (message LIKE 'SCENE %' OR message LIKE 'EXPECT %' OR message LIKE 'PLACE %'
         OR message LIKE 'FG %' OR message LIKE 'NEWBORN %' OR message LIKE 'THUMB %'
         OR message LIKE 'SLOW %' OR message LIKE 'INVARIANT%')
     ORDER BY qpc_us ASC`,
    [sessionId],
    20000,
  );

  const findings: AnimAuditFinding[] = [];
  let curSeq: number | null = null;
  const placeRun = new Map<string, { hwnd: number; got: string; want: string; count: number; firstQpc: number; edgeStuck: boolean }>();
  const flushPlaceRuns = () => {
    for (const run of placeRun.values()) {
      if (run.edgeStuck && run.count >= 4) {
        findings.push({
          rule_code: "edge_park_stuck_on_settle",
          severity: "error",
          seq: curSeq,
          hwnd: run.hwnd,
          qpc_us: run.firstQpc,
          count: run.count,
          detail: `hwnd ${run.hwnd} stayed stuck at edge-park ${run.got} -> ${run.want} for ${run.count} consecutive frames`,
        });
      } else if (run.count >= 4) {
        findings.push({
          rule_code: "async_place_storm",
          severity: "error",
          seq: curSeq,
          hwnd: run.hwnd,
          qpc_us: run.firstQpc,
          count: run.count,
          detail: `hwnd ${run.hwnd} received ${run.count} repeated PLACE ${run.got} -> ${run.want} calls in seq=${curSeq}`,
        });
      }
    }
    placeRun.clear();
  };

  const unmanagedFg = new Map<number, { qpc: number; cls: string }>();
  const seenThumbSnap = new Set<string>();

  for (const row of traces) {
    const qpc = Number(row.qpc_us);
    const msg = String(row.message ?? "");

    const sceneMatch = /^SCENE seq=(\d+)/.exec(msg);
    if (sceneMatch) {
      flushPlaceRuns();
      curSeq = Number(sceneMatch[1]);
      continue;
    }

    const placeMatch = /^PLACE (\d+) \((-?\d+), (-?\d+), (\d+), (\d+)\) -> \((-?\d+), (-?\d+), (\d+), (\d+)\)/.exec(msg);
    if (placeMatch) {
      const hwnd = Number(placeMatch[1]);
      const gx = Number(placeMatch[2]), gy = Number(placeMatch[3]);
      const got = `(${gx},${gy},${placeMatch[4]},${placeMatch[5]})`;
      const want = `(${placeMatch[6]},${placeMatch[7]},${placeMatch[8]},${placeMatch[9]})`;
      const key = `${hwnd}|${got}|${want}`;
      const prev = placeRun.get(key);
      if (prev) {
        prev.count += 1;
      } else {
        placeRun.set(key, { hwnd, got, want, count: 1, firstQpc: qpc, edgeStuck: isEdgeParkY(gy) });
      }
      continue;
    }

    if (msg.startsWith("SLOW park:")) {
      findings.push({
        rule_code: "async_place_storm",
        severity: "warning",
        seq: curSeq,
        hwnd: null,
        qpc_us: qpc,
        count: 1,
        detail: msg,
      });
      continue;
    }

    const fgMatch = /^FG (\d+) managed=false .* class=(\S+)/.exec(msg);
    if (fgMatch) {
      const hwnd = Number(fgMatch[1]);
      const cls = fgMatch[2];
      if (cls !== "Shell_TrayWnd" && cls !== "Progman" && cls !== "WorkerW") {
        if (!unmanagedFg.has(hwnd)) unmanagedFg.set(hwnd, { qpc, cls });
      }
      continue;
    }

    const expMatch = /^EXPECT id=(\d+) /.exec(msg);
    if (expMatch) {
      const hwnd = Number(expMatch[1]);
      const fg = unmanagedFg.get(hwnd);
      if (fg) {
        const delayMs = Math.round((qpc - fg.qpc) / 1000);
        if (delayMs > 100 && delayMs < 10_000) {
          findings.push({
            rule_code: "late_manage_flash",
            severity: "warning",
            seq: curSeq,
            hwnd,
            qpc_us: qpc,
            count: 1,
            detail: `hwnd ${hwnd} (${fg.cls}) took foreground ${delayMs}ms before Planor first managed it`,
          });
        }
        unmanagedFg.delete(hwnd);
      }
      continue;
    }

    const nbMatch = /^NEWBORN (\d+) moved itself to Rect \{ x: (-?\d+), y: (-?\d+), w: (\d+), h: (\d+) \}/.exec(msg);
    if (nbMatch) {
      const hwnd = Number(nbMatch[1]);
      const nx = Number(nbMatch[2]), ny = Number(nbMatch[3]);
      if ((nx <= -30000 && ny <= -30000) || isEdgeParkY(ny)) {
        findings.push({
          rule_code: "newborn_fought_park",
          severity: "error",
          seq: curSeq,
          hwnd,
          qpc_us: qpc,
          count: 1,
          detail: `hold_newborn fought parked/minimized rect (${nx},${ny},${nbMatch[4]},${nbMatch[5]}) for hwnd ${hwnd}`,
        });
      }
      continue;
    }

    const thMatch = /^THUMB id=(\d+) tile=(-?\d+),(-?\d+),(\d+),(\d+) clip=(-?\d+),(-?\d+),(\d+),(\d+) .* insets=(\d+),(\d+) .* dst=(-?\d+),(-?\d+),(\d+),(\d+)/.exec(msg);
    if (thMatch) {
      const hwnd = Number(thMatch[1]);
      const tw = Number(thMatch[4]), th = Number(thMatch[5]);
      const cw = Number(thMatch[8]), ch = Number(thMatch[9]);
      const dw = Number(thMatch[14]), dh = Number(thMatch[15]);
      if (tw === cw && th === ch && (dw < tw - 2 || dh < th - 2)) {
        const k = `${curSeq}|${hwnd}|${tw}x${th}|${dw}x${dh}`;
        if (!seenThumbSnap.has(k)) {
          seenThumbSnap.add(k);
          findings.push({
            rule_code: "settling_thumb_snap",
            severity: "warning",
            seq: curSeq,
            hwnd,
            qpc_us: qpc,
            count: 1,
            detail: `THUMB for hwnd ${hwnd} drew ${dw}x${dh} for full tile ${tw}x${th} (insets=${thMatch[10]},${thMatch[11]})`,
          });
        }
      }
    }
  }
  flushPlaceRuns();

  // Detect mid-animation DWM composition skips (dwm_frame jumps >= 2 within an active scene).
  const rframes = queryRows(
    db,
    `SELECT scene_epoch, frame_id, start_qpc_us, dwm_frame
     FROM render_frames WHERE session_id = ? AND dwm_frame > 0
     ORDER BY frame_id ASC`,
    [sessionId],
    20000,
  );
  let prevRf: { epoch: number; start: number; dwm: number } | null = null;
  for (const rf of rframes) {
    const epoch = Number(rf.scene_epoch);
    const start = Number(rf.start_qpc_us);
    const dwm = Number(rf.dwm_frame);
    if (prevRf && prevRf.epoch === epoch && start - prevRf.start < 100_000) {
      const dDwm = dwm - prevRf.dwm;
      const dtUs = start - prevRf.start;
      // Only flag genuine skipped display refreshes (dt >= 25 ms at 60 Hz AND dwm_frame jumped >= 2);
      // Windows 11 DWM can increment cFrame by +2 inside a normal 16.7 ms refresh without dropping frames.
      if (dDwm >= 2 && dtUs >= 25_000) {
        findings.push({
          rule_code: "dwm_frame_skip",
          severity: "warning",
          seq: epoch,
          hwnd: null,
          qpc_us: start,
          count: dDwm - 1,
          detail: `DWM skipped ${dDwm - 1} composition(s) on seq=${epoch} frame=${rf.frame_id} (dwm ${prevRf.dwm} -> ${dwm}, dt=${((start - prevRf.start) / 1000).toFixed(1)}ms)`,
        });
      }
    }
    prevRf = { epoch, start, dwm };
  }

  // Detect overlapping render_proxies on the same frame (window punch-through / double-overlap).
  const frameProxies = queryRows(
    db,
    `SELECT f.scene_epoch, p.frame_id, f.start_qpc_us, p.hwnd, p.x, p.y, p.w, p.h, p.kind
     FROM render_proxies p
     JOIN render_frames f ON p.session_id = f.session_id AND p.frame_id = f.frame_id
     WHERE p.session_id = ? ORDER BY p.frame_id ASC`,
    [sessionId],
    50000,
  );
  const byFrame = new Map<number, typeof frameProxies>();
  for (const row of frameProxies) {
    const fid = Number(row.frame_id);
    let list = byFrame.get(fid);
    if (!list) {
      list = [];
      byFrame.set(fid, list);
    }
    list.push(row);
  }
  const seenOverlap = new Set<string>();
  for (const [fid, list] of byFrame) {
    if (list.length < 2) continue;
    for (let i = 0; i < list.length; i++) {
      for (let j = i + 1; j < list.length; j++) {
        const a = list[i];
        const b = list[j];
        if (a.hwnd === b.hwnd) continue;
        const ox = Math.min(Number(a.x) + Number(a.w), Number(b.x) + Number(b.w)) - Math.max(Number(a.x), Number(b.x));
        const oy = Math.min(Number(a.y) + Number(a.h), Number(b.y) + Number(b.h)) - Math.max(Number(a.y), Number(b.y));
        if (ox >= 64 && oy >= 64) {
          const epoch = Number(a.scene_epoch);
          const k = `${epoch}|${Math.min(Number(a.hwnd), Number(b.hwnd))}|${Math.max(Number(a.hwnd), Number(b.hwnd))}`;
          if (!seenOverlap.has(k)) {
            seenOverlap.add(k);
            findings.push({
              rule_code: "proxy_overlap_punchthrough",
              severity: "error",
              seq: epoch,
              hwnd: Number(a.hwnd),
              qpc_us: Number(a.start_qpc_us),
              count: 1,
              detail: `Overlapping proxies on seq=${epoch} frame=${fid}: hwnd ${a.hwnd} (${a.x},${a.y},${a.w}x${a.h} kind=${a.kind}) overlaps hwnd ${b.hwnd} (${b.x},${b.y},${b.w}x${b.h} kind=${b.kind}) by ${ox}x${oy}`,
            });
          }
        }
      }
    }
  }

  // Also include live auto-flagger findings
  const liveFlags = queryRows(
    db,
    `SELECT rule_code, severity, seq, window_hwnd, qpc_us, occurrences, detail
     FROM verification_findings WHERE session_id = ? ORDER BY qpc_us ASC`,
    [sessionId],
    200,
  );
  for (const lf of liveFlags) {
    findings.push({
      rule_code: String(lf.rule_code),
      severity: lf.severity === "error" ? "error" : "warning",
      seq: lf.seq == null ? null : Number(lf.seq),
      hwnd: lf.window_hwnd == null ? null : Number(lf.window_hwnd),
      qpc_us: Number(lf.qpc_us),
      count: Number(lf.occurrences ?? 1),
      detail: String(lf.detail ?? ""),
    });
  }

  const summary: Record<string, number> = {};
  for (const f of findings) {
    summary[f.rule_code] = (summary[f.rule_code] ?? 0) + 1;
  }
  return {
    preset: "anim-audit",
    session_id: sessionId,
    pass: findings.length === 0,
    summary,
    findings: findings.slice(0, limit),
  };
}

export function runPremadeQuery(
  root: string,
  dbPath: string,
  preset: string,
  incidentId?: number,
  limit = 50,
  sessionId?: number,
): PremadeQueryOutput {
  const lim = Math.max(1, Math.min(500, Math.trunc(limit)));
  if (preset === "list") return PREMADE_QUERIES;
  if (preset === "health") return runDoctor(root, dbPath);

  const db = openReadOnly(dbPath);
  try {
    if (preset === "anim-audit") {
      const sid =
        sessionId && Number.isFinite(sessionId)
          ? Math.trunc(sessionId)
          : Number(
              queryRows(db, `SELECT MAX(id) AS id FROM sessions`, [], 1)[0]?.id ?? 0,
            );
      return auditSessionAnimations(db, sid, lim);
    }

    if (preset === "settings") {
      return {
        non_default_settings: queryRows(
          db,
          `SELECT section, key, value, default_value, min_value, max_value
           FROM settings WHERE value != default_value ORDER BY section, key LIMIT ?`,
          [lim],
          lim,
        ),
        window_rules: queryRows(
          db,
          `SELECT id, priority, process_pattern, class_pattern, action, enabled
           FROM window_rules ORDER BY priority, id LIMIT ?`,
          [lim],
          lim,
        ),
      };
    }

    if (preset === "incident") {
      if (!incidentId || !Number.isFinite(incidentId)) {
        throw new Error("preset 'incident' requires --incident <id>");
      }
      const id = Math.trunc(incidentId);
      return {
        incident:
          queryRows(db, `SELECT * FROM v_incident_summary WHERE id = ? LIMIT 1`, [id], 1)[0] ?? null,
        marks: queryRows(
          db,
          `SELECT ROUND((m.qpc_us - i.trigger_qpc_us)/1000.0, 1) AS rel_ms, m.name, m.cat, m.detail
           FROM marks m
           JOIN incidents i ON i.id = ? AND m.session_id = i.session_id
            AND m.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
           ORDER BY m.qpc_us ASC LIMIT ?`,
          [id, lim],
          lim,
        ),
        traces: queryRows(
          db,
          `SELECT ROUND((t.qpc_us - i.trigger_qpc_us)/1000.0, 1) AS rel_ms, t.tid, t.level, t.category, t.message
           FROM traces t
           JOIN incidents i ON i.id = ? AND t.session_id = i.session_id
            AND t.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
           ORDER BY t.qpc_us ASC LIMIT ?`,
          [id, lim],
          lim,
        ),
      };
    }

    const sqlMap: Record<string, string> = {
      screens: `SELECT session_id, monitor_index, device_name, x, y, w, h, work_x, work_y, work_w, work_h,
                       dpi, scale_pct, refresh_hz, orientation, is_primary, taskbar_edge, taskbar_px, park_edge
                FROM screens WHERE session_id = (SELECT MAX(session_id) FROM screens)
                ORDER BY monitor_index ASC LIMIT ?`,
      apps: `SELECT hwnd, pid, process_name, exe_path, is_elevated, dpi, style, ex_style,
                    min_w, min_h, max_w, max_h, rule_action
             FROM windows_seen ORDER BY last_seen_qpc DESC LIMIT ?`,
      elevated: `SELECT hwnd, pid, process_name, exe_path, dpi, min_w, min_h, rule_action
                 FROM windows_seen WHERE is_elevated = 1 ORDER BY last_seen_qpc DESC LIMIT ?`,
      crashes: `SELECT id, session_id, created_at_ms, kind, thread_name, location, error_code, hwnd,
                       exe_path, message, SUBSTR(backtrace, 1, 600) AS backtrace_head
                FROM exceptions ORDER BY id DESC LIMIT ?`,
      stalls: `SELECT id, session_id, qpc_us, name, cat, tid, detail
               FROM marks WHERE name IN ('STALL', 'SLOW', 'JANK', 'INVARIANT')
               ORDER BY id DESC LIMIT ?`,
      spans: `SELECT session_id, name, cat, sample_count, min_us, avg_us, max_us
              FROM v_span_stats WHERE session_id = (SELECT MAX(id) FROM sessions)
              ORDER BY max_us DESC LIMIT ?`,
      counters: `SELECT * FROM v_counter_stats ORDER BY session_id DESC LIMIT ?`,
      notes: `SELECT v.*, i.thread_name, i.stall_ms, i.stall_span, s.exit_reason AS session_exit_reason,
                CASE WHEN v.status = 'interrupted' THEN
                    CASE WHEN s.exit_reason IS NULL THEN 'the session ended without a recorded exit (crash or kill)'
                         ELSE 'the session ended (' || s.exit_reason || ') ' ||
                              ROUND((s.ended_at_ms - v.created_at_ms) / 1000.0, 1) || ' s after the trigger' END
                END AS interrupted_by
              FROM v_incident_summary v
              JOIN incidents i ON i.id = v.id
              LEFT JOIN sessions s ON s.id = v.session_id
              ORDER BY v.created_at_ms DESC LIMIT ?`,
      latency: `SELECT video_frame_id, session_id, monitor_index, seq, render_frame_id, flush_to_present_us
                FROM v_frame_latency WHERE flush_to_present_us IS NOT NULL
                ORDER BY flush_to_present_us DESC LIMIT ?`,
      timeline: `SELECT 'exception' AS kind, session_id, qpc_us, kind AS tag, message AS detail FROM exceptions
                 UNION ALL
                 SELECT 'mark' AS kind, session_id, qpc_us, name AS tag, detail FROM marks
                 UNION ALL
                 SELECT 'note' AS kind, session_id, trigger_qpc_us AS qpc_us, slug AS tag, text AS detail FROM notes
                 ORDER BY qpc_us DESC LIMIT ?`,
      flags: `SELECT id, session_id, rule_code, severity, layer, effort_level, process_name, window_hwnd,
                     occurrences, expected_rect_json, actual_rect_json, incident_id, status, detail
              FROM verification_findings ORDER BY id DESC LIMIT ?`,
      sessions: `SELECT id, pid, app_version, is_installed, is_elevated, os_build, cpu_cores,
                        monitor_count, dark_mode, reduced_motion, exit_reason, obs_written, obs_dropped
                 FROM sessions ORDER BY id DESC LIMIT ?`,
    };

    const sql = sqlMap[preset];
    if (!sql) {
      throw new Error(`Unknown preset "${preset}". Run: node scripts/planor.mts q list`);
    }
    const rows = queryRows(db, sql, [lim], lim);
    return { preset, count: rows.length, rows };
  } finally {
    db.close();
  }
}

export function formatDbDigest(root: string, dbPath: string): string[] {
  const doc = runDoctor(root, dbPath);
  const c = doc.counts;
  const lines: string[] = [];
  lines.push(
    `DB: ${doc.db_path} (${doc.size_mb} MB, wal=${doc.wal_mb} MB, integrity=${doc.integrity})`,
  );
  lines.push(
    doc.live_daemon.running
      ? `Daemon: RUNNING pid=${doc.live_daemon.pid} monitors=${doc.live_daemon.monitors} tiles=${doc.live_daemon.tiles} paused=${doc.live_daemon.paused} stalls=${doc.live_daemon.stalls}`
      : `Daemon: not running`,
  );
  lines.push(
    `Counts: sessions=${c.sessions} screens=${c.screens} apps=${c.windows_seen} notes=${c.notes} incidents=${c.incidents} exceptions=${c.exceptions} flags=${c.findings} traces=${c.traces} spans=${c.spans} marks=${c.marks} vf=${c.video_frames}`,
  );
  for (const s of doc.screens) {
    lines.push(
      `  screen[${s.monitor_index}] ${s.device_name} ${s.w}x${s.h}@${s.refresh_hz ?? "?"}Hz ${s.orientation} ${s.scale_pct}% primary=${s.is_primary} taskbar=${s.taskbar_edge}(${s.taskbar_px}px) park=${s.park_edge}`,
    );
  }
  if (doc.recent_exceptions.length > 0) {
    lines.push("Recent exceptions:");
    for (const e of doc.recent_exceptions) {
      lines.push(`  #${e.id} [${e.kind}] ${e.location} (${e.thread_name}): ${e.message}`);
    }
  }
  if (doc.recent_flags.length > 0) {
    lines.push("Recent auto-flagger violations:");
    for (const f of doc.recent_flags) {
      lines.push(
        `  #${f.id} [${f.severity}/${f.layer}] ${f.rule_code} x${f.occurrences} (${f.process_name ?? "?"}) v=${f.app_version ?? "?"} (${f.build_commit ?? "?"}): ${f.detail}`,
      );
    }
  }
  if (doc.recent_notes.length > 0) {
    lines.push("Recent notes/incidents:");
    for (const n of doc.recent_notes) {
      lines.push(`  #${n.id} [${n.kind}] ${n.slug} (${n.status}) v=${n.app_version ?? "?"} (${n.build_commit ?? "?"})`);
    }
  }
  if (doc.recent_stalls.length > 0) {
    lines.push("Recent marks:");
    for (const m of doc.recent_stalls) {
      lines.push(`  ${m.name} [${m.cat}] ${m.detail}`);
    }
  }
  if (doc.worst_spans.length > 0) {
    lines.push("Top spans (by max_us):");
    for (const sp of doc.worst_spans) {
      lines.push(`  ${sp.name} n=${sp.sample_count} min=${sp.min_us}us avg=${sp.avg_us}us max=${sp.max_us}us`);
    }
  }
  return lines;
}
