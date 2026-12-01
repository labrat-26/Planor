//! `run.db`: one SQLite database per verification run, every row on the QPC µs clock.
//!
//! Joins what used to live in separate places — Planor's observation stream (`obs.jsonl`: trace lines, profiler
//! spans, marks, OS/GPU counters, render frames with their placements and stand-ins), the verifier's per-captured-
//! frame results (`frames.jsonl`) and its findings (`verify.json`) — so one query answers "what did Planor decide,
//! what did it draw, what reached the screen, and how long did each step take" for any moment of the run.
//!
//! Tables (all times QPC µs):
//! - `trace(t, tid, line)`, `span(t, dur, name, cat, tid, arg, frame)`, `mark(t, name, cat, tid, detail)`
//! - `counters(t, json)` — the raw sample
//! - `render_frame(frame, t, start, flushed, scene_epoch, dwm_frame, dwm_refresh, dwm_compose, dwm_missed,
//!   dwm_dropped, holes_age_us, retries)` with children `placed(frame, hwnd, x, y, w, h)` and
//!   `proxy(frame, hwnd, x, y, w, h, sx, sy, kind)`
//! - `captured(monitor, seq, present, accumulated, gpu_us, checked, masked, border_zone, wallpaper, unexpected,
//!   hidden, plan_frames, plan_late)` with child `captured_window(monitor, seq, id, pixels, mismatched,
//!   proxy_pixels, proxy_mismatched, counter_lo, counter_hi)`
//! - `finding(kind, monitor, seq, present, window, detail)`
//! - `run(key, value)` — verdict, reasons, notes, obs footer
//! - view `latency`: per captured frame, the newest render frame flushed before it and the gap between them.

use rusqlite::{Connection, params};
use std::path::Path;

const SCHEMA: &str = "
PRAGMA journal_mode = OFF;
PRAGMA synchronous = OFF;
CREATE TABLE trace(t INTEGER, tid INTEGER, line TEXT);
CREATE TABLE span(t INTEGER, dur INTEGER, name TEXT, cat TEXT, tid INTEGER, arg INTEGER, frame INTEGER);
CREATE TABLE mark(t INTEGER, name TEXT, cat TEXT, tid INTEGER, detail TEXT);
CREATE TABLE counters(t INTEGER, json TEXT);
CREATE TABLE render_frame(frame INTEGER PRIMARY KEY, t INTEGER, start INTEGER, flushed INTEGER, scene_epoch INTEGER,
  dwm_frame INTEGER, dwm_refresh INTEGER, dwm_compose INTEGER, dwm_missed INTEGER, dwm_dropped INTEGER,
  holes_age_us INTEGER, retries INTEGER);
CREATE TABLE placed(frame INTEGER, hwnd INTEGER, x INTEGER, y INTEGER, w INTEGER, h INTEGER);
CREATE TABLE proxy(frame INTEGER, hwnd INTEGER, x INTEGER, y INTEGER, w INTEGER, h INTEGER, sx INTEGER, sy INTEGER,
  kind INTEGER);
CREATE TABLE captured(monitor INTEGER, seq INTEGER, present INTEGER, accumulated INTEGER, gpu_us REAL,
  checked INTEGER, masked INTEGER, border_zone INTEGER, wallpaper INTEGER, unexpected INTEGER, hidden INTEGER,
  plan_frames INTEGER, plan_late INTEGER, PRIMARY KEY(monitor, seq));
CREATE TABLE captured_window(monitor INTEGER, seq INTEGER, id INTEGER, pixels INTEGER, mismatched INTEGER,
  proxy_pixels INTEGER, proxy_mismatched INTEGER, counter_lo INTEGER, counter_hi INTEGER);
CREATE TABLE finding(kind TEXT, monitor INTEGER, seq INTEGER, present INTEGER, window INTEGER, detail TEXT);
CREATE TABLE run(key TEXT PRIMARY KEY, value TEXT);
";

const INDEXES: &str = "
CREATE INDEX span_t ON span(t);
CREATE INDEX span_frame ON span(frame);
CREATE INDEX trace_t ON trace(t);
CREATE INDEX rf_flushed ON render_frame(flushed);
CREATE INDEX cap_present ON captured(present);
CREATE VIEW latency AS
  SELECT c.monitor, c.seq, c.present,
    (SELECT r.frame FROM render_frame r WHERE r.flushed <= c.present ORDER BY r.flushed DESC LIMIT 1) AS frame,
    c.present - (SELECT max(r.flushed) FROM render_frame r WHERE r.flushed <= c.present) AS flush_to_present_us
  FROM captured c;
";

fn i(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_u64().map(|u| u as i64))
}

/// Build `<dir>/run.db` from the run's files. Missing files are skipped (a run without `--planor` has no obs).
/// Returns the row count per table.
pub fn build(dir: &Path) -> rusqlite::Result<Vec<(String, i64)>> {
    build_with_obs(dir, None)
}

/// Build `<dir>/run.db`, optionally reading `obs.jsonl` from another path (e.g. a ring dump paired with a daemon obs stream).
pub fn build_with_obs(dir: &Path, obs_path: Option<&Path>) -> rusqlite::Result<Vec<(String, i64)>> {
    let path = dir.join("run.db");
    let _ = std::fs::remove_file(&path);
    let mut db = Connection::open(&path)?;
    db.execute_batch(SCHEMA)?;
    let tx = db.transaction()?;
    let obs_file = obs_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dir.join("obs.jsonl"));
    if let Ok(text) = std::fs::read_to_string(&obs_file) {
        let mut trace = tx.prepare("INSERT INTO trace VALUES(?,?,?)")?;
        let mut span = tx.prepare("INSERT INTO span VALUES(?,?,?,?,?,?,?)")?;
        let mut mark = tx.prepare("INSERT INTO mark VALUES(?,?,?,?,?)")?;
        let mut counters = tx.prepare("INSERT INTO counters VALUES(?,?)")?;
        let mut frame =
            tx.prepare("INSERT OR REPLACE INTO render_frame VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")?;
        let mut placed = tx.prepare("INSERT INTO placed VALUES(?,?,?,?,?,?)")?;
        let mut proxy = tx.prepare("INSERT INTO proxy VALUES(?,?,?,?,?,?,?,?,?)")?;
        let mut run = tx.prepare("INSERT OR REPLACE INTO run VALUES(?,?)")?;
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let t = i(&v["t"]);
            match v["k"].as_str().unwrap_or("") {
                "trace" => {
                    trace.execute(params![t, i(&v["tid"]), v["line"].as_str()])?;
                }
                "span" => {
                    span.execute(params![
                        t,
                        i(&v["dur"]),
                        v["name"].as_str(),
                        v["cat"].as_str(),
                        i(&v["tid"]),
                        i(&v["arg"]),
                        i(&v["frame"])
                    ])?;
                }
                "mark" => {
                    mark.execute(params![
                        t,
                        v["name"].as_str(),
                        v["cat"].as_str(),
                        i(&v["tid"]),
                        v["detail"].as_str()
                    ])?;
                }
                "counters" => {
                    counters.execute(params![t, v["sample"].to_string()])?;
                }
                "frame" => {
                    let f = i(&v["frame"]);
                    frame.execute(params![
                        f,
                        t,
                        i(&v["start"]),
                        i(&v["flushed"]),
                        i(&v["scene_epoch"]),
                        i(&v["dwm_frame"]),
                        i(&v["dwm_refresh"]),
                        i(&v["dwm_compose_qpc_us"]),
                        i(&v["dwm_missed"]),
                        i(&v["dwm_dropped"]),
                        i(&v["holes_age_us"]),
                        i(&v["retries"])
                    ])?;
                    for p in v["placed"].as_array().into_iter().flatten() {
                        let g = |k: usize| i(&p[k]);
                        placed.execute(params![f, g(0), g(1), g(2), g(3), g(4)])?;
                    }
                    for p in v["proxies"].as_array().into_iter().flatten() {
                        let g = |k: usize| i(&p[k]);
                        proxy.execute(params![
                            f,
                            g(0),
                            g(1),
                            g(2),
                            g(3),
                            g(4),
                            g(5),
                            g(6),
                            g(7)
                        ])?;
                    }
                }
                "obs.start" | "obs.end" => {
                    run.execute(params![v["k"].as_str(), v.to_string()])?;
                }
                _ => {}
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("frames.jsonl")) {
        let mut cap =
            tx.prepare("INSERT OR REPLACE INTO captured VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
        let mut win = tx.prepare("INSERT INTO captured_window VALUES(?,?,?,?,?,?,?,?,?)")?;
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let a = &v["agg"];
            let (m, s) = (i(&v["monitor"]), i(&v["seq"]));
            cap.execute(params![
                m,
                s,
                i(&v["present_us"]),
                i(&v["accumulated"]),
                v["gpu_us"].as_f64(),
                i(&a["checked"]),
                i(&a["masked"]),
                i(&a["border_zone"]),
                i(&a["wallpaper"]),
                i(&a["unexpected"]),
                i(&a["hidden"]),
                i(&v["plan_frames"]),
                v["plan_late"].as_bool().map(i64::from)
            ])?;
            for w in a["windows"].as_array().into_iter().flatten() {
                win.execute(params![
                    m,
                    s,
                    i(&w["id"]),
                    i(&w["pixels"]),
                    i(&w["mismatched"]),
                    i(&w["proxy_pixels"]),
                    i(&w["proxy_mismatched"]),
                    i(&w["counter"][0]),
                    i(&w["counter"][1])
                ])?;
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("verify.json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let mut f = tx.prepare("INSERT INTO finding VALUES(?,?,?,?,?,?)")?;
        for x in v["findings"].as_array().into_iter().flatten() {
            f.execute(params![
                x["kind"].as_str(),
                i(&x["monitor"]),
                i(&x["seq"]),
                i(&x["present_us"]),
                i(&x["window"]),
                x["detail"].as_str()
            ])?;
        }
        let mut run = tx.prepare("INSERT OR REPLACE INTO run VALUES(?,?)")?;
        for key in [
            "verdict",
            "reasons",
            "notes",
            "certified_share",
            "monitors",
            "findings_by_kind",
        ] {
            let val = &v[key];
            let s = val
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| val.to_string());
            run.execute(params![key, s])?;
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("watch.json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let mut f = tx.prepare("INSERT INTO finding VALUES(?,?,?,?,?,?)")?;
        for x in v["checks"].as_array().into_iter().flatten() {
            if x["verdict"].as_str() == Some("pass") {
                continue;
            }
            f.execute(params![
                x["kind"].as_str(),
                i(&x["monitor"]),
                None::<i64>,
                i(&x["time_ms"]).map(|ms| ms * 1000),
                None::<i64>,
                x["detail"].as_str()
            ])?;
        }
        let mut run = tx.prepare("INSERT OR REPLACE INTO run VALUES(?,?)")?;
        for key in ["verdict", "summary", "notes"] {
            let val = &v[key];
            if !val.is_null() {
                let s = val
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| val.to_string());
                run.execute(params![key, s])?;
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("events.jsonl")) {
        let mut mark = tx.prepare("INSERT INTO mark VALUES(?,?,?,?,?)")?;
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if v["kind"].as_str() == Some("mark") {
                let t = i(&v["t"]).or_else(|| i(&v["t_qpc_us"]));
                mark.execute(params![
                    t,
                    v["text"].as_str(),
                    v["source"].as_str().unwrap_or("rec"),
                    None::<i64>,
                    None::<&str>
                ])?;
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("meta.json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let mut run = tx.prepare("INSERT OR REPLACE INTO run VALUES(?,?)")?;
        for key in ["qpc_start_us", "qpc_end_us", "stop_reason"] {
            let val = &v[key];
            if !val.is_null() {
                let s = val
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| val.to_string());
                run.execute(params![key, s])?;
            }
        }
    }
    tx.commit()?;
    db.execute_batch(INDEXES)?;
    let mut counts = Vec::new();
    for t in [
        "trace",
        "span",
        "mark",
        "counters",
        "render_frame",
        "placed",
        "proxy",
        "captured",
        "captured_window",
        "finding",
    ] {
        let n: i64 = db.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))?;
        counts.push((t.to_string(), n));
    }
    Ok(counts)
}

/// Join flagged findings in `<dir>/run.db` against QPC spans and render-frame latency within `+/- window_ms`.
/// Replaces `scripts/correlate.ps1` using the unified QPC clock in `run.db`.
pub fn correlate_report(
    dir: &Path,
    window_ms: i64,
    max_lines: usize,
) -> rusqlite::Result<Vec<String>> {
    let db_path = dir.join("run.db");
    if !db_path.is_file() {
        build(dir)?;
    }
    let db = Connection::open(&db_path)?;
    let total_spans: i64 = db.query_row("SELECT count(*) FROM span", [], |r| r.get(0))?;
    let total_findings: i64 = db.query_row("SELECT count(*) FROM finding", [], |r| r.get(0))?;
    let verdict: String = db
        .query_row("SELECT value FROM run WHERE key = 'verdict'", [], |r| {
            r.get(0)
        })
        .unwrap_or_else(|_| "unknown".into());
    if total_findings == 0 {
        return Ok(vec![format!(
            "CORRELATE ok: 0 findings in {} (verdict={verdict}, {total_spans} span(s))",
            db_path.display()
        )]);
    }
    let win_us = window_ms.max(1) * 1000;
    let mut out = vec![format!(
        "CORRELATE {total_findings} finding(s) | verdict={verdict} | {total_spans} span(s) | win=+/-{window_ms}ms"
    )];
    let mut stmt = db.prepare(
        "SELECT f.kind, COALESCE(f.monitor, -1), f.seq, f.present, COALESCE(f.detail, ''),
                l.frame, l.flush_to_present_us
         FROM finding f
         LEFT JOIN latency l ON l.monitor = f.monitor AND l.seq = f.seq
         ORDER BY f.rowid
         LIMIT 12",
    )?;
    let mut span_stmt = db.prepare(
        "SELECT name, dur FROM span
         WHERE t <= ?1 + ?2 AND (t + COALESCE(dur, 0)) >= ?1 - ?2
         ORDER BY COALESCE(dur, 0) DESC
         LIMIT 3",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?,
        ))
    })?;
    for (idx, row) in rows.enumerate() {
        if out.len() >= max_lines {
            break;
        }
        let (kind, mon, seq, present, detail, frame, gap_us) = row?;
        let spans_str = if let Some(t) = present {
            let hits: Vec<String> = span_stmt
                .query_map(params![t, win_us], |r| {
                    let name: String = r.get(0)?;
                    let dur: Option<i64> = r.get(1)?;
                    Ok(match dur {
                        Some(d) => format!("{name}({:.1}ms)", d as f64 / 1000.0),
                        None => format!("{name}!"),
                    })
                })?
                .filter_map(Result::ok)
                .collect();
            if hits.is_empty() {
                "<none>".into()
            } else {
                hits.join(", ")
            }
        } else {
            "<no-qpc>".into()
        };
        let lat = match (frame, gap_us) {
            (Some(f), Some(g)) => format!(" f={f} gap={:.1}ms", g as f64 / 1000.0),
            _ => String::new(),
        };
        let seq_s = seq.map(|s| format!(" seq={s}")).unwrap_or_default();
        let short_detail: String = detail.chars().take(80).collect();
        out.push(format!(
            "#{idx} {kind} mon{mon}{seq_s}{lat} | spans: {spans_str} | {short_detail}"
        ));
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_joins_on_the_qpc_clock() {
        let dir = std::env::temp_dir().join(format!("planor-rundb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("obs.jsonl"),
            [
                r#"{"k":"obs.start","t":1}"#,
                r#"{"k":"trace","t":100,"tid":1,"line":"EXPECT id=1"}"#,
                r#"{"k":"span","t":110,"dur":500,"name":"render.scene","cat":"render","tid":1,"arg":0,"frame":7}"#,
                r#"{"k":"frame","t":900,"frame":7,"scene_epoch":2,"start":100,"flushed":900,"dwm_frame":1,"dwm_refresh":1,"dwm_compose_qpc_us":950,"dwm_missed":0,"dwm_dropped":0,"placed":[[5,0,0,10,10]],"proxies":[[5,0,0,10,10,0,0,1]],"holes":[],"holes_age_us":0,"retries":0}"#,
                r#"{"k":"tick","t":1000}"#,
                "not json",
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("frames.jsonl"),
            r#"{"monitor":0,"seq":3,"present_us":1500,"accumulated":1,"gpu_us":800.0,"plan_frames":1,"plan_late":false,"agg":{"checked":10,"masked":0,"border_zone":0,"wallpaper":0,"unexpected":0,"hidden":0,"windows":[{"id":1,"pixels":10,"mismatched":0,"proxy_pixels":10,"proxy_mismatched":0,"counter":[4,4]}]}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("verify.json"),
            r#"{"verdict":"pass","reasons":[],"notes":[],"findings":[{"kind":"x","monitor":0,"seq":3,"present_us":1500,"window":1,"detail":"d"}]}"#,
        )
        .unwrap();
        let counts = build(&dir).unwrap();
        let get = |t: &str| counts.iter().find(|(k, _)| k == t).unwrap().1;
        assert_eq!((get("trace"), get("span"), get("render_frame")), (1, 1, 1));
        assert_eq!(
            (get("placed"), get("proxy"), get("captured"), get("finding")),
            (1, 1, 1, 1)
        );
        let db = Connection::open(dir.join("run.db")).unwrap();
        let (frame, gap): (i64, i64) = db
            .query_row(
                "SELECT frame, flush_to_present_us FROM latency WHERE seq = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((frame, gap), (7, 600));
        let spans: i64 = db
            .query_row(
                "SELECT count(*) FROM span s JOIN latency l ON s.frame = l.frame WHERE l.seq = 3",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            spans, 1,
            "a captured frame joins to the spans of the render frame it shows"
        );
        let verdict: String = db
            .query_row("SELECT value FROM run WHERE key = 'verdict'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(verdict, "pass");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn correlates_findings_and_ingests_ring_and_watch() {
        let dir = std::env::temp_dir().join(format!("planor-rundb-corr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let obs = dir.join("ext-obs.jsonl");
        std::fs::write(
            &obs,
            r#"{"k":"span","t":1400,"dur":300,"name":"render.scene","cat":"render","tid":1,"arg":0,"frame":7}
{"k":"frame","t":1200,"frame":7,"scene_epoch":1,"start":1100,"flushed":1200,"dwm_frame":1,"dwm_refresh":1,"dwm_compose_qpc_us":1250,"dwm_missed":0,"dwm_dropped":0,"placed":[],"proxies":[],"holes":[],"holes_age_us":0,"retries":0}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("frames.jsonl"),
            r#"{"monitor":0,"seq":4,"present_us":1500,"accumulated":1,"gpu_us":500.0,"plan_frames":1,"plan_late":false,"agg":{"checked":10,"masked":0,"border_zone":0,"wallpaper":0,"unexpected":0,"hidden":0,"windows":[]}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("verify.json"),
            r#"{"verdict":"fail","reasons":["off_plan"],"notes":[],"findings":[{"kind":"off_plan","monitor":0,"seq":4,"present_us":1500,"window":1,"detail":"shifted 2px"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("events.jsonl"),
            r#"{"kind":"mark","text":"dump: stall","source":"ring-dump","t":1450}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("meta.json"),
            r#"{"qpc_start_us":1000,"qpc_end_us":2000,"stop_reason":"stall"}"#,
        )
        .unwrap();
        let counts = build_with_obs(&dir, Some(&obs)).unwrap();
        let get = |t: &str| counts.iter().find(|(k, _)| k == t).unwrap().1;
        assert_eq!(get("mark"), 1);
        assert_eq!(get("finding"), 1);
        let lines = correlate_report(&dir, 50, 25).unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("off_plan"), "{lines:?}");
        assert!(lines[1].contains("render.scene(0.3ms)"), "{lines:?}");
        assert!(lines[1].contains("f=7 gap=0.3ms"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
