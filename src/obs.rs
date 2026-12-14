//! One observation stream for verification runs (docs/VISUAL_VERIFICATION_PLAN.md, section 6).
//!
//! While a run is active (`planor obs start <dir>`), every observation Planor makes goes to `<dir>/obs.jsonl`
//! on the QPC microsecond clock the recorder uses: trace lines, profiler spans, counter samples, one `frame` per
//! render frame (with `frame_id`, its spans carry the same id) and the holes it painted around. Nothing is
//! sampled away. The queue is bounded; a record that does not fit is **counted**, never silently lost, and the
//! run's `obs.end` record carries `dropped`. The verifier marks a run with `dropped > 0` unverified.
//!
//! Outside a run every entry point is a single relaxed atomic load.

use crossbeam_queue::ArrayQueue;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Records held between writer wake-ups. The writer drains every 5 ms; at the measured peak (a touchpad flood:
/// ~2,000 spans/s plus trace lines) 64 Ki records is several seconds of headroom.
const QUEUE_CAP: usize = 65_536;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static EMITTED: AtomicU64 = AtomicU64::new(0);
static FRAME_ID: AtomicU64 = AtomicU64::new(0);
const RECENT_TRACE_CAP: usize = 4_096;

static QUEUE: OnceLock<ArrayQueue<Record>> = OnceLock::new();
static RECENT_TRACES: OnceLock<Mutex<std::collections::VecDeque<(i64, u32, String)>>> =
    OnceLock::new();
static RUN: Mutex<Option<Run>> = Mutex::new(None);

struct Run {
    dir: PathBuf,
    stop: std::sync::Arc<AtomicBool>,
    writer: std::thread::JoinHandle<std::io::Result<u64>>,
    started_qpc_us: i64,
}

/// One observation. Serialised with `{"k": <kind>, ...}`.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum Record {
    /// A diag trace line on the QPC microsecond clock.
    Trace { t: i64, tid: u32, line: String },
    /// A profiler span. `frame` is the render frame it belongs to (0: not frame-bound).
    Span {
        t: i64,
        dur: u64,
        name: &'static str,
        cat: &'static str,
        tid: u32,
        arg: u64,
        frame: u64,
    },
    /// An instant marker (SLOW, INVARIANT, STALL, JANK).
    Mark {
        t: i64,
        name: &'static str,
        cat: &'static str,
        tid: u32,
        detail: String,
    },
    /// Process + GPU + compositor counters.
    Counters { t: i64, sample: serde_json::Value },
    /// One overlay render frame: what was drawn and when it was handed to DWM.
    Frame(FrameRecord),
}

/// A stand-in drawn for a window this frame: `(hwnd, screen x, y, w, h, source x, y, kind)`.
pub type ProxyRecord = (isize, i32, i32, i32, i32, i32, i32, u8);
/// An overlay border drawn this frame: `(x, y, w, h, clip_x, clip_y, clip_w, clip_h, color_rgb, solid_w_px, radius_px)`.
pub type BorderRecord = (i32, i32, i32, i32, i32, i32, i32, i32, u32, u8, u8);

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct FrameRecord {
    pub t: i64,
    pub frame: u64,
    pub scene_epoch: u64,
    /// QPC µs when the frame's work started and when DwmFlush returned.
    pub start: i64,
    pub flushed: i64,
    /// DWM composition counters read right after the flush (`DwmGetCompositionTimingInfo`).
    pub dwm_frame: u64,
    pub dwm_refresh: u64,
    pub dwm_compose_qpc_us: i64,
    pub dwm_missed: u64,
    pub dwm_dropped: u64,
    /// Every window Planor placed or kept for this frame: (hwnd, x, y, w, h).
    pub placed: Vec<(isize, i32, i32, i32, i32)>,
    /// Stand-ins Planor drew for windows this frame: (hwnd, screen x, y, w, h, source x, y, kind) where kind 0 = DWM
    /// thumbnail, 1 = captured picture. The screen pixel (x + i, y + j) shows source pixel (sx + i, sy + j) of the window.
    pub proxies: Vec<ProxyRecord>,
    /// Hole rects the overlay masked out this frame (screen coordinates), with their age in µs.
    pub holes: Vec<(i32, i32, i32, i32)>,
    pub holes_age_us: i64,
    pub retries: u32,
    /// Borders drawn on the overlay this frame (desktop coordinates):
    /// `(x, y, w, h, clip_x, clip_y, clip_w, clip_h, color_rgb, solid_w_px, radius_px)`.
    pub borders: Vec<BorderRecord>,
}

#[inline]
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// True when render frames should be collected either for an active obs.jsonl run
/// or for SQLite `render_frames` persistence.
#[inline]
pub fn frames_active() -> bool {
    active() || (crate::db::writer_is_active() && crate::db::current_diag().eff_render_frames())
}

fn queue() -> &'static ArrayQueue<Record> {
    QUEUE.get_or_init(|| ArrayQueue::new(QUEUE_CAP))
}

#[inline]
pub fn emit(r: Record) {
    if let Record::Frame(ref f) = r
        && crate::db::writer_is_active()
        && crate::db::current_diag().eff_render_frames()
    {
        crate::db::emit(crate::db::DbEvent::RenderFrame(f.clone()));
    }
    if !active() {
        return;
    }
    EMITTED.fetch_add(1, Ordering::Relaxed);
    if queue().push(r).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// The current render frame id (0 before the first frame of a run).
#[inline]
pub fn frame_id() -> u64 {
    FRAME_ID.load(Ordering::Relaxed)
}

/// Start a new render frame; spans recorded on the render thread until the next call carry this id.
pub fn next_frame() -> u64 {
    FRAME_ID.fetch_add(1, Ordering::Relaxed) + 1
}

pub fn now_us() -> i64 {
    crate::perf::qpc_us()
}

fn recent_traces_ring() -> &'static Mutex<std::collections::VecDeque<(i64, u32, String)>> {
    RECENT_TRACES.get_or_init(|| Mutex::new(std::collections::VecDeque::with_capacity(512)))
}

pub fn trace(line: &str) {
    let t = now_us();
    let tid = crate::perf::current_tid();
    if let Ok(mut ring) = recent_traces_ring().lock() {
        if ring.len() == RECENT_TRACE_CAP {
            ring.pop_front();
        }
        ring.push_back((t, tid, line.to_string()));
    }
    if crate::db::writer_is_active() && crate::db::current_diag().eff_traces() {
        crate::db::emit(crate::db::DbEvent::Trace {
            qpc_us: t,
            tid,
            level: "info",
            category: "diag",
            message: line.to_string(),
        });
    }
    if active() {
        emit(Record::Trace {
            t,
            tid,
            line: line.to_string(),
        });
    }
}

/// Return recent trace lines (from the in-memory ring) at or after `cutoff_qpc_us`, capped to the
/// newest `max_lines`. Used when writing diagnostic bundles (`obs.jsonl`) without a `trace.log`.
pub fn recent_traces(cutoff_qpc_us: Option<i64>, max_lines: usize) -> Vec<(i64, u32, String)> {
    let Ok(ring) = recent_traces_ring().lock() else {
        return Vec::new();
    };
    let mut out: Vec<(i64, u32, String)> = ring
        .iter()
        .filter(|(t, _, _)| cutoff_qpc_us.is_none_or(|c| *t >= c))
        .cloned()
        .collect();
    if out.len() > max_lines {
        out.drain(..out.len() - max_lines);
    }
    out
}

#[derive(Serialize)]
struct Header<'a> {
    k: &'static str,
    t: i64,
    qpc_frequency: i64,
    pid: u32,
    exe: String,
    dir: &'a Path,
    queue_cap: usize,
}

#[derive(Serialize)]
struct Footer {
    k: &'static str,
    t: i64,
    /// Records offered to the stream during the run; always `written + dropped`.
    emitted: u64,
    written: u64,
    dropped: u64,
    /// Time the writer spent serialising and writing, µs (the stream's own cost).
    writer_busy_us: u64,
    frames: u64,
}

/// Start a run writing to `dir/obs.jsonl`. Fails if a run is already active.
pub fn start(dir: &Path) -> std::io::Result<String> {
    let mut run = RUN.lock().unwrap_or_else(|e| e.into_inner());
    if run.is_some() {
        return Err(std::io::Error::other(
            "an observation run is already active",
        ));
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join("obs.jsonl");
    let mut file = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&path)?);
    let t = now_us();
    serde_json::to_writer(
        &mut file,
        &Header {
            k: "obs.start",
            t,
            qpc_frequency: crate::perf::qpc_frequency(),
            pid: std::process::id(),
            exe: std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            dir,
            queue_cap: QUEUE_CAP,
        },
    )?;
    file.write_all(b"\n")?;
    file.flush()?;
    while queue().pop().is_some() {}
    DROPPED.store(0, Ordering::Relaxed);
    WRITTEN.store(0, Ordering::Relaxed);
    EMITTED.store(0, Ordering::Relaxed);
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let start_frame = frame_id();
    let writer = std::thread::Builder::new()
        .name("planor-obs".into())
        .spawn(move || {
            crate::perf::register_thread("obs");
            let mut busy_us = 0u64;
            loop {
                let done = s2.load(Ordering::Acquire);
                let t0 = now_us();
                let mut n = 0u64;
                while let Some(r) = queue().pop() {
                    serde_json::to_writer(&mut file, &r)?;
                    file.write_all(b"\n")?;
                    n += 1;
                }
                if n > 0 {
                    WRITTEN.fetch_add(n, Ordering::Relaxed);
                }
                // Heartbeat: everything stamped before `t0` and queued by then is now in the file, so a live reader
                // (`planor-rec verify`) knows how far the stream is complete even while Planor is idle.
                serde_json::to_writer(&mut file, &serde_json::json!({"k": "tick", "t": t0}))?;
                file.write_all(b"\n")?;
                file.flush()?;
                busy_us += (now_us() - t0).max(0) as u64;
                if done {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let footer = Footer {
                k: "obs.end",
                t: now_us(),
                emitted: EMITTED.load(Ordering::Relaxed),
                written: WRITTEN.load(Ordering::Relaxed),
                dropped: DROPPED.load(Ordering::Relaxed),
                writer_busy_us: busy_us,
                frames: frame_id().saturating_sub(start_frame),
            };
            serde_json::to_writer(&mut file, &footer)?;
            file.write_all(b"\n")?;
            file.flush()?;
            Ok(footer.dropped)
        })?;
    ACTIVE.store(true, Ordering::Release);
    *run = Some(Run {
        dir: dir.to_path_buf(),
        stop,
        writer,
        started_qpc_us: t,
    });
    Ok(serde_json::json!({"started": path, "qpc_us": t}).to_string())
}

/// Stop the active run, flush everything queued and write the footer. Returns a JSON summary.
pub fn stop() -> std::io::Result<String> {
    let run = RUN.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(run) = run else {
        return Err(std::io::Error::other("no observation run is active"));
    };
    ACTIVE.store(false, Ordering::Release);
    run.stop.store(true, Ordering::Release);
    let dropped = run
        .writer
        .join()
        .map_err(|_| std::io::Error::other("obs writer panicked"))??;
    Ok(serde_json::json!({
        "stopped": run.dir.join("obs.jsonl"),
        "written": WRITTEN.load(Ordering::Relaxed),
        "dropped": dropped,
        "seconds": (now_us() - run.started_qpc_us) as f64 / 1e6,
    })
    .to_string())
}

pub fn status() -> String {
    let run = RUN.lock().unwrap_or_else(|e| e.into_inner());
    serde_json::json!({
        "active": active(),
        "dir": run.as_ref().map(|r| r.dir.clone()),
        "written": WRITTEN.load(Ordering::Relaxed),
        "dropped": DROPPED.load(Ordering::Relaxed),
        "queued": queue().len(),
        "frame_id": frame_id(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test drives the whole lifecycle: the stream is process-global.
    #[test]
    fn run_lifecycle_writes_header_records_footer_and_counts_drops() {
        let dir = std::env::temp_dir().join(format!("planor-obs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        emit(Record::Trace {
            t: 1,
            tid: 1,
            line: "before".into(),
        }); // inactive: ignored
        assert!(start(&dir).is_ok());
        assert!(start(&dir).is_err(), "a second run must be refused");
        let f = next_frame();
        trace("EXPECT id=1 rect=0,0,10,10");
        emit(Record::Span {
            t: 5,
            dur: 7,
            name: "render.draw",
            cat: "render",
            tid: 2,
            arg: 0,
            frame: f,
        });
        emit(Record::Frame(FrameRecord {
            t: 9,
            frame: f,
            placed: vec![(1, 0, 0, 10, 10)],
            ..Default::default()
        }));
        // Overfill the queue faster than the writer can drain: drops must be counted, not hidden.
        for i in 0..(QUEUE_CAP * 3) {
            emit(Record::Mark {
                t: i as i64,
                name: "flood",
                cat: "test",
                tid: 0,
                detail: String::new(),
            });
        }
        let summary: serde_json::Value = serde_json::from_str(&stop().unwrap()).unwrap();
        assert!(stop().is_err());
        let text = std::fs::read_to_string(dir.join("obs.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["k"], "obs.start");
        let last = lines.last().unwrap();
        assert_eq!(last["k"], "obs.end");
        assert!(!text.contains("\"before\""));
        assert!(text.contains("EXPECT id=1"));
        assert!(lines.iter().any(|l| l["k"] == "frame" && l["frame"] == f));
        assert!(lines.iter().any(|l| l["k"] == "span" && l["frame"] == f));
        let written = last["written"].as_u64().unwrap();
        let dropped = last["dropped"].as_u64().unwrap();
        // Other tests in this process may emit spans while the run is active: compare with what the stream counted.
        let emitted = last["emitted"].as_u64().unwrap();
        assert!(emitted >= 3 + (QUEUE_CAP * 3) as u64);
        assert_eq!(
            written + dropped,
            emitted,
            "every record is either written or counted"
        );
        assert!(dropped > 0, "the flood must overflow the queue");
        // Header + footer + written records; the writer's heartbeat ticks are not records.
        let records = lines.iter().filter(|l| l["k"] != "tick").count() as u64;
        assert_eq!(records, written + 2);
        assert!(
            lines.iter().any(|l| l["k"] == "tick"),
            "the writer emits heartbeats"
        );
        assert_eq!(summary["dropped"].as_u64().unwrap(), dropped);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
