//! Offline analysis: decode the video with FFmpeg, walk it against `frames-*.csv`, the OS window
//! snapshots and Planor's EXPECT trace, and write `report.json`, `report.md` and `suspects/`.
//!
//! Pixel maths only. The analyzer never calls an LLM.

use crate::{
    capture::{self, MonitorInfo},
    config::{BORDER_COLOURS, Config},
    events::OsWindow,
    image::{self, Image, Interior},
    record::{self, AudioMeta, CaptureStats, HotkeyStatus, Meta},
    timeline::FrameState,
    trace::{self, Trace},
    util::{self, Rect},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

// ---- Report types ------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Unmeasurable,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Unmeasurable => "unmeasurable",
        }
    }
    fn severity(self) -> u8 {
        match self {
            Verdict::Fail => 2,
            Verdict::Unmeasurable => 1,
            Verdict::Pass => 0,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub id: u64,
    pub kind: String,
    pub verdict: String,
    pub monitor: u32,
    pub hwnd: Option<i64>,
    pub frame_index: Option<usize>,
    pub time_qpc_us: i64,
    pub time_ms: i64,
    pub expected: Option<Rect>,
    pub reported: Option<Rect>,
    pub measured: Option<Rect>,
    pub diff_expected_reported_px: Option<i32>,
    pub diff_expected_measured_px: Option<i32>,
    pub diff_reported_measured_px: Option<i32>,
    pub detail: String,
    pub note: Option<String>,
    pub suspect: Option<String>,
    /// Length of a stretch (a lost capture) in ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Lag: ms from Planor's EXPECT line to the first frame showing the window at its target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival_ms: Option<i64>,
    /// Lag: ms the window was late relative to the end of the configured animation (negative: early).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub late_ms: Option<i64>,
    #[serde(skip)]
    severity: u8,
}

#[derive(Clone, Debug, Serialize)]
pub struct Suspect {
    pub check_id: u64,
    pub monitor: u32,
    pub frame_index: Option<usize>,
    pub time_qpc_us: i64,
    pub time_ms: i64,
    pub kind: String,
    pub verdict: String,
    pub detail: String,
    pub note: Option<String>,
    pub expected: Option<Rect>,
    pub measured: Option<Rect>,
    pub crop: Option<String>,
    pub monitor_png: Option<String>,
    #[serde(default)]
    pub nearby_events: Vec<Value>,
}

#[derive(Serialize)]
struct Summary {
    checks: usize,
    fail: usize,
    unmeasurable: usize,
    pass: usize,
    suspects: usize,
}

#[derive(Serialize)]
struct RecordingInfo {
    dir: String,
    started_utc: String,
    fps: u32,
    qpc_frequency: i64,
    monitors: Vec<MonitorInfo>,
    trace: Option<String>,
    trace_lines: usize,
    trace_expectations: usize,
    config: Option<String>,
    /// Monitors with no Planor EXPECT/PLACE rectangles, analyzed against OS rectangles only (only when
    /// the trace has no EXPECT lines at all).
    os_fallback_monitors: Vec<u32>,
    /// Monitors where Planor has no tiles while the trace has EXPECT lines for other monitors: no position
    /// or border check is made there (Planor claims nothing there); black/frozen/pacing/capture still run.
    monitors_without_planor_tiles: Vec<u32>,
    analysis_version: String,
    /// Where the microphone file sits on the recorder's clock (a dictated note can be lined up with frames).
    audio: Option<AudioMeta>,
    capture: Vec<CaptureStats>,
    hotkeys: Vec<HotkeyStatus>,
    stop_reason: Option<String>,
    /// Per monitor: audio start minus that monitor's first video frame, in ms (positive: the audio
    /// starts after the first frame). A spoken note at audio time `a` ms is at video time `a + offset`.
    audio_offsets_to_first_frame_ms: Vec<AudioOffset>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct AudioOffset {
    pub monitor: u32,
    pub first_frame_qpc_us: i64,
    pub offset_ms: i64,
}

/// Audio start relative to each monitor's first video frame.
pub fn audio_offsets(audio: &AudioMeta, first_frames: &[(u32, i64)]) -> Vec<AudioOffset> {
    first_frames
        .iter()
        .map(|&(monitor, first)| AudioOffset {
            monitor,
            first_frame_qpc_us: first,
            offset_ms: (audio.start_qpc_us - first) / 1000,
        })
        .collect()
}

#[derive(Serialize)]
struct Report {
    recording: RecordingInfo,
    summary: Summary,
    checks: Vec<Check>,
    suspects: Vec<Suspect>,
}

// ---- Inputs ------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FrameRow {
    pub present_us: i64,
    pub state: FrameState,
    /// Recorder delay that is inside `present_us` (see `timeline::Row::rotate_stall_us`); 0 when not recorded.
    pub rotate_stall_us: i64,
}

#[derive(Clone, Debug)]
struct OsSnapshot {
    t_us: i64,
    windows: Vec<OsWindow>,
}

#[derive(Clone, Debug)]
struct Recording {
    meta: Meta,
    trace: Trace,
    trace_path: Option<PathBuf>,
    events: Vec<Value>,
    os: Vec<OsSnapshot>,
    marks: Vec<(i64, String)>,
    notes: Vec<trace::Note>,
    config: Config,
    dir: PathBuf,
}

fn load_events(path: &Path) -> util::anyhow_lite::Result<Vec<Value>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| util::fmt_err(format!("reading {}: {e}", path.display())))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v.get("t").and_then(|t| t.as_i64()).is_some()
        {
            out.push(v);
        }
    }
    out.sort_by_key(|v| v["t"].as_i64().unwrap_or(0));
    Ok(out)
}

fn extract_os(events: &[Value]) -> Vec<OsSnapshot> {
    let mut out = Vec::new();
    for e in events {
        if e.get("kind").and_then(|k| k.as_str()) != Some("os") {
            continue;
        }
        let Some(t_us) = e.get("t").and_then(|t| t.as_i64()) else {
            continue;
        };
        let windows = e
            .get("windows")
            .and_then(|w| w.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|w| serde_json::from_value::<OsWindow>(w.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        out.push(OsSnapshot { t_us, windows });
    }
    out.sort_by_key(|s| s.t_us);
    out
}

fn extract_marks(events: &[Value]) -> Vec<(i64, String)> {
    events
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("mark"))
        .filter_map(|e| {
            Some((
                e.get("t")?.as_i64()?,
                e.get("text")?.as_str().unwrap_or("mark").to_string(),
            ))
        })
        .collect()
}

fn load_frames(path: &Path) -> util::anyhow_lite::Result<Vec<FrameRow>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| util::fmt_err(format!("reading {}: {e}", path.display())))?;
    let out = parse_frame_rows(&text)?;
    if out.is_empty() {
        return util::anyhow_lite::err(format!("{} has no frames", path.display()));
    }
    Ok(out)
}

/// The rows of a `frames-N.csv` file. Older recordings lack the `state` and `rotate_stall_us` columns.
fn parse_frame_rows(text: &str) -> util::anyhow_lite::Result<Vec<FrameRow>> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || (i == 0 && line.starts_with("index")) {
            continue;
        }
        let mut parts = line.split(',');
        let _index = parts.next();
        let present: i64 = parts
            .next()
            .and_then(|v| v.trim().parse().ok())
            .ok_or_else(|| util::fmt_err(format!("bad frames csv line: {line}")))?;
        let _changed = parts.next().map(|v| v.trim() == "1").unwrap_or(false);
        // Older recordings have no `state` column; every row is then a healthy frame.
        let state = parts
            .next()
            .map(FrameState::parse)
            .unwrap_or(FrameState::Ok);
        let rotate_stall_us = parts
            .next()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        out.push(FrameRow {
            present_us: present,
            state,
            rotate_stall_us,
        });
    }
    Ok(out)
}

/// Lag limit of one move: `lag_ms`, widened by the recorder's own delay on the frame that showed the window at its
/// target. That frame's timestamp is taken after its rotation (a rotated monitor's frame costs 20 to 70 ms of
/// recorder CPU), so the real arrival can be that much earlier than measured. `stall_us` is zero for an unrotated
/// monitor, so only rotated monitors get the wider limit.
pub fn lag_limit_us(lag_ms: i64, stall_us: i64) -> i64 {
    lag_ms * 1000 + stall_us.max(0)
}

// ---- Expectation timeline ----------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Exp {
    hwnd: i64,
    rect: Rect,
    kind: String,
    hidden: bool,
    t_us: i64,
    animate_ms: u64,
    settle_us: i64,
    end_us: i64,
    /// The rectangle was already live when recording started (from a trace line older than the
    /// first frame); lag must not be measured for it.
    clamped: bool,
    /// First scene after a daemon start (see `trace::Expectation::startup`).
    startup: bool,
    /// Finger-driven scene (`trace::Expectation::live`): never lag-tracked.
    live: bool,
    /// Planor traced `cover=1`: a placeholder cover is up (see `trace::Expectation::cover`).
    cover: bool,
}

fn monitor_index_of(monitors: &[MonitorInfo], rect: Rect) -> Option<usize> {
    capture::monitor_of(monitors, rect)
}

fn merge_expectations(
    all: &[trace::Expectation],
    monitors: &[MonitorInfo],
    start_us: i64,
    end_us: i64,
    cfg: &Config,
) -> Vec<Exp> {
    let mut out: Vec<Exp> = Vec::new();
    let mut last: HashMap<i64, usize> = HashMap::new();
    let has_expect = all.iter().any(|e| e.kind != "place");
    // The windows each numbered scene lists. A scene is the complete tile list, so a window that was live and
    // is missing from the next scene is no longer expected (it is being dragged, floats, or was closed): its
    // old rectangle must not be measured any more.
    let mut scene_windows: HashMap<u64, Vec<i64>> = HashMap::new();
    for e in all {
        if e.kind != "place" && e.scene != 0 {
            scene_windows.entry(e.scene).or_default().push(e.hwnd);
        }
    }
    let mut current_scene = 0u64;
    for e in all {
        if has_expect && e.kind == "place" {
            // EXPECT is Planor's intended tile rectangle; PLACE is a side effect. Mixing both would
            // turn animation intermediate placements into expectations.
            continue;
        }
        if e.scene != 0 && e.scene != current_scene {
            current_scene = e.scene;
            let listed = &scene_windows[&e.scene];
            let gone: Vec<i64> = last
                .keys()
                .copied()
                .filter(|h| !listed.contains(h))
                .collect();
            for hwnd in gone {
                if let Some(idx) = last.remove(&hwnd) {
                    out[idx].end_us = e.t_us;
                }
            }
        }
        let on_monitor = monitor_index_of(monitors, e.rect).is_some();
        if let Some(&idx) = last.get(&e.hwnd) {
            let prev = &out[idx];
            if prev.rect == e.rect && prev.kind == e.kind && prev.hidden == e.hidden {
                // The same scene repeated; nothing changed. Keep the earlier settle time.
                continue;
            }
            out[idx].end_us = e.t_us;
            last.remove(&e.hwnd);
        }
        if !on_monitor {
            // Moved somewhere off every monitor (a parked/off-screen peek): the old lifetime is
            // already closed and there is nothing to measure here.
            continue;
        }
        let settle_us = e.t_us + e.animate_ms as i64 * 1000 + cfg.settle_margin_ms as i64 * 1000;
        out.push(Exp {
            hwnd: e.hwnd,
            rect: e.rect,
            kind: e.kind.clone(),
            hidden: e.hidden,
            t_us: e.t_us,
            animate_ms: e.animate_ms,
            settle_us,
            end_us,
            clamped: false,
            startup: e.startup,
            live: e.live,
            cover: e.cover,
        });
        last.insert(e.hwnd, out.len() - 1);
    }
    // The trace file also holds everything the daemon logged before this recording started. Keep
    // only the layout that was live when recording began, and never schedule a check before the
    // first frame.
    out.retain(|e| e.end_us > start_us && e.t_us < end_us);
    for e in &mut out {
        if e.t_us < start_us {
            e.t_us = start_us;
            // The animation happened before the recording; wait only the settle margin.
            e.settle_us = start_us + cfg.settle_margin_ms as i64 * 1000;
            e.clamped = true;
        }
        e.end_us = e.end_us.min(end_us);
        if e.end_us <= e.settle_us && e.settle_us >= end_us {
            e.end_us = end_us;
        }
    }
    out.sort_by_key(|e| e.t_us);
    out
}

/// Text of the marker that says "the daemon stops now" (`planor-rec mark daemon-stopped`; the test helpers
/// add it when a test stops its daemon). Every expectation ends at the first such marker.
pub const DAEMON_STOP_MARK: &str = "daemon-stopped";

/// The overlay paints a moment after the daemon writes its `CUE` / `DRAGBORDER` line: frames younger than this are
/// not judged.
const OVERLAY_PAINT_US: i64 = 100_000;

/// Drag intervals from the trace: each `DRAG phase` line until the first placement more than 100 ms after it (the
/// drop), plus 300 ms for the cue to fade; the end of the recording when there is none.
fn drag_spans(trace: &trace::Trace, end_us: i64) -> Vec<(i64, i64)> {
    trace
        .drags
        .iter()
        .map(|&t| {
            let drop = trace
                .expectations
                .iter()
                .find(|e| e.kind == "place" && e.t_us > t + 100_000)
                .map_or(end_us, |e| e.t_us);
            // Planor paints the drag border from the grab, before it writes the `DRAG phase` line (a stack exit: the
            // first DRAGBORDER line is ~160 ms earlier): a run of DRAGBORDER lines (gaps of at most 300 ms) that ends
            // at the phase line belongs to the drag.
            let mut start = t;
            for d in trace.drag_borders.iter().rev().filter(|d| d.t_us <= t) {
                if start - d.t_us > 300_000 {
                    break;
                }
                start = d.t_us;
            }
            (start - OVERLAY_PAINT_US, drop + 300_000)
        })
        .collect()
}

fn daemon_stop_us(marks: &[(i64, String)]) -> Option<i64> {
    marks
        .iter()
        .filter(|(_, text)| text.trim() == DAEMON_STOP_MARK)
        .map(|(t, _)| *t)
        .min()
}

/// End every expectation at `stop_us`; those that had not begun by then are dropped.
fn end_expectations_at(exps: &mut Vec<Exp>, stop_us: i64) {
    exps.retain(|e| e.t_us < stop_us);
    for e in exps.iter_mut() {
        e.end_us = e.end_us.min(stop_us);
    }
}

/// OS-reported rectangles stand in for Planor's only when there is no Planor EXPECT trace at all. When
/// the trace has EXPECT lines but none for this monitor, Planor claims nothing there (the windows on it
/// are the user's own, and their DWM frames are not their visible pixels), so no position or border
/// check is made against them.
pub fn use_os_fallback(trace_has_expect: bool, monitor_has_expectations: bool) -> bool {
    !monitor_has_expectations && !trace_has_expect
}
/// When no Planor trace is available, treat OS-reported rectangles as expectations. This lets the
/// analyzer still say whether the screen matches what Windows says (labelled `os`, never claiming to
/// know Planor's intent).
fn synth_expectations_from_os(
    os: &[OsSnapshot],
    monitors: &[MonitorInfo],
    end_us: i64,
) -> Vec<Exp> {
    let ignored = [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
    ];
    let mut out: Vec<Exp> = Vec::new();
    let mut last: HashMap<i64, usize> = HashMap::new();
    for snap in os {
        for w in &snap.windows {
            if w.cloaked || w.minimized || ignored.contains(&w.class.as_str()) {
                continue;
            }
            let on_monitor = monitor_index_of(monitors, w.rect).is_some();
            if let Some(&idx) = last.get(&w.hwnd) {
                if out[idx].rect == w.rect {
                    continue;
                }
                out[idx].end_us = snap.t_us;
                last.remove(&w.hwnd);
            }
            if !on_monitor {
                continue;
            }
            if w.rect.w < 16 || w.rect.h < 16 {
                // DWM ghost/utility windows with 1x1 frames are not worth measuring.
                continue;
            }
            out.push(Exp {
                hwnd: w.hwnd,
                rect: w.rect,
                kind: "os".into(),
                hidden: false,
                t_us: snap.t_us,
                animate_ms: 0,
                settle_us: snap.t_us,
                end_us,
                clamped: false,
                startup: false,
                live: false,
                cover: false,
            });
            last.insert(w.hwnd, out.len() - 1);
        }
    }
    for e in &mut out {
        if e.end_us <= e.t_us {
            e.end_us = end_us;
        }
    }
    out.truncate(400);
    out
}

// ---- Jobs and measurement helpers --------------------------------------------------------------

#[derive(Clone, Debug)]
enum Job {
    Position { exp: usize, t_us: i64 },
    Interior { exp: usize, t_us: i64 },
    Border { t_us: i64 },
    Lag { track: usize },
}

struct LagTrack {
    target: Rect,
    /// Time the window should already be at `target` (after an animation, when applicable).
    event_us: i64,
    /// When Planor wrote the EXPECT line (the animation starts here); `None` for OS-rect lag.
    expect_us: Option<i64>,
    animate_ms: u64,
    max_score: f32,
    /// First matching frame's present time minus `event_us`; negative when the window arrived
    /// before the animation was due to end.
    latency_us: Option<i64>,
    arrival_us: Option<i64>,
    /// Recorder delay inside the arrival frame's timestamp (`lag_limit_us` widens the limit by it).
    arrival_stall_us: i64,
    done: bool,
    reported: bool,
    /// First scene after a daemon start: judged by `startup_latency` (arrival after EXPECT, limit
    /// `STARTUP_LATENCY_MS`), not by the strict lag-against-animation threshold.
    startup: bool,
    /// The window was just transferred from another monitor: Planor shows a cover (dark tile with a blue outline) for up
    /// to `COVER_MAX_MS` while it settles, so the content may arrive that late without being a lag.
    covered: bool,
}

/// Planor's cover for a window transferred to another monitor lasts at most this long after its EXPECT line
/// (`CoverConfig`: min hold 40 ms, settle 48 ms, max 320 ms, plus one frame).
pub const COVER_MAX_MS: i64 = 340;

/// The first scene after the daemon starts builds the GPU overlay and the window capture sources before it
/// can place anything (the trace logs "SLOW render scene handling: hosts X ms, sources Y ms"); that latency
/// is accepted behaviour but is measured: it fails only above this many ms after Planor's EXPECT line.
pub const STARTUP_LATENCY_MS: i64 = 1500;
/// How long after EXPECT the arrival of a window is watched: 1 s for a normal move, the startup limit plus
/// half a second for the startup scene.
const LAG_WATCH_US: i64 = 1_000_000;
const STARTUP_WATCH_US: i64 = (STARTUP_LATENCY_MS + 500) * 1000;

impl LagTrack {
    fn new(target: Rect, event_us: i64) -> Self {
        Self {
            target,
            event_us,
            expect_us: None,
            animate_ms: 0,
            max_score: 0.0,
            latency_us: None,
            arrival_us: None,
            arrival_stall_us: 0,
            done: false,
            reported: false,
            startup: false,
            covered: false,
        }
    }

    fn with_expect(mut self, expect_us: i64, animate_ms: u64) -> Self {
        self.expect_us = Some(expect_us);
        self.animate_ms = animate_ms;
        self
    }

    fn with_startup(mut self, startup: bool) -> Self {
        self.startup = startup;
        self
    }

    /// How long after the EXPECT line (or the OS change) arrival is watched.
    fn watch_us(&self) -> i64 {
        if self.startup {
            STARTUP_WATCH_US
        } else {
            LAG_WATCH_US
        }
    }

    /// The moment after which the arrival question is settled even if the window never matched.
    fn watch_end_us(&self) -> i64 {
        self.expect_us.unwrap_or(self.event_us) + self.watch_us()
    }

    /// Has this expectation's arrival been resolved at `t_us`: the window matched its target, or the watch
    /// window has passed (then the `lag` / `startup_latency` finding says why it never did)?
    fn arrival_resolved(&self, t_us: i64) -> bool {
        self.done || t_us >= self.watch_end_us()
    }

    /// Feed one frame; records the latency the first time the target fits within tolerance.
    fn observe(
        &mut self,
        img: &Image,
        origin: (i32, i32),
        present_us: i64,
        stall_us: i64,
        cfg: &Config,
        layout: &image::LayoutContext,
    ) {
        if self.done {
            return;
        }
        let local = Rect::new(
            self.target.x - origin.0,
            self.target.y - origin.1,
            self.target.w,
            self.target.h,
        );
        let fit = image::fit_outline(img, local, cfg.edge_search_px, cfg.min_edge_score, layout);
        self.max_score = self.max_score.max(fit.score);
        if let Some(m) = fit.measured {
            // A side that was not measured keeps its expected coordinate in `measured`, so a fit that
            // only verified (say) the top and bottom of a tile would "match" while the tile is still a
            // hundred pixels away. Every side that lies inside the frame must really be measured.
            let required = [
                local.x >= 0,
                local.right() <= img.w,
                local.y >= 0,
                local.bottom() <= img.h,
            ];
            let verified = (0..4).all(|i| !required[i] || fit.sides[i]);
            if verified && m.max_side_diff(local) <= cfg.position_tolerance_px {
                self.latency_us = Some(present_us - self.event_us);
                self.arrival_us = self.expect_us.map(|e| present_us - e);
                self.arrival_stall_us = stall_us;
                self.done = true;
            }
        }
    }
}

fn frame_index(times: &[i64], t_us: i64) -> usize {
    times.partition_point(|&x| x < t_us)
}

fn active_expectations(exps: &[Exp], t_us: i64) -> impl Iterator<Item = &Exp> {
    exps.iter()
        .filter(move |e| e.t_us <= t_us && t_us < e.end_us)
}

/// True when no expected tile that is live at `t_us` is still inside its animation (plus margin).
fn all_settled(exps: &[Exp], t_us: i64) -> bool {
    active_expectations(exps, t_us).all(|e| t_us >= e.settle_us)
}
/// A frozen monitor: the picture has been identical since `static_since_us`, and activity (a window
/// moved, the pointer moved over this monitor) began at some `a >= static_since_us` that is already
/// `threshold_us` or more in the past at `now_us`. Returns that first activity time. Activity that only
/// just started cannot be judged yet: the pixels update a frame or two later, and a screen that sat idle
/// before the activity is not frozen.
pub fn frozen_since(
    activity: &[i64],
    static_since_us: i64,
    now_us: i64,
    threshold_us: i64,
) -> Option<i64> {
    let i = activity.partition_point(|&x| x < static_since_us);
    let first = *activity.get(i)?;
    (now_us - first >= threshold_us).then_some(first)
}
fn state_at(os: &[OsSnapshot], t_us: i64) -> Option<&[OsWindow]> {
    let idx = os.partition_point(|s| s.t_us <= t_us);
    if idx == 0 {
        None
    } else {
        Some(&os[idx - 1].windows)
    }
}

fn os_rect_at(os: &[OsSnapshot], hwnd: i64, t_us: i64) -> Option<Rect> {
    state_at(os, t_us)?
        .iter()
        .find(|w| w.hwnd == hwnd)
        .map(|w| w.rect)
}

/// Moments where windows on this monitor changed rectangle or z-order, or the (composited) mouse
/// pointer moved over it, i.e. moments when the recorder should have produced different pixels.
/// Keyboard input alone is not used: typing into an overlay can repaint without changing the
/// captured desktop and would otherwise look like a freeze.
fn monitor_activity_times(monitor: &MonitorInfo, events: &[Value], os: &[OsSnapshot]) -> Vec<i64> {
    let mut out = Vec::new();
    for e in events {
        if e.get("kind").and_then(|k| k.as_str()) == Some("input")
            && e.get("input").and_then(|i| i.as_str()) == Some("mouse")
        {
            let x = e.get("x").and_then(|v| v.as_i64()).unwrap_or(i64::MIN) as i32;
            let y = e.get("y").and_then(|v| v.as_i64()).unwrap_or(i64::MIN) as i32;
            if monitor.rect.contains(x, y)
                && let Some(t) = e.get("t").and_then(|t| t.as_i64())
            {
                out.push(t);
            }
        }
    }
    let mut previous: HashMap<i64, Rect> = HashMap::new();
    for (n, snap) in os.iter().enumerate() {
        let mut current: HashMap<i64, Rect> = HashMap::new();
        for w in &snap.windows {
            current.insert(w.hwnd, w.rect);
        }
        let mut changed = false;
        for (hwnd, rect) in &current {
            if rect.overlap_area(monitor.rect) > 0 && previous.get(hwnd).is_none_or(|p| p != rect) {
                changed = true;
            }
        }
        for (hwnd, rect) in &previous {
            if !current.contains_key(hwnd) && rect.overlap_area(monitor.rect) > 0 {
                changed = true;
            }
        }
        // The first snapshot only establishes what exists; it is not a window change (otherwise every
        // recording would start with a "windows changed" moment that the unchanged screen cannot show).
        if changed && n > 0 {
            out.push(snap.t_us);
        }
        previous = current;
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Position verdict, pure and unit-testable.
pub fn position_verdict(
    expected: Rect,
    reported: Option<Rect>,
    measured: Option<Rect>,
    tolerance: i32,
    edge_score: f32,
) -> (Verdict, String) {
    let Some(measured) = measured else {
        return (
            Verdict::Unmeasurable,
            format!(
                "outline not measurable (best edge score {edge_score:.3}); dark window on dark background?"
            ),
        );
    };
    let dm = expected.max_side_diff(measured);
    let dr = reported.map(|r| expected.max_side_diff(r));
    let rd = reported.map(|r| r.max_side_diff(measured));
    let mut bad = Vec::new();
    if dm > tolerance {
        bad.push(format!("expected vs measured differ by {dm} px"));
    }
    match dr {
        Some(d) if d > tolerance => bad.push(format!("expected vs OS differ by {d} px")),
        None => bad.push("no OS-reported rectangle for this window".into()),
        _ => {}
    }
    if let Some(d) = rd
        && d > tolerance
    {
        bad.push(format!("OS vs measured differ by {d} px"));
    }
    if reported.is_none() {
        (
            Verdict::Unmeasurable,
            format!("measured but no OS rectangle; {}", bad.join("; ")),
        )
    } else if bad.is_empty() {
        (Verdict::Pass, String::new())
    } else {
        (Verdict::Fail, bad.join("; "))
    }
}

/// A run of identical (black, flat, frozen) samples longer than a threshold.
#[derive(Default, Clone, Copy, Debug)]
pub struct RunTracker {
    start_us: Option<i64>,
    reported: bool,
}

impl RunTracker {
    fn reset(&mut self) {
        self.start_us = None;
        self.reported = false;
    }
    /// Observe `active`; returns true exactly once when the run crosses `threshold_ms`.
    fn observe(&mut self, active: bool, t_us: i64, threshold_ms: u64) -> bool {
        if !active {
            self.reset();
            return false;
        }
        let start = *self.start_us.get_or_insert(t_us);
        if !self.reported && t_us - start >= (threshold_ms as i64) * 1000 {
            self.reported = true;
            return true;
        }
        false
    }
}

/// Verdict of the `startup_latency` check: the arrival (ms after Planor's EXPECT line) of a window of the
/// first scene after a daemon start. Fails only above `STARTUP_LATENCY_MS`.
pub fn startup_verdict(arrival_ms: Option<i64>, lost_during: bool, edge_seen: bool) -> Verdict {
    match arrival_ms {
        Some(a) if a <= STARTUP_LATENCY_MS => Verdict::Pass,
        Some(_) if lost_during => Verdict::Unmeasurable,
        Some(_) => Verdict::Fail,
        None if lost_during || !edge_seen => Verdict::Unmeasurable,
        None => Verdict::Fail,
    }
}

/// A `slow_acquire` event of `monitor` (one capture call that blocked the recorder's tick loop) that overlaps
/// `[from_us, to_us]`, described for a pacing finding. A gap with such an event is the recorder stalling
/// itself, not the monitor or Windows.
pub fn slow_acquire_in(events: &[Value], monitor: u32, from_us: i64, to_us: i64) -> Option<String> {
    events.iter().find_map(|e| {
        if e.get("kind").and_then(|k| k.as_str()) != Some("capture")
            || e.get("event").and_then(|k| k.as_str()) != Some("slow_acquire")
            || e.get("monitor").and_then(|m| m.as_u64()) != Some(monitor as u64)
        {
            return None;
        }
        let t = e.get("t")?.as_i64()?;
        let ms = e.get("ms")?.as_i64()?;
        if t > to_us || t + ms * 1000 < from_us {
            return None;
        }
        let phase = |k: &str| e.get(k).and_then(|v| v.as_i64()).map(|v| format!("{v} ms")).unwrap_or_else(|| "?".into());
        Some(format!(
            "the recorder itself was inside one capture call for {ms} ms then (AcquireNextFrame {}, GPU copy+map {}, CPU copy/rotate {}): a recorder stall, not a display stall",
            phase("acquire_next_frame_ms"),
            phase("gpu_copy_map_ms"),
            phase("cpu_copy_rotate_ms")
        ))
    })
}

pub fn pacing_gaps(times: &[i64], threshold_ms: u64) -> Vec<(usize, i64)> {
    times
        .windows(2)
        .enumerate()
        .filter_map(|(i, w)| {
            let gap = w[1] - w[0];
            (gap > (threshold_ms as i64) * 1000).then_some((i + 1, gap))
        })
        .collect()
}

/// A run of timeline rows during which the recorder had no desktop duplication (the monitor went off,
/// changed mode, a UAC prompt, a driver reset). The pictures in these rows are a repeat of the last
/// good frame, so no pixel check may be run on them and they must not be read as a frozen or black
/// monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostStretch {
    pub start_us: i64,
    pub end_us: i64,
    pub first_frame: usize,
    pub frames: usize,
}

impl LostStretch {
    pub fn duration_ms(&self) -> i64 {
        (self.end_us - self.start_us) / 1000
    }
}

pub fn lost_stretches(rows: &[FrameRow]) -> Vec<LostStretch> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        if rows[i].state != FrameState::Lost {
            i += 1;
            continue;
        }
        let first = i;
        while i < rows.len() && rows[i].state == FrameState::Lost {
            i += 1;
        }
        let end_us = if i < rows.len() {
            rows[i].present_us
        } else {
            // Lost until the recording ended: one more tick past the last row.
            let last = rows[rows.len() - 1].present_us;
            let prev = if rows.len() >= 2 {
                rows[rows.len() - 2].present_us
            } else {
                last
            };
            last + (last - prev).max(0)
        };
        out.push(LostStretch {
            start_us: rows[first].present_us,
            end_us,
            first_frame: first,
            frames: i - first,
        });
    }
    out
}

/// Stretches where the timeline has no rows for more than `max_gap_us` (frames the recorder dropped
/// because the encoder was behind). Pixel timing inside such a stretch is only an upper bound.
pub fn gap_stretches(times: &[i64], max_gap_us: i64) -> Vec<LostStretch> {
    times
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[1] - w[0] > max_gap_us)
        .map(|(i, w)| LostStretch {
            start_us: w[0],
            end_us: w[1],
            first_frame: i + 1,
            frames: 0,
        })
        .collect()
}
/// The reason the recorder logged for a loss starting near `t_us` on `monitor` (a `capture` event).
fn lost_reason(events: &[Value], monitor: u32, t_us: i64) -> Option<String> {
    events
        .iter()
        .filter(|e| {
            e.get("kind").and_then(|k| k.as_str()) == Some("capture")
                && e.get("event").and_then(|k| k.as_str()) == Some("lost")
                && e.get("monitor").and_then(|m| m.as_u64()) == Some(monitor as u64)
        })
        .filter_map(|e| {
            Some((
                e.get("t")?.as_i64()?,
                e.get("reason")?.as_str()?.to_string(),
            ))
        })
        .filter(|(t, _)| (t - t_us).abs() <= 250_000)
        .min_by_key(|(t, _)| (t - t_us).abs())
        .map(|(_, r)| r)
}

/// The first moment a `capture` event says this monitor's desktop rectangle is no longer the one in
/// `meta.json`. Frames from then on cannot be compared with the old rectangle.
pub fn rect_change(events: &[Value], monitor: &MonitorInfo) -> Option<(i64, Rect)> {
    let arr = |v: &Value| -> Option<Rect> {
        let a = v.as_array()?;
        Some(Rect::new(
            a.first()?.as_i64()? as i32,
            a.get(1)?.as_i64()? as i32,
            a.get(2)?.as_i64()? as i32,
            a.get(3)?.as_i64()? as i32,
        ))
    };
    for e in events {
        if e.get("kind").and_then(|k| k.as_str()) != Some("capture") {
            continue;
        }
        let Some(t) = e.get("t").and_then(|t| t.as_i64()) else {
            continue;
        };
        match e.get("event").and_then(|k| k.as_str()) {
            Some("reopened") | Some("topology")
                if e.get("monitor").and_then(|m| m.as_u64()) == Some(monitor.index as u64) =>
            {
                let rect = e.get("rect").or_else(|| e.get("new_rect")).and_then(arr);
                if let Some(r) = rect
                    && r != monitor.rect
                {
                    return Some((t, r));
                }
            }
            Some("topology") => {
                if let Some(list) = e.get("monitors").and_then(|m| m.as_array()) {
                    for m in list {
                        let same = m.get("device").and_then(|d| d.as_str())
                            == Some(monitor.device.as_str());
                        if same
                            && let Some(r) = m.get("rect").and_then(arr)
                            && r != monitor.rect
                        {
                            return Some((t, r));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// `encoder_behind` events of a monitor: the recorder dropped frames because FFmpeg fell behind.
fn dropped_frames(events: &[Value], monitor: u32) -> (u64, Option<i64>) {
    let mut total = 0;
    let mut first = None;
    for e in events {
        if e.get("kind").and_then(|k| k.as_str()) == Some("capture")
            && e.get("event").and_then(|k| k.as_str()) == Some("encoder_behind")
            && e.get("monitor").and_then(|m| m.as_u64()) == Some(monitor as u64)
        {
            total += e.get("dropped").and_then(|d| d.as_u64()).unwrap_or(0);
            if first.is_none() {
                first = e.get("t").and_then(|t| t.as_i64());
            }
        }
    }
    (total, first)
}

// ---- Runner ------------------------------------------------------------------------------------

/// Optional numbers for the next reported finding (set just before `Runner::report`).
#[derive(Default, Clone, Copy)]
struct Extra {
    duration_ms: Option<i64>,
    arrival_ms: Option<i64>,
    late_ms: Option<i64>,
}

struct Finding {
    kind: &'static str,
    verdict: Verdict,
    hwnd: Option<i64>,
    t_us: i64,
    frame: Option<usize>,
    expected: Option<Rect>,
    reported: Option<Rect>,
    measured: Option<Rect>,
    detail: String,
    crop: Option<Rect>,
}

struct Runner<'a> {
    cfg: &'a Config,
    monitor: &'a MonitorInfo,
    times: &'a [i64],
    exps: &'a [Exp],
    os: &'a [OsSnapshot],
    activity: &'a [i64],
    notes: &'a [trace::Note],
    marks: &'a [(i64, String)],
    taskbars: Vec<Rect>,
    layout: image::LayoutContext,
    base_us: i64,
    origin: (i32, i32),
    checks: Vec<Check>,
    suspects: Vec<Suspect>,
    suspects_dir: PathBuf,
    next_id: &'a mut u64,
    has_planor_expectations: bool,
    saw_border: bool,
    dedupe: HashMap<String, ()>,
    interior_run: HashMap<i64, (String, i64)>,
    interior_reported: HashMap<i64, i64>,
    black: RunTracker,
    prev_summary: Option<image::FrameSummary>,
    prev_t: i64,
    frozen_start: Option<i64>,
    frozen_reported: bool,
    /// `drag_border_lag` state: (consecutive trailing frames, first frame, first time, worst lag in us, reported).
    lag_run: (u32, usize, i64, i64, bool),
    /// Painted-minus-OS offset of the drag border, calibrated on the first judged frame of a drag.
    held_calib: Option<(i32, i32)>,
    /// `unexpected_pixels` / `flicker` / `unexpected_change` state.
    unexp: crate::unexpected::Tracker,
    prev_means: Option<Vec<[u8; 3]>>,
    /// Times of trace / OS events that explain a change of picture (sorted).
    event_times: Vec<i64>,
    /// Mouse pointer samples (time, screen x, y), sorted.
    pointer: Vec<(i64, i32, i32)>,
    /// Every window the trace has ever listed (on any monitor).
    managed: std::collections::HashSet<i64>,
    /// The expectations of every monitor: a stack peek of a tile whose strip lies on another monitor reaches onto this
    /// one.
    all_exps: Vec<Exp>,
    /// End of the startup window (first scene after a daemon start): a monitor is not frozen while Planor's cover is up.
    startup_end_us: i64,
    /// Intervals where a drag cue (translucent drop zone) and the held window's own drag border are on screen.
    drag_spans: Vec<(i64, i64)>,
    drag_phases: &'a [i64],
    cues: &'a [trace::CueLine],
    drag_borders: &'a [trace::DragBorderLine],
    /// `daemon-stopped` mark: border checks stop here.
    stop_us: Option<i64>,
    lag: Vec<LagTrack>,
    /// The lag track that follows each expectation's arrival (`None`: nothing to wait for).
    exp_track: Vec<Option<usize>>,
    /// Position samples whose expectation had not arrived yet when they were due; run once it has.
    deferred: Vec<usize>,
    env: EnvTracker,
    extra: Extra,
    lost: Vec<LostStretch>,
}

/// Part of a free work area (outside every expected tile) that is not wallpaper for this share of the
/// samples marks a frame as "dirty": another program's window is showing where Planor shows the wallpaper.
pub const ENV_FOREIGN_FRACTION: f32 = 0.20;

/// Running tally of the "is the desktop clean" check of one monitor.
#[derive(Default, Clone, Debug)]
pub struct EnvTracker {
    frames: usize,
    dirty: usize,
    first_dirty: Option<(i64, usize, f32)>,
}

impl EnvTracker {
    pub fn observe(&mut self, t_us: i64, frame: usize, foreign: Option<f32>) {
        let Some(f) = foreign else { return };
        self.frames += 1;
        if f >= ENV_FOREIGN_FRACTION {
            self.dirty += 1;
            self.first_dirty.get_or_insert((t_us, frame, f));
        }
    }
    /// The environment is not clean when at least half of the measured settled frames were dirty.
    pub fn not_clean(&self) -> bool {
        self.dirty > 0 && self.dirty * 2 >= self.frames
    }
}

/// A window that is not one of Planor's tiles but sits above one of them in the z-order and covers at least a
/// quarter of it (the developer's own app raised over the scenario). `tiles` are (hwnd, rect) of the live
/// expectations. Returns that window's class. Planor's own overlay windows, the shell and tiny or cloaked or
/// minimised windows do not count.
pub fn occluding_foreign_window(windows: &[OsWindow], tiles: &[(i64, Rect)]) -> Option<String> {
    for (hwnd, rect) in tiles {
        let Some(tile_z) = windows.iter().find(|w| w.hwnd == *hwnd).map(|w| w.z) else {
            continue;
        };
        for w in windows {
            let shell = matches!(
                w.class.as_str(),
                "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Progman"
                    | "WorkerW"
                    | "XamlExplorerHostIslandWindow"
                    | "Windows.UI.Core.CoreWindow"
                    | "TopLevelWindowForOverflowXamlIsland"
            ) || w.class.starts_with("Planor");
            if w.z < tile_z
                && !shell
                && !w.cloaked
                && !w.minimized
                && w.rect.w >= 100
                && w.rect.h >= 100
                && !tiles.iter().any(|(h, _)| *h == w.hwnd)
                && w.rect.overlap_area(*rect) * 4 >= rect.area().max(1)
            {
                return Some(w.class.clone());
            }
        }
    }
    None
}

/// Turn failing pixel findings of a monitor whose environment is not clean into `unmeasurable` ones (a
/// foreign window showing through is not a Planor placement fault). Returns how many were downgraded.
fn downgrade_for_environment(
    checks: &mut [Check],
    suspects: &mut [Suspect],
    monitor: u32,
    reason: &str,
) -> usize {
    let mut n = 0;
    for c in checks.iter_mut() {
        if c.monitor == monitor
            && c.verdict == "fail"
            && matches!(
                c.kind.as_str(),
                "position" | "border" | "border_missing" | "lag" | "startup_latency"
            )
        {
            c.verdict = Verdict::Unmeasurable.as_str().into();
            c.severity = Verdict::Unmeasurable.severity();
            c.detail = format!("environment_not_clean ({reason}); not judged: {}", c.detail);
            for s in suspects.iter_mut().filter(|s| s.check_id == c.id) {
                s.verdict = Verdict::Unmeasurable.as_str().into();
            }
            n += 1;
        }
    }
    n
}

impl<'a> Runner<'a> {
    /// Has the arrival of expectation `exp_idx` been resolved at `t_us` (matched, or its watch time over)?
    /// Until then only the lag finding applies; a position or border check would just repeat it.
    fn arrived(&self, exp_idx: usize, t_us: i64) -> bool {
        match self.exp_track.get(exp_idx).copied().flatten() {
            Some(track) => self.lag[track].arrival_resolved(t_us),
            None => true,
        }
    }

    fn all_arrived(&self, t_us: i64) -> bool {
        self.exps
            .iter()
            .enumerate()
            .filter(|(_, e)| e.t_us <= t_us && t_us < e.end_us)
            .all(|(i, _)| self.arrived(i, t_us))
    }

    /// A position sample is due: run it now when the tile has arrived, otherwise hold it until it has.
    fn position_job(&mut self, img: &Image, exp_idx: usize, t_us: i64, frame: usize) {
        if !self.cfg.strict_frames && !self.arrived(exp_idx, t_us) {
            if !self.deferred.contains(&exp_idx) {
                self.deferred.push(exp_idx);
            }
            return;
        }
        self.sample_environment(img, t_us, frame);
        self.check_position(img, exp_idx, t_us, frame);
    }

    /// Run the position samples that were waiting for an arrival, now that it may have resolved.
    fn run_deferred(&mut self, img: &Image, t_us: i64, frame: usize) {
        if self.deferred.is_empty() {
            return;
        }
        let waiting = std::mem::take(&mut self.deferred);
        for exp_idx in waiting {
            if t_us >= self.exps[exp_idx].end_us {
                continue; // superseded by a newer expectation of the same window
            }
            if self.arrived(exp_idx, t_us) {
                self.sample_environment(img, t_us, frame);
                self.check_position(img, exp_idx, t_us, frame);
            } else {
                self.deferred.push(exp_idx);
            }
        }
    }

    /// Tally how much of the free work area (outside every live tile) is foreign content.
    fn sample_environment(&mut self, img: &Image, t_us: i64, frame: usize) {
        if !self.has_planor_expectations {
            return;
        }
        let mut excluded: Vec<Rect> = active_expectations(self.exps, t_us)
            .filter(|e| !e.hidden && e.kind != "parked")
            .map(|e| self.local(e.rect).expand(24))
            .collect();
        excluded.extend(self.taskbars.iter().copied());
        let work = self.local(self.monitor.work);
        let mut fraction = image::foreign_content_fraction(img, work, &excluded, 8);
        // A foreign window raised above a tile is just as bad as one showing beside it.
        let tiles: Vec<(i64, Rect)> = active_expectations(self.exps, t_us)
            .filter(|e| !e.hidden && e.kind != "parked")
            .map(|e| (e.hwnd, e.rect))
            .collect();
        if let Some(windows) = state_at(self.os, t_us)
            && occluding_foreign_window(windows, &tiles).is_some()
        {
            fraction = Some(1.0);
        }
        // The gap strip between two neighbouring tiles must show the wallpaper too (the tiles' own exclusion
        // margin hides it): another program's window showing through the gap makes edge measurements snap to
        // the neighbour, so the monitor is not clean.
        if let Some(gap) = self.gap_foreign_fraction(img, t_us) {
            fraction = Some(fraction.map_or(gap, |f| f.max(gap)));
        }
        self.env.observe(t_us, frame, fraction);
    }

    /// Share of non-wallpaper samples inside the gap strips between horizontally or vertically adjacent live
    /// tiles (gaps of 2..=24 px), `None` when there are none.
    fn gap_foreign_fraction(&self, img: &Image, t_us: i64) -> Option<f32> {
        let tiles: Vec<Rect> = active_expectations(self.exps, t_us)
            .filter(|e| !e.hidden && e.kind != "parked")
            .map(|e| self.local(e.rect))
            .collect();
        let (mut total, mut foreign) = (0usize, 0usize);
        for (i, a) in tiles.iter().enumerate() {
            for b in &tiles[i + 1..] {
                let (lo, hi) = if a.x <= b.x { (a, b) } else { (b, a) };
                let gap_x = hi.x - lo.right();
                let y0 = a.y.max(b.y);
                let y1 = a.bottom().min(b.bottom());
                if (2..=24).contains(&gap_x) && y1 - y0 > 32 {
                    let x = lo.right() + gap_x / 2;
                    let mut y = y0 + 8;
                    while y < y1 - 8 {
                        total += 1;
                        if img.in_bounds(x, y) && !image::is_wallpaper_rgb(img.rgb(x, y)) {
                            foreign += 1;
                        }
                        y += 8;
                    }
                }
                let (lo, hi) = if a.y <= b.y { (a, b) } else { (b, a) };
                let gap_y = hi.y - lo.bottom();
                let x0 = a.x.max(b.x);
                let x1 = a.right().min(b.right());
                if (2..=24).contains(&gap_y) && x1 - x0 > 32 {
                    let y = lo.bottom() + gap_y / 2;
                    let mut x = x0 + 8;
                    while x < x1 - 8 {
                        total += 1;
                        if img.in_bounds(x, y) && !image::is_wallpaper_rgb(img.rgb(x, y)) {
                            foreign += 1;
                        }
                        x += 8;
                    }
                }
            }
        }
        (total >= 10).then(|| foreign as f32 / total as f32)
    }

    /// A timeline row with no live capture: the picture is a repeat of the last good one. Forget every
    /// running "black / flat / frozen" run so the stretch is never mistaken for a monitor fault.
    fn on_lost_frame(&mut self) {
        self.black.reset();
        self.prev_summary = None;
        self.frozen_start = None;
        self.frozen_reported = false;
        self.interior_run.clear();
    }

    fn overlaps_lost(&self, from_us: i64, to_us: i64) -> bool {
        self.lost
            .iter()
            .any(|l| l.start_us < to_us && l.end_us > from_us)
    }

    /// The drag border and the cues (of this monitor) active at `t_us`: the last lines written at or before it,
    /// while inside a drag. Lines are only written while active.
    fn active_overlay(&self, t_us: i64) -> (Option<&trace::DragBorderLine>, Vec<&trace::CueLine>) {
        let Some(start) = self
            .drag_spans
            .iter()
            .find(|(a, b)| t_us >= *a && t_us <= *b)
            .map(|(a, _)| *a)
        else {
            return (None, Vec::new());
        };
        // Nothing is written when the drag ends, so a frame near the drop shows the next state.
        let end = self
            .drag_spans
            .iter()
            .find(|(a, b)| t_us >= *a && t_us <= *b)
            .map_or(i64::MAX, |(_, b)| b - 300_000 - 60_000);
        if t_us >= end {
            return (None, Vec::new());
        }
        let mon = self.monitor.rect;
        // The daemon writes these lines on scene changes only, while the held window (and with it the drag
        // border) keeps following the pointer: a DRAGBORDER line is current only while a window really sits at
        // its rectangle in the OS snapshot of that moment.
        let i = self.drag_borders.partition_point(|l| l.t_us <= t_us);
        let db = i
            .checked_sub(1)
            .map(|i| &self.drag_borders[i])
            .filter(|d| {
                d.t_us >= start && t_us - d.t_us >= OVERLAY_PAINT_US && d.rect.overlap_area(mon) > 0
            })
            .filter(|d| {
                state_at(self.os, t_us).is_some_and(|ws| ws.iter().any(|w| w.rect == d.rect))
            });
        // A cue stays up until the drag ends: the last group of CUE lines written in this drag.
        let j = self.cues.partition_point(|l| l.t_us <= t_us);
        let cues = match j.checked_sub(1) {
            Some(last)
                if self.cues[last].t_us >= start
                    && t_us - self.cues[last].t_us >= OVERLAY_PAINT_US
                    // a cue lives until the next phase change of the drag
                    && !self
                        .drag_phases
                        .iter()
                        .any(|&p| p > self.cues[last].t_us && p <= t_us) =>
            {
                let t0 = self.cues[last].t_us;
                self.cues[..j]
                    .iter()
                    .rev()
                    .take_while(|c| c.t_us == t0)
                    .filter(|c| {
                        [c.target, c.slot]
                            .into_iter()
                            .flatten()
                            .any(|r| r.overlap_area(mon) > 0)
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        (db, cues)
    }

    /// Rectangles where border / cue colours may legitimately appear at `t_us` (monitor-local): rings around the
    /// expected tiles, the ring of the current DRAGBORDER line (no paint grace) and the CUE regions of the drag.
    fn stray_allowed(&self, t_us: i64) -> Vec<Rect> {
        let ring = |r: Rect, w: i32, out: &mut Vec<Rect>| {
            out.push(Rect::new(r.x - w, r.y - w, r.w + 2 * w, 2 * w));
            out.push(Rect::new(r.x - w, r.bottom() - w, r.w + 2 * w, 2 * w));
            out.push(Rect::new(r.x - w, r.y - w, 2 * w, r.h + 2 * w));
            out.push(Rect::new(r.right() - w, r.y - w, 2 * w, r.h + 2 * w));
        };
        let mut out = Vec::new();
        for e in active_expectations(self.exps, t_us).filter(|e| !e.hidden && e.kind != "parked") {
            let mut r = self.local(e.rect);
            if t_us < e.settle_us {
                // still animating: anywhere between the previous rectangle of this window and the target
                if let Some(prev) = self
                    .exps
                    .iter()
                    .filter(|p| p.hwnd == e.hwnd && p.t_us < e.t_us)
                    .max_by_key(|p| p.t_us)
                {
                    r = r.union(self.local(prev.rect));
                }
            }
            ring(r, 12, &mut out);
        }
        let in_span = self
            .drag_spans
            .iter()
            .any(|(a, b)| t_us >= *a && t_us <= *b);
        if in_span {
            let i = self.drag_borders.partition_point(|l| l.t_us <= t_us);
            if let Some(d) = i.checked_sub(1).map(|i| &self.drag_borders[i]) {
                ring(self.local(d.rect), 10, &mut out);
            }
            // A line that was replaced a moment ago is still painted for a few frames (measured: 28 ms after its
            // successor was written, with 3 lines written in 100 ms), so every line replaced in the last 100 ms
            // still explains an outline.
            for k in (0..i.saturating_sub(1)).rev() {
                if t_us - self.drag_borders[k + 1].t_us > OVERLAY_PAINT_US {
                    break;
                }
                ring(self.local(self.drag_borders[k].rect), 10, &mut out);
            }
            let j = self.cues.partition_point(|l| l.t_us <= t_us);
            if let Some(last) = j.checked_sub(1) {
                let t0 = self.cues[last].t_us;
                for c in self.cues[..j].iter().rev().take_while(|c| c.t_us == t0) {
                    for r in [c.held, c.target, c.slot].into_iter().flatten() {
                        out.push(self.local(r).expand(24));
                    }
                }
            }
        }
        out
    }

    /// Border / cue-coloured pixels outside every place Planor may paint them (on any monitor, in every frame; drag
    /// spans are not exempt) are a stray paint: a border left behind, drawn on the wrong monitor, or oversized.
    fn check_stray_paint(&mut self, img: &Image, t_us: i64, frame: usize) {
        if !self.has_planor_expectations
            || t_us < self.startup_end_us
            || self.stop_us.is_some_and(|s| t_us >= s)
        {
            return;
        }
        let mut allowed = self.stray_allowed(t_us);
        // taskbar icons (Start, Chrome, ...) are in the border colours; the taskbar itself is judged by `border`
        allowed.extend(self.taskbars.iter().copied());
        // the mouse pointer is a blue ring in the border colours (the cursor drawn by the OS, not Planor)
        let k = self.pointer.partition_point(|p| p.0 <= t_us);
        if let Some(&(_, x, y)) = k.checked_sub(1).map(|k| &self.pointer[k]) {
            allowed.push(Rect::new(
                x - self.origin.0 - 24,
                y - self.origin.1 - 24,
                72,
                72,
            ));
        }
        // Tile outlines follow the scene with a paint delay of up to ~100 ms either way (measured: an outline still up
        // 3 ms after the trace replaced the scene). The drag border and cue are NOT given this slack: a stale one is a
        // real defect.
        for dt in [-100_000, 100_000] {
            for e in active_expectations(self.exps, t_us + dt)
                .filter(|e| !e.hidden && e.kind != "parked")
            {
                let r = self.local(e.rect);
                for q in [
                    Rect::new(r.x - 12, r.y - 12, r.w + 24, 24),
                    Rect::new(r.x - 12, r.bottom() - 12, r.w + 24, 24),
                    Rect::new(r.x - 12, r.y - 12, 24, r.h + 24),
                    Rect::new(r.right() - 12, r.y - 12, 24, r.h + 24),
                ] {
                    allowed.push(q);
                }
            }
        }
        let Some((count, bbox)) = stray_paint(
            img,
            &allowed,
            &BORDER_COLOURS,
            STRAY_TOLERANCE,
            STRAY_MIN_PIXELS,
        ) else {
            return;
        };
        let near = {
            let i = self.drag_borders.partition_point(|l| l.t_us <= t_us);
            i.checked_sub(1)
                .map(|i| {
                    format!(
                        "DRAGBORDER {:?} at {} ms",
                        self.drag_borders[i].rect.to_array(),
                        (self.drag_borders[i].t_us - self.base_us) / 1000
                    )
                })
                .unwrap_or_else(|| "no DRAGBORDER line yet".into())
        };
        let screen = self.screen(bbox);
        let f = self.overlay_finding(
            "stray_paint",
            t_us,
            frame,
            bbox,
            format!(
                "{count} border/cue-coloured pixel(s) outside every expected outline, drag border and cue region, bbox screen {:?}; nearest: {near}",
                screen.to_array()
            ),
            bbox,
        );
        self.report(f, Some(img));
    }

    /// While a window is held, the painted drag border must follow it: it trails when its position equals an older OS
    /// snapshot of the window instead of the current one, for more than 3 consecutive frames. The OS snapshots are
    /// polled about every 35 ms, so lag below one snapshot interval is not measurable.
    fn check_drag_border_lag(&mut self, img: &Image, t_us: i64, frame: usize) {
        let i = self.drag_borders.partition_point(|l| l.t_us <= t_us);
        let line = i.checked_sub(1).map(|i| self.drag_borders[i].clone());
        // Calibration needs the border to follow the window, so the lag is judged only from the `DRAG phase` line
        // on (the span itself starts at the first DRAGBORDER line before it).
        let in_span = self.drag_spans.iter().any(|(a, b)| {
            t_us >= *a
                && t_us <= *b
                && self
                    .drag_phases
                    .iter()
                    .any(|&p| p - OVERLAY_PAINT_US <= t_us && p >= *a && p <= *b)
        });
        let Some(line) = line.filter(|l| in_span && t_us - l.t_us < 3_000_000) else {
            self.lag_run = (0, 0, 0, 0, false);
            self.held_calib = None;
            return;
        };
        let Some(cur_ws) = state_at(self.os, t_us) else {
            return;
        };
        // held window: same size as the traced rectangle, nearest position
        let Some(held) = cur_ws
            .iter()
            .filter(|w| w.rect.w == line.rect.w && w.rect.h == line.rect.h)
            .min_by_key(|w| (w.rect.x - line.rect.x).abs() + (w.rect.y - line.rect.y).abs())
            .cloned()
        else {
            return;
        };
        let cur = self.local(held.rect);
        let colour = line.rgb;
        let hit = |x: i32, y: i32| {
            img.in_bounds(x, y) && {
                let p = img.rgb(x, y);
                (0..3).all(|k| (p[k] as i32 - colour[k] as i32).abs() <= 40)
            }
        };
        // painted left / top edge: first border pixel found within 80 px of the window rectangle, median of 3 lines
        let scan_x = |y: i32| (cur.x - 80..cur.x + 80).find(|&x| hit(x, y) && hit(x, y + 1));
        let scan_y = |x: i32| (cur.y - 80..cur.y + 80).find(|&y| hit(x, y) && hit(x + 1, y));
        let mut xs: Vec<i32> = [cur.h / 4, cur.h / 2, cur.h - 20]
            .iter()
            .filter_map(|d| scan_x(cur.y + d))
            .collect();
        let mut ys: Vec<i32> = [cur.w / 4, cur.w / 2, cur.w - 20]
            .iter()
            .filter_map(|d| scan_y(cur.x + d))
            .collect();
        if xs.is_empty() || ys.is_empty() {
            return;
        }
        xs.sort_unstable();
        ys.sort_unstable();
        let (px, py) = (xs[xs.len() / 2], ys[ys.len() / 2]);
        let calib = *self.held_calib.get_or_insert((px - cur.x, py - cur.y));
        // which snapshot (within the last 400 ms) has the position the border was painted at?
        let want = (px - calib.0, py - calib.1);
        let lag_us = self
            .os
            .iter()
            .rev()
            .skip_while(|s| s.t_us > t_us)
            .take_while(|s| t_us - s.t_us <= 400_000)
            .find_map(|s| {
                let r = self.local(s.windows.iter().find(|w| w.hwnd == held.hwnd)?.rect);
                ((r.x - want.0).abs() <= 1 && (r.y - want.1).abs() <= 1).then_some(t_us - s.t_us)
            });
        let now_ok = (cur.x - want.0).abs() <= 2 && (cur.y - want.1).abs() <= 2;
        let latest_snap = self.os[..self.os.partition_point(|s| s.t_us <= t_us)]
            .last()
            .map_or(t_us, |s| s.t_us);
        let trailing = !now_ok && lag_us.is_some_and(|l| l > t_us - latest_snap + 1_000);
        if trailing {
            let l = lag_us.unwrap_or(0);
            if self.lag_run.0 == 0 {
                self.lag_run = (1, frame, t_us, l, false);
            } else {
                self.lag_run.0 += 1;
                self.lag_run.3 = self.lag_run.3.max(l);
            }
            if self.lag_run.0 > 3 && !self.lag_run.4 {
                self.lag_run.4 = true;
                let (n, first, t0, worst, _) = self.lag_run;
                let mut f = self.overlay_finding(
                    "drag_border_lag",
                    t0,
                    first,
                    line.rect,
                    format!(
                        "the painted drag border trails the held window (hwnd {}) by up to {} ms for {n}+ consecutive frames",
                        held.hwnd,
                        worst / 1000
                    ),
                    cur.expand(6),
                );
                f.hwnd = Some(held.hwnd);
                self.report(f, Some(img));
            }
        } else {
            self.lag_run = (0, 0, 0, 0, false);
        }
    }

    /// Monitor-local rectangles the trace and OS state explain at `t_us`: visible tiles with their border ring (and the
    /// previous rectangle while a tile still animates), the drag border, drop-cue regions and the windows held in a
    /// drag, the taskbar (clock / tray) and the mouse pointer.
    fn explained_rects(&self, t_us: i64) -> Vec<Rect> {
        let mut out: Vec<Rect> = self.taskbars.clone();
        // A parked tile that reaches onto this monitor is a peek (the strip of a stack member): its on-screen part
        // is expected. A parked tile entirely off the monitor explains nothing.
        let mon_local = Rect::new(0, 0, self.monitor.rect.w, self.monitor.rect.h);
        for e in active_expectations(&self.all_exps, t_us) {
            if e.hidden || e.kind == "parked" {
                let r = self.local(e.rect);
                if r.overlap_area(mon_local) > 0 {
                    out.push(r.expand(12));
                }
            }
            // a tile that is still moving also shows where it came from
            if t_us < e.settle_us + 40_000 {
                if let Some(prev) = self
                    .all_exps
                    .iter()
                    .filter(|p| p.hwnd == e.hwnd && p.t_us < e.t_us)
                    .max_by_key(|p| p.t_us)
                {
                    let r = self.local(prev.rect);
                    if r.overlap_area(mon_local) > 0 {
                        out.push(r.expand(12));
                    }
                }
            }
        }
        for e in active_expectations(self.exps, t_us).filter(|e| !e.hidden && e.kind != "parked") {
            out.push(self.local(e.rect).expand(12));
            if t_us < e.settle_us + 40_000 {
                if let Some(prev) = self
                    .exps
                    .iter()
                    .filter(|p| {
                        p.hwnd == e.hwnd && p.t_us < e.t_us && !p.hidden && p.kind != "parked"
                    })
                    .max_by_key(|p| p.t_us)
                {
                    out.push(self.local(prev.rect).expand(12));
                }
            }
        }
        // A managed window the scene does not list (held by a drag, being moved), or one that moved in the last 200 ms
        // (a drag starts moving it before the trace says so), is shown where the OS says it is.
        // OS snapshots are polled every ~35 ms and a dragged window moves ~170 px between two of them, so every
        // snapshot within 70 ms of the frame explains where the window can be in it.
        let before = state_at(self.os, t_us - 200_000);
        // (the snapshot before that range still describes a window that has not moved since)
        let lo = self
            .os
            .partition_point(|snap| snap.t_us < t_us - 70_000)
            .saturating_sub(1);
        let hi = self.os.partition_point(|snap| snap.t_us <= t_us + 70_000);
        let now = state_at(self.os, t_us);
        // A window dragged between two snapshots was also at the points in between (~170 px apart).
        for pair in self.os[lo..hi].windows(2) {
            for w in pair[1]
                .windows
                .iter()
                .filter(|w| !w.minimized && !w.cloaked)
            {
                if !self.managed.contains(&w.hwnd) {
                    continue;
                }
                let Some(a) = pair[0].windows.iter().find(|o| o.hwnd == w.hwnd) else {
                    continue;
                };
                if a.rect == w.rect {
                    continue;
                }
                for k in 1..8 {
                    let l = |p: i32, q: i32| p + (q - p) * k / 8;
                    let r = Rect::new(
                        l(a.rect.x, w.rect.x),
                        l(a.rect.y, w.rect.y),
                        l(a.rect.w, w.rect.w),
                        l(a.rect.h, w.rect.h),
                    );
                    out.push(self.local(r).expand(12));
                }
            }
        }
        for snap in &self.os[lo..hi] {
            for w in snap.windows.iter().filter(|w| !w.minimized && !w.cloaked) {
                if !self.managed.contains(&w.hwnd) {
                    continue;
                }
                let unlisted = !active_expectations(self.exps, t_us).any(|e| e.hwnd == w.hwnd);
                let moved = before
                    .and_then(|b| b.iter().find(|o| o.hwnd == w.hwnd))
                    .is_some_and(|o| o.rect != w.rect)
                    || now
                        .and_then(|n| n.iter().find(|o| o.hwnd == w.hwnd))
                        .is_some_and(|o| o.rect != w.rect);
                if unlisted || moved {
                    out.push(self.local(w.rect).expand(12));
                }
            }
        }
        if self
            .drag_spans
            .iter()
            .any(|(a, b)| t_us >= *a && t_us <= *b)
        {
            let i = self.drag_borders.partition_point(|l| l.t_us <= t_us);
            if let Some(d) = i.checked_sub(1).map(|i| &self.drag_borders[i]) {
                out.push(self.local(d.rect).expand(10));
            }
            let j = self.cues.partition_point(|l| l.t_us <= t_us);
            if let Some(last) = j.checked_sub(1) {
                let t0 = self.cues[last].t_us;
                for c in self.cues[..j].iter().rev().take_while(|c| c.t_us == t0) {
                    for r in [c.held, c.target, c.slot].into_iter().flatten() {
                        out.push(self.local(r).expand(24));
                    }
                }
            }
        }
        let k = self.pointer.partition_point(|p| p.0 <= t_us);
        if let Some(&(_, x, y)) = k.checked_sub(1).map(|k| &self.pointer[k]) {
            let (x, y) = (x - self.origin.0, y - self.origin.1);
            out.push(Rect::new(x - 24, y - 24, 72, 72));
        }
        out
    }

    /// Is some trace event close enough before `t_us` to explain a change of picture?
    fn change_explained(&self, t_us: i64, period_us: i64) -> bool {
        let slack = 100_000 + 2 * period_us;
        let i = self.event_times.partition_point(|&e| e <= t_us);
        if i > 0 && t_us - self.event_times[i - 1] <= slack {
            return true;
        }
        active_expectations(self.exps, t_us)
            .any(|e| t_us <= e.settle_us + 2 * period_us && t_us >= e.t_us)
    }

    fn nearest_trace(&self, t_us: i64) -> String {
        let db = self
            .drag_borders
            .iter()
            .min_by_key(|d| (d.t_us - t_us).abs())
            .map(|d| {
                format!(
                    "DRAGBORDER {:?} at {} ms",
                    d.rect.to_array(),
                    (d.t_us - self.base_us) / 1000
                )
            });
        let ex = self
            .exps
            .iter()
            .min_by_key(|e| (e.t_us - t_us).abs())
            .map(|e| {
                format!(
                    "EXPECT {} {:?} {} at {} ms",
                    e.hwnd,
                    e.rect.to_array(),
                    e.kind,
                    (e.t_us - self.base_us) / 1000
                )
            });
        let cue = self
            .cues
            .iter()
            .min_by_key(|c| (c.t_us - t_us).abs())
            .map(|c| format!("CUE {} at {} ms", c.kind, (c.t_us - self.base_us) / 1000));
        [db, ex, cue]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn report_tracked(&mut self, t: crate::unexpected::Tracked) {
        let flicker = t.frames <= crate::unexpected::FLICKER_MAX_FRAMES;
        let kind = if flicker {
            "flicker"
        } else {
            "unexpected_pixels"
        };
        let screen = self.screen(t.bbox);
        let detail = format!(
            "{} frame(s) ({}..{}), up to {} block(s) = {} px, dominant colour #{:02X}{:02X}{:02X}, bbox screen {:?}; nearest trace: {}",
            t.frames,
            t.first_frame,
            t.last_frame,
            t.max_blocks,
            t.max_blocks * 64,
            t.colour[0],
            t.colour[1],
            t.colour[2],
            screen.to_array(),
            self.nearest_trace(t.first_t_us)
        );
        let f = Finding {
            kind,
            verdict: Verdict::Fail,
            hwnd: None,
            t_us: t.first_t_us,
            frame: Some(t.first_frame),
            expected: None,
            reported: None,
            measured: Some(screen),
            detail,
            crop: Some(t.bbox),
        };
        let img = t.image;
        self.report(f, img.as_ref());
    }

    /// The general check: the frame minus everything the trace explains must be wallpaper; regions are followed over
    /// frames (a region of 3 frames or fewer is a flicker); a changed picture needs a trace event.
    fn check_unexpected(&mut self, img: &Image, t_us: i64, frame: usize, period_us: i64) {
        if !self.has_planor_expectations
            || self.stop_us.is_some_and(|s| t_us >= s)
            || active_expectations(self.exps, t_us).next().is_none()
        {
            self.prev_means = None;
            return;
        }
        let (gw, gh) = (
            (img.w + crate::unexpected::BLOCK - 1) / crate::unexpected::BLOCK,
            (img.h + crate::unexpected::BLOCK - 1) / crate::unexpected::BLOCK,
        );
        // Planor writes its EXPECT / CUE / DRAGBORDER lines a little after the overlay paints (measured: up to ~60 ms),
        // so a picture is also explained by the scene that the trace announces within the next 100 ms.
        let mut rects = self.explained_rects(t_us);
        rects.extend(self.explained_rects(t_us + 100_000));
        // ... and the picture can still show the scene the trace has already replaced (measured: ~70 ms).
        rects.extend(self.explained_rects(t_us - 100_000));
        let mut explained = vec![false; (gw * gh) as usize];
        crate::unexpected::mark_blocks(&mut explained, gw, gh, &rects);
        let regions = crate::unexpected::unexplained_regions(img, &explained);
        let ended = self.unexp.observe(frame, t_us, &regions, img);
        for t in ended {
            self.report_tracked(t);
        }
        // temporal rule: blocks that changed inside explained areas need a trace event close before this frame
        let means = crate::unexpected::block_means(img);
        if let Some(prev) = self.prev_means.take() {
            // pointer and taskbar are masked through `explained_rects`; judge only unexplained-by-event changes
            if !self.change_explained(t_us, period_us) {
                let mut masked = vec![false; (gw * gh) as usize];
                let mut skip = self.taskbars.clone();
                let k = self.pointer.partition_point(|p| p.0 <= t_us);
                for kk in [k.checked_sub(1), k.checked_sub(2)].into_iter().flatten() {
                    let (_, x, y) = self.pointer[kk];
                    let (x, y) = (x - self.origin.0, y - self.origin.1);
                    skip.push(Rect::new(x - 48, y - 48, 120, 120));
                }
                crate::unexpected::mark_blocks(&mut masked, gw, gh, &skip);
                for r in crate::unexpected::changed_regions(&prev, &means, &masked, img) {
                    let screen = self.screen(r.bbox);
                    let f = Finding {
                        kind: "unexpected_change",
                        verdict: Verdict::Fail,
                        hwnd: None,
                        t_us,
                        frame: Some(frame),
                        expected: None,
                        reported: None,
                        measured: Some(screen),
                        detail: format!(
                            "{} block(s) = {} px changed with no trace event in the last {} ms, bbox screen {:?}; nearest trace: {}",
                            r.blocks,
                            r.area(),
                            (100_000 + 2 * period_us) / 1000,
                            screen.to_array(),
                            self.nearest_trace(t_us)
                        ),
                        crop: Some(r.bbox),
                    };
                    self.report(f, Some(img));
                }
            }
        }
        self.prev_means = Some(means);
    }

    /// Verify Planor's drag overlay against the trace: the DRAGBORDER colour must be painted as an outline 1 to 3 px
    /// outside its rectangle (inside the work area, never over the taskbar), and a cue must be painted inside its
    /// target / slot region.
    fn check_overlay(&mut self, img: &Image, t_us: i64, frame: usize) {
        let (db, cues) = self.active_overlay(t_us);
        if db.is_none() && cues.is_empty() {
            return;
        }
        let work = self.local(self.monitor.work);
        let frame_rect = Rect::new(0, 0, img.w, img.h);
        let near = |x: i32, y: i32, rgb: [u8; 3]| {
            img.in_bounds(x, y) && {
                let p = img.rgb(x, y);
                (0..3).all(|k| (p[k] as i32 - rgb[k] as i32).abs() <= 40)
            }
        };
        let mut findings: Vec<Finding> = Vec::new();
        if let Some(d) = db {
            let r0 = self.local(d.rect);
            // The held window can jitter a few pixels around the traced rectangle (the trace is written on scene
            // changes only): judge the best of a few horizontal shifts, so only a clearly missing outline fails.
            let mut best: Option<(usize, usize, usize, Rect)> = None;
            for dx in [0, -2, 2, -4, 4, -6, 6] {
                let r = Rect::new(r0.x + dx, r0.y, r0.w, r0.h);
                let (hit, total, on_taskbar) =
                    drag_border_samples(img, r, d.rgb, work, &self.taskbars);
                if best.is_none_or(|(bh, bt, _, _)| {
                    (hit as f32 / total.max(1) as f32) > (bh as f32 / bt.max(1) as f32)
                }) {
                    best = Some((hit, total, on_taskbar, r));
                }
            }
            let (hit, total, on_taskbar, r) = best.unwrap();
            let hex_rgb = format!("{:02X}{:02X}{:02X}", d.rgb[0], d.rgb[1], d.rgb[2]);
            if total >= 60 && (hit as f32) < 0.6 * total as f32 {
                findings.push(self.overlay_finding(
                    "drag_border",
                    t_us,
                    frame,
                    d.rect,
                    format!(
                        "DRAGBORDER {hex_rgb} is painted on only {hit} of {total} samples 1-3 px outside its rectangle"
                    ),
                    r,
                ));
            }
            if on_taskbar >= 6 {
                findings.push(self.overlay_finding(
                    "drag_border",
                    t_us,
                    frame,
                    d.rect,
                    format!(
                        "DRAGBORDER {hex_rgb} is painted over the taskbar ({on_taskbar} samples)"
                    ),
                    r,
                ));
            }
        }
        for c in cues {
            let Some(region) = c.slot.or(c.target) else {
                continue;
            };
            let local = self
                .local(region)
                .intersection(work)
                .intersection(frame_rect);
            if local.w < 40 || local.h < 40 {
                continue;
            }
            let mut count = 0usize;
            let mut y = local.y;
            while y < local.bottom() {
                let mut x = local.x;
                while x < local.right() {
                    if BORDER_COLOURS.iter().any(|(_, rgb)| near(x, y, *rgb)) {
                        count += 1;
                    }
                    x += 2;
                }
                y += 2;
            }
            if count < 60 {
                findings.push(self.overlay_finding(
                    "cue_painted",
                    t_us,
                    frame,
                    region,
                    format!(
                        "CUE kind={} region {},{} {}x{}: no cue-coloured pixels painted inside it ({count} samples)",
                        c.kind, region.x, region.y, region.w, region.h
                    ),
                    local,
                ));
            }
        }
        for f in findings {
            self.report(f, Some(img));
        }
    }

    fn overlay_finding(
        &self,
        kind: &'static str,
        t_us: i64,
        frame: usize,
        expected: Rect,
        detail: String,
        crop: Rect,
    ) -> Finding {
        Finding {
            kind,
            verdict: Verdict::Fail,
            hwnd: None,
            t_us,
            frame: Some(frame),
            expected: Some(expected),
            reported: None,
            measured: None,
            detail,
            crop: Some(crop),
        }
    }

    fn local(&self, r: Rect) -> Rect {
        Rect::new(r.x - self.origin.0, r.y - self.origin.1, r.w, r.h)
    }

    fn screen(&self, r: Rect) -> Rect {
        Rect::new(r.x + self.origin.0, r.y + self.origin.1, r.w, r.h)
    }

    fn note_near(&self, t_us: i64) -> Option<String> {
        let mut best: Option<(i64, String)> = None;
        for (mt, text) in self.marks {
            let d = (mt - t_us).abs();
            if d <= 5_000_000 && best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((
                    d,
                    format!("mark [+{} ms] {text}", (mt - self.base_us) / 1000),
                ));
            }
        }
        for n in self.notes {
            let d = (n.t_us - t_us).abs();
            if d <= 5_000_000 && best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((
                    d,
                    format!("NOTE [+{} ms] {}", (n.t_us - self.base_us) / 1000, n.text),
                ));
            }
        }
        best.map(|(_, s)| s)
    }

    fn report(&mut self, mut f: Finding, img: Option<&Image>) {
        // A drag shows a translucent drop cue (drawn over the work area and the taskbar) and a drag border around the
        // held window (held rect + border width); neither is a tile outline. With CUE / DRAGBORDER trace lines only
        // findings inside those regions are exempt (the overlay itself is verified by `check_overlay`); an older
        // trace without those lines exempts the whole drag.
        let in_drag = self
            .drag_spans
            .iter()
            .any(|(a, b)| f.t_us >= *a && f.t_us <= *b);
        let span_start = self
            .drag_spans
            .iter()
            .find(|(a, b)| f.t_us >= *a && f.t_us <= *b)
            .map(|(a, _)| *a);
        let span_has_lines = span_start.is_some_and(|start| {
            self.cues
                .iter()
                .any(|c| c.t_us >= start && c.t_us <= f.t_us)
                || self
                    .drag_borders
                    .iter()
                    .any(|d| d.t_us >= start && d.t_us <= f.t_us)
        });
        let exempt = if !span_has_lines {
            in_drag // this drag declares no overlay in the trace (e.g. StackExit): not judged
        } else {
            in_drag
                && f.measured.is_some_and(|m| {
                    let m = self.local(m);
                    let start = self
                        .drag_spans
                        .iter()
                        .find(|(a, b)| f.t_us >= *a && f.t_us <= *b)
                        .map_or(f.t_us, |(a, _)| *a);
                    self.drag_borders
                        .iter()
                        .filter(|d| d.t_us >= start && d.t_us <= f.t_us)
                        .any(|d| m.overlap_area(self.local(d.rect).expand(8)) > 0)
                        || self
                            .cues
                            .iter()
                            .filter(|c| c.t_us >= start && c.t_us <= f.t_us)
                            .any(|c| {
                                [c.target, c.slot, c.held]
                                    .into_iter()
                                    .flatten()
                                    .any(|r| m.overlap_area(self.local(r).expand(24)) > 0)
                            })
                })
        };
        if f.kind == "border" && f.verdict == Verdict::Fail && exempt {
            f.verdict = Verdict::Unmeasurable;
            f.detail = format!(
                "drag in progress (drop cue / held-window drag border are not tile outlines; not judged): {}",
                f.detail
            );
        }
        if matches!(f.kind, "border" | "border_missing")
            && self.stop_us.is_some_and(|s| f.t_us >= s)
        {
            return;
        }
        let key = if f.kind == "border" {
            // One report per distinct stray border location; a static false positive must not
            // reappear every sample.
            format!(
                "border|{}|{:?}",
                f.verdict.as_str(),
                f.measured.map(|r| r.to_array())
            )
        } else if f.kind == "lag" || f.kind == "startup_latency" {
            format!(
                "lag|{}|{:?}|{}",
                f.verdict.as_str(),
                f.expected.map(|r| r.to_array()),
                f.t_us / 500_000
            )
        } else if f.kind == "border_missing" {
            format!(
                "border_missing|{:?}|{:?}",
                f.hwnd,
                f.expected.map(|r| r.to_array())
            )
        } else if f.kind == "exact_pixels" {
            format!("{}|{:?}|{}", f.kind, f.frame, f.verdict.as_str())
        } else if f.kind == "frame_coverage" {
            format!(
                "{}|{:?}|{}|{}",
                f.kind,
                f.frame,
                f.verdict.as_str(),
                f.detail
            )
        } else {
            format!(
                "{}|{:?}|{}|{}",
                f.kind,
                f.hwnd,
                f.verdict.as_str(),
                f.t_us / 500_000
            )
        };
        if f.verdict != Verdict::Pass && self.dedupe.insert(key, ()).is_some() {
            return;
        }
        if !self.cfg.strict_frames && self.checks.len() >= 6000 {
            return;
        }
        let id = *self.next_id;
        *self.next_id += 1;
        let note = self.note_near(f.t_us);
        let extra = std::mem::take(&mut self.extra);
        let mut suspect = None;
        let mut monitor_png = None;
        if f.verdict != Verdict::Pass {
            if let Some(img) = img {
                let crop = f
                    .crop
                    .unwrap_or(Rect::new(0, 0, img.w, img.h))
                    .expand(48)
                    .clamp_to(Rect::new(0, 0, img.w, img.h));
                if !crop.is_empty() {
                    let crop_img = img.crop(crop);
                    let path = self.suspects_dir.join(format!("suspect-{id}.png"));
                    if image::write_png(&path, &crop_img.scaled_to_width(1200)).is_ok() {
                        suspect = Some(format!(
                            "suspects/{}",
                            path.file_name().unwrap().to_string_lossy()
                        ));
                    }
                }
                let thumb = img.scaled_to_width(640);
                let thumb_path = self.suspects_dir.join(format!("suspect-{id}-monitor.png"));
                if image::write_png(&thumb_path, &thumb).is_ok() {
                    monitor_png = Some(format!(
                        "suspects/{}",
                        thumb_path.file_name().unwrap().to_string_lossy()
                    ));
                }
            }
            self.suspects.push(Suspect {
                check_id: id,
                monitor: self.monitor.index,
                frame_index: f.frame,
                time_qpc_us: f.t_us,
                time_ms: (f.t_us - self.base_us) / 1000,
                kind: f.kind.to_string(),
                verdict: f.verdict.as_str().to_string(),
                detail: f.detail.clone(),
                note: note.clone(),
                expected: f.expected,
                measured: f.measured,
                crop: suspect.clone(),
                monitor_png,
                nearby_events: Vec::new(),
            });
        }
        let diff_er = match (f.expected, f.reported) {
            (Some(e), Some(r)) => Some(e.max_side_diff(r)),
            _ => None,
        };
        let diff_em = match (f.expected, f.measured) {
            (Some(e), Some(m)) => Some(e.max_side_diff(m)),
            _ => None,
        };
        let diff_rm = match (f.reported, f.measured) {
            (Some(r), Some(m)) => Some(r.max_side_diff(m)),
            _ => None,
        };
        self.checks.push(Check {
            id,
            kind: f.kind.to_string(),
            verdict: f.verdict.as_str().to_string(),
            monitor: self.monitor.index,
            hwnd: f.hwnd,
            frame_index: f.frame,
            time_qpc_us: f.t_us,
            time_ms: (f.t_us - self.base_us) / 1000,
            expected: f.expected,
            reported: f.reported,
            measured: f.measured,
            diff_expected_reported_px: diff_er,
            diff_expected_measured_px: diff_em,
            diff_reported_measured_px: diff_rm,
            detail: f.detail,
            note,
            suspect,
            duration_ms: extra.duration_ms,
            arrival_ms: extra.arrival_ms,
            late_ms: extra.late_ms,
            severity: f.verdict.severity(),
        });
    }

    fn check_position(&mut self, img: &Image, exp_idx: usize, t_us: i64, frame: usize) {
        let exp = self.exps[exp_idx].clone();
        if exp.hidden || exp.kind == "parked" {
            return;
        }
        let expected = exp.rect;
        let mut reported = os_rect_at(self.os, exp.hwnd, t_us);
        // The OS snapshot is polled every ~35 ms: a window that moved just before this frame can still show its old
        // rectangle. When the next snapshot (within 100 ms) already reports the expected one, use that.
        if reported.is_some_and(|r| r != exp.rect) {
            let later = self
                .os
                .iter()
                .find(|snap| snap.t_us > t_us && snap.t_us <= t_us + 100_000)
                .and_then(|snap| snap.windows.iter().find(|w| w.hwnd == exp.hwnd))
                .map(|w| w.rect);
            if later == Some(exp.rect) {
                reported = later;
            }
        }
        // Planor parks the real window off every monitor and shows a stand-in image of it (screen-edge peeks,
        // group previews). The OS rectangle is then the parking spot by design; only the picture can be
        // compared with the expected rectangle.
        let mon = Rect::new(
            self.monitor.rect.x,
            self.monitor.rect.y,
            self.monitor.rect.w,
            self.monitor.rect.h,
        );
        let parked =
            reported.is_some_and(|r| r.overlap_area(mon) == 0) && expected.overlap_area(mon) > 0;
        let reported_for_verdict = if parked { Some(expected) } else { reported };
        let local = self.local(expected);
        let frame_rect = Rect::new(0, 0, img.w, img.h);
        let visible = local.intersection(frame_rect);
        if local.w < 16 || local.h < 16 || visible.area() * 2 < local.area().max(1) {
            let percent = if local.area() > 0 {
                visible.area() * 100 / local.area()
            } else {
                0
            };
            self.report(
                Finding {
                    kind: "position",
                    verdict: Verdict::Unmeasurable,
                    hwnd: Some(exp.hwnd),
                    t_us,
                    frame: Some(frame),
                    expected: Some(expected),
                    reported,
                    measured: None,
                    detail: format!(
                        "expected rectangle is mostly off this monitor ({percent}% visible); its parked stand-in is not measurable here"
                    ),
                    crop: Some(local),
                },
                Some(img),
            );
            return;
        }
        let fit = image::fit_outline(
            img,
            local,
            self.cfg.edge_search_px,
            self.cfg.min_edge_score,
            &self.layout,
        );
        let measured = fit.measured.map(|m| self.screen(m));
        let (mut verdict, mut detail) = position_verdict(
            expected,
            reported_for_verdict,
            measured,
            self.cfg.position_tolerance_px,
            fit.score,
        );
        if self.cfg.strict_frames && fit.sides.iter().any(|&measured| !measured) {
            verdict = Verdict::Unmeasurable;
            detail = format!(
                "not all four rectangle sides were measured: {:?}",
                fit.sides
            );
        }
        if parked {
            if verdict == Verdict::Fail {
                // A parked window's stand-in may be occluded or drawn elsewhere; a mismatch is not
                // proof that Planor's placement is wrong. Prefer unmeasurable over a wrong fail.
                verdict = Verdict::Unmeasurable;
                detail = format!(
                    "stand-in image does not sit at the expected rectangle ({detail}); the real window is parked off-screen"
                );
            } else if verdict == Verdict::Unmeasurable && fit.measured.is_none() {
                detail = "stand-in image not visible at the expected rectangle".into();
            } else if verdict == Verdict::Pass {
                detail = "(window parked off-screen; measured its stand-in image)".into();
            }
        }
        if verdict == Verdict::Pass {
            // Keep the evidence for a pass too: which sides were measured and how.
            if !fit.notes.is_empty() || !fit.reason.is_empty() {
                let mut evidence = format!("measured: {}", fit.notes.join("; "));
                if !fit.reason.is_empty() {
                    evidence.push_str(&format!("; unmeasured: {}", fit.reason));
                }
                detail = evidence;
            }
        } else if !fit.reason.is_empty() {
            detail = if detail.is_empty() {
                fit.reason.clone()
            } else {
                format!("{detail}; {}", fit.reason)
            };
        }
        if verdict == Verdict::Fail && !fit.notes.is_empty() {
            detail = format!("{detail} [{}]", fit.notes.join(", "));
        }
        self.report(
            Finding {
                kind: "position",
                verdict,
                hwnd: Some(exp.hwnd),
                t_us,
                frame: Some(frame),
                expected: Some(expected),
                reported,
                measured,
                detail,
                crop: Some(local),
            },
            Some(img),
        );
    }

    fn check_interior(&mut self, img: &Image, exp_idx: usize, t_us: i64, frame: usize) {
        let exp = self.exps[exp_idx].clone();
        if exp.hidden || exp.kind == "parked" {
            return;
        }
        // A window that has not been placed yet shows the desktop where its interior will be: that is the
        // lag (or startup latency) finding, not a window that "may not be painting".
        if !self.cfg.strict_frames && !self.arrived(exp_idx, t_us) {
            self.interior_run.remove(&exp.hwnd);
            return;
        }
        let local = self.local(exp.rect).inset(6);
        if local.is_empty() || local.intersection(Rect::new(0, 0, img.w, img.h)).is_empty() {
            return;
        }
        let background = image::surrounding_luminance(img, local);
        let (class, stats) = image::classify_interior(img, local, background);
        let state = match class {
            Interior::Black => "black",
            Interior::Flat => "flat",
            Interior::Ok => {
                self.interior_run.remove(&exp.hwnd);
                return;
            }
            Interior::Unmeasurable => {
                self.interior_run.remove(&exp.hwnd);
                if self
                    .interior_reported
                    .get(&exp.hwnd)
                    .is_none_or(|&last| t_us - last > 2_000_000)
                {
                    self.interior_reported.insert(exp.hwnd, t_us);
                    self.report(
                        Finding {
                            kind: "interior",
                            verdict: Verdict::Unmeasurable,
                            hwnd: Some(exp.hwnd),
                            t_us,
                            frame: Some(frame),
                            expected: Some(exp.rect),
                            reported: os_rect_at(self.os, exp.hwnd, t_us),
                            measured: None,
                            detail: format!(
                                "interior does not separate from the background (mean {:.1}, sd {:.1})",
                                stats.mean, stats.std_dev
                            ),
                            crop: Some(local),
                        },
                        Some(img),
                    );
                }
                return;
            }
        };
        let entry = self
            .interior_run
            .entry(exp.hwnd)
            .or_insert((state.to_string(), t_us));
        if entry.0 != state {
            *entry = (state.to_string(), t_us);
        }
        let duration = t_us - entry.1;
        if duration >= (self.cfg.black_flat_ms as i64) * 1000
            && self
                .interior_reported
                .get(&exp.hwnd)
                .is_none_or(|&last| t_us - last > 2_000_000)
        {
            self.interior_reported.insert(exp.hwnd, t_us);
            self.report(
                Finding {
                    kind: "interior",
                    verdict: Verdict::Fail,
                    hwnd: Some(exp.hwnd),
                    t_us,
                    frame: Some(frame),
                    expected: Some(exp.rect),
                    reported: os_rect_at(self.os, exp.hwnd, t_us),
                    measured: None,
                    detail: format!(
                        "interior {state} for {} ms (mean {:.1}, sd {:.1}); window may not be painting",
                        duration / 1000,
                        stats.mean,
                        stats.std_dev
                    ),
                    crop: Some(local),
                },
                Some(img),
            );
        }
    }

    fn check_borders(&mut self, img: &Image, t_us: i64, frame: usize) {
        if !self.has_planor_expectations {
            return;
        }
        // A border animates with its tile; while any expected tile is still moving it is not on the
        // target outline yet, which is not a misplaced border.
        if !all_settled(self.exps, t_us) {
            return;
        }
        // Nor is a window that has not arrived yet (the first scene after the daemon start) on its outline.
        if !self.cfg.strict_frames && !self.all_arrived(t_us) {
            return;
        }
        self.sample_environment(img, t_us, frame);
        let boxes = image::find_border_boxes(
            img,
            &BORDER_COLOURS,
            self.cfg.border_colour_tolerance,
            40,
            24,
        );
        if boxes.is_empty() {
            if self.cfg.strict_frames {
                self.report(
                    Finding {
                        kind: "border_coverage",
                        verdict: Verdict::Unmeasurable,
                        hwnd: None,
                        t_us,
                        frame: Some(frame),
                        expected: None,
                        reported: None,
                        measured: None,
                        detail: "no border-colour pixels found for an expected settled tile".into(),
                        crop: None,
                    },
                    Some(img),
                );
            }
            return;
        }
        let expected: Vec<Rect> = active_expectations(self.exps, t_us)
            .filter(|e| !e.hidden && e.kind != "parked")
            .map(|e| self.local(e.rect))
            .collect();
        let work = self.local(self.monitor.work);
        // `taskbars` is already stored in monitor-local coordinates.
        let taskbars: Vec<Rect> = self.taskbars.clone();
        let mut any_on_outline = false;
        for b in &boxes {
            // A thin line in a border colour (an Explorer selection row, an underline) is only called a stray
            // border when it is over the taskbar or outside the work area; "not on any tile outline" needs a
            // box that is large in both directions and has at least 3 of its 4 sides, because lines and
            // partial frames of that colour are common window content (`image::judge_border_box`).
            let name = BORDER_COLOURS[b.colour].0;
            let hex = hex(BORDER_COLOURS[b.colour].1);
            let (geometry, stray) = image::judge_border_box(
                img,
                b,
                BORDER_COLOURS[b.colour].1,
                &expected,
                work,
                &taskbars,
                self.cfg.border_tolerance_px,
                self.cfg.border_colour_tolerance,
            );
            let (verdict, detail) = match geometry {
                image::BorderVerdict::OnOutline => {
                    any_on_outline = true;
                    continue;
                }
                image::BorderVerdict::OverTaskbar => (
                    Verdict::Fail,
                    format!(
                        "{name} border ({hex}) painted over the taskbar at {},{} {}x{}",
                        b.rect.x, b.rect.y, b.rect.w, b.rect.h
                    ),
                ),
                image::BorderVerdict::OutsideWorkArea => (
                    Verdict::Fail,
                    format!(
                        "{name} border ({hex}) outside the monitor work area at {},{} {}x{}",
                        b.rect.x, b.rect.y, b.rect.w, b.rect.h
                    ),
                ),
                image::BorderVerdict::NotOnOutline if !stray => continue,
                image::BorderVerdict::NotOnOutline => (
                    Verdict::Fail,
                    format!(
                        "{name} border ({hex}) not on any expected tile outline at {},{} {}x{}",
                        b.rect.x, b.rect.y, b.rect.w, b.rect.h
                    ),
                ),
            };
            self.report(
                Finding {
                    kind: "border",
                    verdict,
                    hwnd: None,
                    t_us,
                    frame: Some(frame),
                    expected: None,
                    reported: None,
                    measured: Some(self.screen(b.rect)),
                    detail,
                    crop: Some(b.rect),
                },
                Some(img),
            );
        }
        if any_on_outline {
            self.saw_border = true;
        }
        // Missing border (only once Planor has been seen painting borders at all, so a config with
        // borders disabled is not reported as broken): the foreground managed tile should carry a
        // border in one of Planor's colours on its outline.
        if self.saw_border
            && let Some(fg_hwnd) = state_at(self.os, t_us)
                .and_then(|w| w.iter().find(|w| w.foreground))
                .map(|w| w.hwnd)
            && let Some(exp) = active_expectations(self.exps, t_us).find(|e| {
                e.hwnd == fg_hwnd
                    && !e.hidden
                    && e.kind == "tile"
                    && e.rect.w >= 64
                    && e.rect.h >= 64
                    && t_us >= e.settle_us
            })
        {
            let local = self.local(exp.rect);
            let covered = boxes.iter().any(|b| {
                image::outline_coverage(
                    img,
                    b.rect,
                    BORDER_COLOURS[b.colour].1,
                    self.cfg.border_colour_tolerance,
                    &[local],
                    self.cfg.border_tolerance_px,
                ) >= 0.9
            });
            if !covered {
                self.report(
                    Finding {
                        kind: "border_missing",
                        verdict: Verdict::Fail,
                        hwnd: Some(exp.hwnd),
                        t_us,
                        frame: Some(frame),
                        expected: Some(exp.rect),
                        reported: None,
                        measured: None,
                        detail:
                            "the focused tile has no Planor border colour on its expected outline"
                                .into(),
                        crop: Some(local),
                    },
                    Some(img),
                );
            }
        }
    }

    fn observe_frame(&mut self, img: &Image, t_us: i64, frame: usize) {
        let summary = image::summarize(img);
        let active = active_expectations(self.exps, t_us).next().is_some();
        if self
            .black
            .observe(summary.mean < 3.0 && active, t_us, self.cfg.black_flat_ms)
        {
            self.report(
                Finding {
                    kind: "monitor_black",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us,
                    frame: Some(frame),
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "monitor is black (mean luminance {:.1}) for at least {} ms while windows should be visible",
                        summary.mean, self.cfg.black_flat_ms
                    ),
                    crop: None,
                },
                Some(img),
            );
        }
        if let Some(prev) = &self.prev_summary {
            if image::is_static(prev, &summary) {
                let start = *self.frozen_start.get_or_insert(self.prev_t);
                if !self.frozen_reported && t_us - start >= (self.cfg.black_flat_ms as i64) * 1000 {
                    // A window moved/resized (or the pointer moved here) and the monitor still did not
                    // change for the threshold afterwards: that is a freeze.
                    let frozen = frozen_since(
                        self.activity,
                        start,
                        t_us,
                        (self.cfg.black_flat_ms as i64) * 1000,
                    );
                    if let Some(start) = frozen.filter(|s| *s >= self.startup_end_us) {
                        self.frozen_reported = true;
                        let start_frame = frame_index(self.times, start);
                        self.report(
                            Finding {
                                kind: "monitor_frozen",
                                verdict: Verdict::Fail,
                                hwnd: None,
                                t_us: start,
                                frame: Some(start_frame),
                                expected: None,
                                reported: None,
                                measured: None,
                                detail: format!(
                                    "no pixel change for at least {} ms while input or windows were changing",
                                    self.cfg.black_flat_ms
                                ),
                                crop: None,
                            },
                            Some(img),
                        );
                    }
                }
            } else {
                self.frozen_start = None;
                self.frozen_reported = false;
            }
        }
        self.prev_summary = Some(summary);
        self.prev_t = t_us;
    }

    fn observe_lag(&mut self, img: &Image, track: usize, present_us: i64, stall_us: i64) {
        let origin = self.origin;
        let cfg = self.cfg;
        let layout = &self.layout;
        self.lag[track].observe(img, origin, present_us, stall_us, cfg, layout);
    }

    fn finish_lag(&mut self) {
        for i in 0..self.lag.len() {
            if self.lag[i].reported {
                continue;
            }
            let from_us = self.lag[i].expect_us.unwrap_or(self.lag[i].event_us);
            let until_us = match self.lag[i].latency_us {
                Some(latency) => self.lag[i].event_us + latency,
                None => self.lag[i].event_us + 1_000_000,
            };
            let until_us = if self.lag[i].startup {
                self.lag[i].watch_end_us()
            } else {
                until_us
            };
            let lost_during = self.overlaps_lost(from_us, until_us);
            if self.lag[i].startup {
                // First scene after the daemon start: the arrival time is reported as a number and fails only
                // above STARTUP_LATENCY_MS; it is never held to the strict lag-against-animation threshold.
                let arrival_ms = self.lag[i].arrival_us.map(|a| a / 1000);
                let verdict = startup_verdict(
                    arrival_ms,
                    lost_during,
                    self.lag[i].max_score >= self.cfg.min_edge_score,
                );
                let detail = match arrival_ms {
                    Some(a) if lost_during && a > STARTUP_LATENCY_MS => format!(
                        "startup: the window reached its rectangle {a} ms after Planor's EXPECT line, but frames are missing in that window, so this is only an upper bound"
                    ),
                    Some(a) => format!(
                        "startup (first scene after the daemon start): the window reached the expected rectangle {a} ms after Planor's EXPECT line (limit {STARTUP_LATENCY_MS} ms; the GPU overlay and window capture sources are built before the first placement)"
                    ),
                    None if lost_during => "startup: capture was lost or frames were dropped while the first scene was being measured; the arrival is not known".to_string(),
                    None => format!(
                        "startup: the window was not measured at the expected rectangle within {} ms of Planor's EXPECT line (limit {STARTUP_LATENCY_MS} ms, best edge score {:.3})",
                        STARTUP_WATCH_US / 1000,
                        self.lag[i].max_score
                    ),
                };
                self.extra.arrival_ms = arrival_ms;
                let target = self.lag[i].target;
                let expect_us = self.lag[i].expect_us.unwrap_or(self.lag[i].event_us);
                self.lag[i].reported = true;
                self.report(
                    Finding {
                        kind: "startup_latency",
                        verdict,
                        hwnd: None,
                        t_us: expect_us,
                        frame: None,
                        expected: Some(target),
                        reported: None,
                        measured: None,
                        detail,
                        crop: None,
                    },
                    None,
                );
                continue;
            }
            // The rotated-monitor allowance is the recorder's own stall on the arrival frame (zero when unrotated).
            let stall_us = self.lag[i].arrival_stall_us;
            let lag_ms = if self.lag[i].covered {
                self.cfg.lag_ms.max(COVER_MAX_MS)
            } else {
                self.cfg.lag_ms
            };
            let limit_us = lag_limit_us(lag_ms, stall_us);
            let limit_detail = if stall_us > 0 {
                format!(
                    "threshold {} ms + {} ms recorder stall on the arrival frame (rotated monitor)",
                    lag_ms,
                    stall_us / 1000
                )
            } else {
                format!(
                    "threshold {} ms{}",
                    lag_ms,
                    if self.lag[i].covered {
                        " (window transferred from another monitor: Planor shows its cover for up to 340 ms)"
                    } else {
                        ""
                    }
                )
            };
            let verdict = match self.lag[i].latency_us {
                Some(latency) if latency <= limit_us => Verdict::Pass,
                // Frames are missing in the window: the arrival is only an upper bound.
                Some(_) if lost_during => Verdict::Unmeasurable,
                Some(_) => Verdict::Fail,
                None if lost_during => Verdict::Unmeasurable,
                None if self.lag[i].max_score < self.cfg.min_edge_score => Verdict::Unmeasurable,
                None => Verdict::Fail,
            };
            let detail = match self.lag[i].latency_us {
                Some(latency) if lost_during && latency > limit_us => format!(
                    "first matching frame was {} ms after the end of the animation, but frames are missing in that window (lost capture or dropped frames), so the arrival is only an upper bound",
                    latency / 1000
                ),
                Some(latency) => match self.lag[i].arrival_us {
                    Some(arrival) => format!(
                        "window reached the expected rectangle {} ms after Planor's EXPECT line (animation {} ms), i.e. {:+} ms against the end of the animation ({limit_detail})",
                        arrival / 1000,
                        self.lag[i].animate_ms,
                        latency / 1000
                    ),
                    None => format!(
                        "window reached the expected rectangle after {} ms ({limit_detail})",
                        latency / 1000
                    ),
                },
                None if lost_during => "capture was lost or frames were dropped while this move was being measured; the arrival is not known".to_string(),
                None => format!(
                    "window was not measured at the expected rectangle within 1 s (best edge score {:.3})",
                    self.lag[i].max_score
                ),
            };
            self.extra.arrival_ms = self.lag[i].arrival_us.map(|a| a / 1000);
            self.extra.late_ms = self.lag[i].latency_us.map(|l| l / 1000);
            let target = self.lag[i].target;
            let event_us = self.lag[i].event_us;
            self.lag[i].reported = true;
            self.report(
                Finding {
                    kind: "lag",
                    verdict,
                    hwnd: None,
                    t_us: event_us,
                    frame: None,
                    expected: Some(target),
                    reported: None,
                    measured: None,
                    detail,
                    crop: None,
                },
                None,
            );
        }
    }

    fn finish_black(&mut self, end_us: i64) {
        if self.black.reported {
            return;
        }
        if let Some(start) = self.black.start_us
            && end_us - start >= (self.cfg.black_flat_ms as i64) * 1000
            && active_expectations(self.exps, start).next().is_some()
        {
            self.black.reported = true;
            self.report(
                Finding {
                    kind: "monitor_black",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: start,
                    frame: None,
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "monitor was black for at least {} ms while windows should be visible",
                        self.cfg.black_flat_ms
                    ),
                    crop: None,
                },
                None,
            );
        }
    }

    fn finish_frozen(&mut self, end_us: i64) {
        if self.frozen_reported {
            return;
        }
        if let Some(start) = self.frozen_start
            && end_us - start >= (self.cfg.black_flat_ms as i64) * 1000
        {
            let frozen = frozen_since(
                self.activity,
                start,
                end_us,
                (self.cfg.black_flat_ms as i64) * 1000,
            );
            if let Some(start) = frozen.filter(|s| *s >= self.startup_end_us) {
                self.frozen_reported = true;
                self.report(
                        Finding {
                            kind: "monitor_frozen",
                            verdict: Verdict::Fail,
                            hwnd: None,
                            t_us: start,
                            frame: None,
                            expected: None,
                            reported: None,
                            measured: None,
                            detail: format!(
                                "no pixel change for at least {} ms while input or windows were changing",
                                self.cfg.black_flat_ms
                            ),
                            crop: None,
                        },
                        None,
                    );
            }
        }
    }
}

fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

fn push_job(jobs: &mut BTreeMap<usize, Vec<Job>>, times: &[i64], t_us: i64, job: Job) {
    let i = frame_index(times, t_us);
    if i < times.len() {
        jobs.entry(i).or_default().push(job);
    }
}

fn build_jobs(
    exps: &[Exp],
    os: &[OsSnapshot],
    times: &[i64],
    end_us: i64,
    cfg: &Config,
    monitor_rect: Rect,
) -> (BTreeMap<usize, Vec<Job>>, Vec<LagTrack>, Vec<Option<usize>>) {
    let mut jobs: BTreeMap<usize, Vec<Job>> = BTreeMap::new();
    let mut lag: Vec<LagTrack> = Vec::new();
    // The lag track that follows each expectation's arrival (None: it was already in place, nothing to wait for).
    let mut exp_track: Vec<Option<usize>> = vec![None; exps.len()];

    if cfg.strict_frames {
        for (frame, &t) in times.iter().enumerate() {
            let mut active = false;
            for (ei, e) in exps.iter().enumerate() {
                if e.hidden || e.kind == "parked" || t < e.settle_us || t >= e.end_us {
                    continue;
                }
                active = true;
                jobs.entry(frame)
                    .or_default()
                    .push(Job::Position { exp: ei, t_us: t });
                jobs.entry(frame)
                    .or_default()
                    .push(Job::Interior { exp: ei, t_us: t });
            }
            if active {
                jobs.entry(frame).or_default().push(Job::Border { t_us: t });
            }
        }
    } else {
        for (ei, e) in exps.iter().enumerate() {
            if e.settle_us >= end_us || e.hidden || e.kind == "parked" {
                continue;
            }
            // Three position samples after the animation has settled.
            let mut t = e.settle_us + 80_000;
            let mut n = 0;
            while t < e.end_us && n < 3 {
                push_job(&mut jobs, times, t, Job::Position { exp: ei, t_us: t });
                t += 400_000;
                n += 1;
            }
            // Interior sampling every 150 ms, capped, to catch black/flat for > 300 ms.
            let mut t = e.settle_us;
            // The startup scene may take up to STARTUP_LATENCY_MS to arrive; sample past that so the interior is
            // still looked at after the window is in place.
            let extra = if e.startup { STARTUP_WATCH_US } else { 0 };
            let limit = e.end_us.min(e.t_us + 2_500_000 + extra);
            let mut n = 0;
            while t < limit && n < 18 + (extra / 150_000) as usize {
                push_job(&mut jobs, times, t, Job::Interior { exp: ei, t_us: t });
                t += 150_000;
                n += 1;
            }
        }

        // Border colour checks: a global scan every 400 ms while anything is expected.
        let start = exps
            .first()
            .map(|e| e.settle_us)
            .unwrap_or_else(|| times.first().copied().unwrap_or(0));
        let mut t = start;
        let mut n = 0;
        while t < end_us && n < 240 {
            push_job(&mut jobs, times, t, Job::Border { t_us: t });
            t += 400_000;
            n += 1;
        }
    }

    // Lag from EXPECT changes: the window should be at the new rect after its animation.
    let mut last: HashMap<i64, (Rect, i64)> = HashMap::new();
    let mut changes = 0;
    for (ei, e) in exps.iter().enumerate() {
        if e.hidden || e.kind == "parked" || e.kind == "os" || e.clamped {
            continue;
        }
        // A window that was not expected for a while (dragged by hand, then dropped back where it was)
        // has to arrive again, even at the same rectangle.
        let changed = last.get(&e.hwnd).is_none_or(|(r, until_us)| {
            *until_us < e.t_us || r.max_side_diff(e.rect) > cfg.position_tolerance_px
        });
        last.insert(e.hwnd, (e.rect, e.end_us));
        // Under the fingers the target moves every few milliseconds with no animation: there is nothing to
        // arrive at. The scene that ends the gesture (not live) is tracked against the last live rectangle.
        if e.live {
            continue;
        }
        if !changed || e.rect.overlap_area(monitor_rect) == 0 {
            continue;
        }
        // A target that is mostly off this monitor (a strip scrolled out of view) cannot be measured
        // here; the position check reports it as unmeasurable.
        if e.rect.overlap_area(monitor_rect) * 2 < e.rect.area().max(1) {
            continue;
        }
        if changes >= 80 {
            break;
        }
        changes += 1;
        let event_us = e.t_us + e.animate_ms as i64 * 1000;
        let track = lag.len();
        let mut tr = LagTrack::new(e.rect, event_us)
            .with_expect(e.t_us, e.animate_ms)
            .with_startup(e.startup);
        tr.covered = e.cover;
        let watch = tr.watch_us();
        lag.push(tr);
        exp_track[ei] = Some(track);
        // Watch from the EXPECT line on, so the arrival time is measured and not only the part of
        // it that falls after the animation should have ended.
        let start = e.t_us;
        let from = frame_index(times, start);
        let to = frame_index(times, start + watch);
        for i in from..to.min(times.len()) {
            jobs.entry(i).or_default().push(Job::Lag { track });
        }
    }

    // Lag from OS rect changes for windows Planor does not manage (no EXPECT for that window).
    let expected_hwnds: HashMap<i64, ()> = exps.iter().map(|e| (e.hwnd, ())).collect();
    let mut last_os: HashMap<i64, (Rect, i64)> = HashMap::new();
    let mut os_changes = 0;
    for snap in os {
        for w in &snap.windows {
            if expected_hwnds.contains_key(&w.hwnd) || w.cloaked || w.minimized {
                continue;
            }
            if w.rect.overlap_area(monitor_rect) == 0 {
                continue;
            }
            if let Some((prev, since)) = last_os.get(&w.hwnd).copied() {
                if prev.max_side_diff(w.rect) > cfg.position_tolerance_px
                    && snap.t_us - since >= 200_000
                {
                    if os_changes >= 40 {
                        break;
                    }
                    os_changes += 1;
                    let track = lag.len();
                    lag.push(LagTrack::new(w.rect, snap.t_us));
                    let from = frame_index(times, snap.t_us);
                    let to = frame_index(times, snap.t_us + 1_000_000);
                    for i in from..to.min(times.len()) {
                        jobs.entry(i).or_default().push(Job::Lag { track });
                    }
                    last_os.insert(w.hwnd, (w.rect, snap.t_us));
                } else if prev.max_side_diff(w.rect) > cfg.position_tolerance_px {
                    last_os.insert(w.hwnd, (w.rect, snap.t_us));
                }
            } else {
                last_os.insert(w.hwnd, (w.rect, snap.t_us));
            }
        }
    }

    (jobs, lag, exp_track)
}

/// Compare decoded RGB pixels with a test-authored expected frame. Alpha is not a screen pixel.
#[allow(dead_code)]
fn exact_rgb_mismatch(
    expected: &Image,
    actual: &Image,
) -> Result<(usize, Option<(i32, i32)>), String> {
    exact_rgb_mismatch_tol(expected, actual, None)
}

/// Like `exact_rgb_mismatch`, with an optional per-pixel per-channel tolerance (blended overlays only).
fn exact_rgb_mismatch_tol(
    expected: &Image,
    actual: &Image,
    tol: Option<&[u8]>,
) -> Result<(usize, Option<(i32, i32)>), String> {
    if (expected.w, expected.h) != (actual.w, actual.h) {
        return Err(format!(
            "expected image is {}x{}, captured frame is {}x{}",
            expected.w, expected.h, actual.w, actual.h
        ));
    }
    let mut count = 0;
    let mut first = None;
    let mut covered = 0usize;
    for (index, (want, got)) in expected
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.bgra.chunks_exact(4))
        .enumerate()
    {
        match want[3] {
            0 => continue, // Explicitly outside this frame's visual contract.
            255 => covered += 1,
            alpha => {
                return Err(format!(
                    "expected pixel {index} has partial alpha {alpha}; only 0 or 255 is allowed"
                ));
            }
        }
        let t = tol.map_or(0, |t| t[index]);
        if want[..3]
            .iter()
            .zip(&got[..3])
            .any(|(a, b)| a.abs_diff(*b) > t)
        {
            count += 1;
            if first.is_none() {
                first = Some(((index as i32) % actual.w, (index as i32) / actual.w));
            }
        }
    }
    if covered == 0 {
        return Err("expected frame contains no covered pixels".into());
    }
    Ok((count, first))
}

/// Test-authored description of what a monitor must show, independent of the captured video.
/// `contract.json` in the recording directory (or `visual_contract` in the config):
/// `{"monitors": {"0": [{"from_mark": "a", "to_mark": "b", "background": [0,0,90],
///   "elements": [{"rect": [x,y,w,h], "rgb": [r,g,b]}], "masks": [[x,y,w,h]], "mask_all": false}]}}`
/// Rects are monitor-local pixels. Times are `from_ms`/`to_ms` since recording start or marker names.
#[derive(serde::Deserialize, Clone, Debug)]
pub struct VisualContract {
    pub monitors: HashMap<String, Vec<ContractSegment>>,
}

#[derive(serde::Deserialize, Clone, Debug, Default)]
pub struct ContractSegment {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub from_mark: Option<String>,
    pub to_mark: Option<String>,
    pub background: Option<[u8; 3]>,
    #[serde(default)]
    pub elements: Vec<ContractElement>,
    /// Further layers, bottom to top, drawn after `elements`: later layers are above earlier ones.
    #[serde(default)]
    pub layers: Vec<ContractLayer>,
    /// Every listed region must show at least `min_pixels` pixels of `rgb` (within `tolerance`).
    #[serde(default)]
    pub must_contain: Vec<ContractContain>,
    /// No pixel in the region may be within `tolerance` of `rgb` (e.g. "no bare target colour").
    #[serde(default)]
    pub must_differ: Vec<ContractDiffer>,
    #[serde(default)]
    pub masks: Vec<[i32; 4]>,
    #[serde(default)]
    pub mask_all: bool,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractElement {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
}

/// `kind`: `"solid"` (default, opaque) or `"overlay"` (translucent: `alpha` 0..=1 blended with
/// whatever the layers below expect; compared with per-channel `tolerance`, default 2).
#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractLayer {
    #[serde(default)]
    pub kind: Option<String>,
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    pub alpha: Option<f32>,
    pub tolerance: Option<u8>,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractContain {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    #[serde(default)]
    pub tolerance: u8,
    pub min_pixels: usize,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractDiffer {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    #[serde(default)]
    pub tolerance: u8,
}

struct ResolvedSegment {
    from_us: i64,
    to_us: i64,
    seg: ContractSegment,
}

fn resolve_contract(
    contract: &VisualContract,
    monitor_index: u32,
    base_us: i64,
    start_us: i64,
    end_us: i64,
    marks: &[(i64, String)],
) -> Result<Vec<ResolvedSegment>, String> {
    let segments = contract
        .monitors
        .get(&monitor_index.to_string())
        .ok_or_else(|| format!("visual contract has no entry for monitor {monitor_index}"))?;
    let mark_time = |name: &str| {
        marks
            .iter()
            .find(|(_, text)| text == name)
            .map(|(t, _)| *t)
            .ok_or_else(|| format!("visual contract marker {name:?} was not recorded"))
    };
    let mut out = Vec::new();
    for seg in segments {
        let from_us = match (&seg.from_mark, seg.from_ms) {
            (Some(m), _) => mark_time(m)?,
            (None, Some(ms)) => base_us + ms * 1000,
            _ => start_us,
        };
        let to_us = match (&seg.to_mark, seg.to_ms) {
            (Some(m), _) => mark_time(m)?,
            (None, Some(ms)) => base_us + ms * 1000,
            _ => end_us + 1,
        };
        if to_us <= from_us {
            return Err("visual contract segment ends before it starts".into());
        }
        out.push(ResolvedSegment {
            from_us,
            to_us,
            seg: seg.clone(),
        });
    }
    Ok(out)
}

/// Expected frame plus a per-pixel colour tolerance (0 = exact; overlays blend with a tolerance).
struct ExpectedFrame {
    img: Image,
    tol: Vec<u8>,
}

fn segment_at(segments: &[ResolvedSegment], t_us: i64) -> Result<&ContractSegment, String> {
    let hit: Vec<&ResolvedSegment> = segments
        .iter()
        .filter(|s| s.from_us <= t_us && t_us < s.to_us)
        .collect();
    match hit.as_slice() {
        [one] => Ok(&one.seg),
        [] => Err("no visual-contract segment covers this frame".into()),
        _ => Err("overlapping visual-contract segments cover this frame".into()),
    }
}

fn in_bounds_rect(r: [i32; 4], w: i32, h: i32) -> Rect {
    Rect::new(r[0], r[1], r[2], r[3]).clamp_to(Rect::new(0, 0, w, h))
}

/// Render the layers of a segment bottom to top: background, `elements`, then `layers`. A translucent
/// `overlay` blends with what is expected below it (and stays unpredicted where nothing is expected below).
/// `Ok(None)`: the pixel comparison is skipped (`mask_all`); predicates still run.
fn render_contract_frame(
    seg: &ContractSegment,
    w: i32,
    h: i32,
) -> Result<Option<ExpectedFrame>, String> {
    if seg.mask_all {
        return Ok(None);
    }
    let n = (w.max(1) * h.max(1)) as usize;
    let mut img = Image::new(w, h, vec![0u8; n * 4]);
    let mut tol = vec![0u8; n];
    if let Some(bg) = seg.background {
        img.fill(Rect::new(0, 0, w, h), bg);
    }
    for e in &seg.elements {
        img.fill(Rect::new(e.rect[0], e.rect[1], e.rect[2], e.rect[3]), e.rgb);
    }
    for layer in &seg.layers {
        let r = in_bounds_rect(layer.rect, w, h);
        match layer.kind.as_deref().unwrap_or("solid") {
            "solid" => {
                img.fill(r, layer.rgb);
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        tol[(y * w + x) as usize] = 0;
                    }
                }
            }
            "overlay" => {
                let a = layer
                    .alpha
                    .ok_or_else(|| "overlay layer needs an alpha in 0..=1".to_string())?;
                if !(0.0..=1.0).contains(&a) {
                    return Err(format!("overlay alpha {a} is outside 0..=1"));
                }
                let t = layer.tolerance.unwrap_or(2);
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        let px = (y * w + x) as usize;
                        if img.bgra[px * 4 + 3] == 0 {
                            continue; // nothing predictable below
                        }
                        for (c, v) in [(0usize, layer.rgb[2]), (1, layer.rgb[1]), (2, layer.rgb[0])]
                        {
                            let below = img.bgra[px * 4 + c] as f32;
                            img.bgra[px * 4 + c] = (below * (1.0 - a) + v as f32 * a).round() as u8;
                        }
                        tol[px] = tol[px].max(t);
                    }
                }
            }
            other => return Err(format!("unknown layer kind {other:?}")),
        }
    }
    for m in &seg.masks {
        let r = in_bounds_rect(*m, w, h);
        img.fill_bgra(r, [0, 0, 0, 0]);
    }
    Ok(Some(ExpectedFrame { img, tol }))
}

fn within(a: &[u8], rgb: [u8; 3], tol: u8) -> bool {
    // `a` is BGRA.
    let d = |x: u8, y: u8| x.abs_diff(y) <= tol;
    d(a[2], rgb[0]) && d(a[1], rgb[1]) && d(a[0], rgb[2])
}

/// `must_contain` / `must_differ` checks against the captured frame; returns one message per violation.
fn contract_predicate_failures(seg: &ContractSegment, img: &Image) -> Vec<String> {
    let mut out = Vec::new();
    for c in &seg.must_contain {
        let r = in_bounds_rect(c.rect, img.w, img.h);
        let mut n = 0usize;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let i = ((y * img.w + x) * 4) as usize;
                if within(&img.bgra[i..i + 4], c.rgb, c.tolerance) {
                    n += 1;
                }
            }
        }
        if n < c.min_pixels {
            out.push(format!(
                "must_contain: only {n} pixel(s) of rgb{:?}±{} in {:?}, need {}",
                c.rgb, c.tolerance, c.rect, c.min_pixels
            ));
        }
    }
    for d in &seg.must_differ {
        let r = in_bounds_rect(d.rect, img.w, img.h);
        let mut bad = 0usize;
        let mut first = None;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let i = ((y * img.w + x) * 4) as usize;
                if within(&img.bgra[i..i + 4], d.rgb, d.tolerance) {
                    bad += 1;
                    first.get_or_insert((x, y));
                }
            }
        }
        if bad > 0 {
            out.push(format!(
                "must_differ: {bad} pixel(s) in {:?} still show rgb{:?}±{} (first at {first:?})",
                d.rect, d.rgb, d.tolerance
            ));
        }
    }
    out
}

fn decode_frames(
    path: &Path,
    w: i32,
    h: i32,
    mut on_frame: impl FnMut(&Image) -> bool,
) -> util::anyhow_lite::Result<usize> {
    let ffmpeg = util::find_ffmpeg().ok_or_else(|| util::fmt_err("FFmpeg not found"))?;
    let mut child = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-an", "-f", "rawvideo", "-pix_fmt", "bgra", "-"])
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| util::fmt_err(format!("starting FFmpeg: {e}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| util::fmt_err("FFmpeg stdout"))?;
    let mut img = Image::new(w, h, vec![0u8; (w.max(1) * h.max(1) * 4) as usize]);
    let mut count = 0usize;
    let mut keep_going = true;
    loop {
        match stdout.read_exact(&mut img.bgra) {
            Ok(()) => {
                count += 1;
                if !on_frame(&img) {
                    keep_going = false;
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return util::anyhow_lite::err(format!("decoding video: {e}")),
        }
    }
    if !keep_going {
        let _ = child.kill();
    }
    let status = child.wait();
    if count == 0 {
        return util::anyhow_lite::err(format!(
            "FFmpeg decoded no frames from {} ({status:?})",
            path.display()
        ));
    }
    if keep_going && !status.as_ref().is_ok_and(|exit| exit.success()) {
        return util::anyhow_lite::err(format!(
            "FFmpeg failed while decoding {}: {status:?}",
            path.display()
        ));
    }
    Ok(count)
}

fn analyze_monitor(
    rec: &Recording,
    monitor: &MonitorInfo,
    rows: Vec<FrameRow>,
    next_id: &mut u64,
) -> util::anyhow_lite::Result<(Vec<Check>, Vec<Suspect>, bool)> {
    let times: Vec<i64> = rows.iter().map(|r| r.present_us).collect();
    let lost = lost_stretches(&rows);
    let change = rect_change(&rec.events, monitor);
    let skip_from = change.map(|(t, _)| frame_index(&times, t));
    let start_us = times.first().copied().unwrap_or(rec.meta.qpc_start_us);
    let end_us = *times.last().unwrap_or(&rec.meta.qpc_start_us);
    let monitor_pos = rec
        .meta
        .monitors
        .iter()
        .position(|m| m.index == monitor.index)
        .unwrap_or(0);
    let mut exps = merge_expectations(
        &rec.trace.expectations,
        &rec.meta.monitors,
        start_us,
        end_us,
        &rec.config,
    );
    exps.retain(|e| monitor_index_of(&rec.meta.monitors, e.rect) == Some(monitor_pos));
    let has_planor_expectations = !exps.is_empty();
    let trace_has_expect = rec.trace.expectations.iter().any(|e| e.kind != "place");
    if use_os_fallback(trace_has_expect, has_planor_expectations) {
        let mut syn = synth_expectations_from_os(&rec.os, &rec.meta.monitors, end_us);
        syn.retain(|e| monitor_index_of(&rec.meta.monitors, e.rect) == Some(monitor_pos));
        exps = syn;
    }
    // Nothing is expected once the daemon has stopped: its windows go back where they were (or away) while the
    // recording is still running.
    if let Some(stop_us) = daemon_stop_us(&rec.marks) {
        end_expectations_at(&mut exps, stop_us);
    }

    let origin = (monitor.rect.x, monitor.rect.y);
    let work_local = Rect::new(
        monitor.work.x - origin.0,
        monitor.work.y - origin.1,
        monitor.work.w,
        monitor.work.h,
    );
    let taskbars_local: Vec<Rect> = rec
        .meta
        .taskbars
        .iter()
        .filter(|t| t.overlap_area(monitor.rect) > 0)
        .map(|t| Rect::new(t.x - origin.0, t.y - origin.1, t.w, t.h))
        .collect();
    let layout = image::LayoutContext::new(work_local, taskbars_local, rec.config.gap_px);
    let (jobs, mut lag, exp_track) =
        build_jobs(&exps, &rec.os, &times, end_us, &rec.config, monitor.rect);
    // A window that arrives from another monitor is shown under Planor's cover first: its arrival is judged against
    // `COVER_MAX_MS` instead of the normal lag limit.
    {
        let mut all = merge_expectations(
            &rec.trace.expectations,
            &rec.meta.monitors,
            start_us,
            end_us,
            &rec.config,
        );
        all.sort_by_key(|e| e.t_us);
        for (ei, track) in exp_track.iter().enumerate() {
            let (Some(track), Some(e)) = (track, exps.get(ei)) else {
                continue;
            };
            let prev = all
                .iter()
                .filter(|p| p.hwnd == e.hwnd && p.t_us < e.t_us && !p.hidden && p.kind != "parked")
                .max_by_key(|p| p.t_us);
            if let Some(prev) = prev {
                let from = monitor_index_of(&rec.meta.monitors, prev.rect);
                if from.is_some() && from != Some(monitor_pos) {
                    lag[*track].covered = true;
                }
            }
        }
    }
    // With Planor's own trace, the moments when pixels are due to change are its EXPECT changes on this monitor
    // (a visible tile's rectangle changed), not OS window rectangles: Planor draws stand-ins in an overlay, so the
    // real windows move underneath pictures that are already final, and the overlay window itself covers a whole
    // monitor without painting anything new.
    let mut activity = monitor_activity_times(
        monitor,
        &rec.events,
        if has_planor_expectations {
            &[]
        } else {
            &rec.os
        },
    );
    if has_planor_expectations {
        activity.extend(
            exps.iter()
                .filter(|e| !e.hidden && e.kind != "parked" && !e.clamped)
                .map(|e| e.t_us),
        );
        activity.sort_unstable();
        activity.dedup();
    }
    let suspects_dir = rec.dir.join("suspects");
    util::ensure_dir(&suspects_dir)?;

    let mut runner = Runner {
        cfg: &rec.config,
        monitor,
        times: &times,
        exps: &exps,
        os: &rec.os,
        activity: &activity,
        notes: &rec.notes,
        marks: &rec.marks,
        taskbars: layout.taskbars.clone(),
        layout,
        base_us: rec.meta.qpc_start_us,
        origin,
        checks: Vec::new(),
        suspects: Vec::new(),
        suspects_dir,
        next_id,
        has_planor_expectations,
        saw_border: false,
        dedupe: HashMap::new(),
        interior_run: HashMap::new(),
        interior_reported: HashMap::new(),
        black: RunTracker::default(),
        prev_summary: None,
        prev_t: end_us,
        frozen_start: None,
        frozen_reported: false,
        lag_run: (0, 0, 0, 0, false),
        held_calib: None,
        unexp: Default::default(),
        prev_means: None,
        event_times: unexpected_event_times(rec, &exps),
        pointer: pointer_samples(&rec.events),
        managed: rec.trace.expectations.iter().map(|e| e.hwnd).collect(),
        all_exps: {
            let mut all = merge_expectations(
                &rec.trace.expectations,
                &rec.meta.monitors,
                start_us,
                end_us,
                &rec.config,
            );
            if let Some(stop_us) = daemon_stop_us(&rec.marks) {
                end_expectations_at(&mut all, stop_us);
            }
            all
        },
        // Planor's startup cover is up on every monitor, so use the startup EXPECTs of all of them.
        startup_end_us: rec
            .trace
            .expectations
            .iter()
            .filter(|e| e.startup)
            .map(|e| e.t_us + (STARTUP_LATENCY_MS + 500) * 1000)
            .max()
            .unwrap_or(i64::MIN),
        stop_us: daemon_stop_us(&rec.marks),
        drag_spans: drag_spans(&rec.trace, end_us),
        drag_phases: &rec.trace.drags,
        cues: &rec.trace.cues,
        drag_borders: &rec.trace.drag_borders,
        lag,
        exp_track,
        deferred: Vec::new(),
        env: EnvTracker::default(),
        extra: Extra::default(),
        // Lost captures and dropped-frame gaps: no pixels to look at, so timing there is not a measurement.
        lost: {
            let period_us = 1_000_000 / rec.meta.fps.max(1) as i64;
            let mut blind = lost.clone();
            let gaps = gap_stretches(&times, period_us * 3);
            if !blind.is_empty() || !gaps.is_empty() {
                println!(
                    "planor-rec: monitor {}: {} lost-capture stretch(es), {} timeline gap(s) of missing frames (timing inside them is not measured)",
                    monitor.index,
                    blind.len(),
                    gaps.len()
                );
            }
            blind.extend(gaps);
            blind
        },
    };

    let video = rec.dir.join(format!("video-{}.mp4", monitor.index));
    let width = monitor.rect.w.max(1);
    let height = monitor.rect.h.max(1);
    let expected_root = rec.config.expected_frames_dir.as_ref().map_or_else(
        || rec.dir.join("expected"),
        |path| {
            if path.is_absolute() {
                path.clone()
            } else {
                rec.dir.join(path)
            }
        },
    );
    let contract_path = rec.dir.join("contract.json");
    let contract_segments: Option<Vec<ResolvedSegment>> =
        if rec.config.strict_frames && contract_path.is_file() {
            let text = std::fs::read_to_string(&contract_path)
                .map_err(|e| util::fmt_err(format!("reading {}: {e}", contract_path.display())))?;
            let contract: VisualContract = serde_json::from_str(&text)
                .map_err(|e| util::fmt_err(format!("parsing {}: {e}", contract_path.display())))?;
            Some(
                resolve_contract(
                    &contract,
                    monitor.index,
                    rec.meta.qpc_start_us,
                    start_us,
                    end_us,
                    &rec.marks,
                )
                .map_err(util::fmt_err)?,
            )
        } else {
            None
        };
    if rec.config.strict_frames {
        if times.is_empty() {
            return util::anyhow_lite::err(format!(
                "strict_frames: monitor {} has no captured frames",
                monitor.index
            ));
        }
        if contract_segments.is_none() {
            for frame in 0..times.len() {
                let golden =
                    expected_root.join(format!("monitor-{}/frame-{frame:06}.png", monitor.index));
                if !golden.is_file() {
                    return util::anyhow_lite::err(format!(
                        "strict_frames has no contract.json and no expected frame at {}; supply a visual contract or independent golden PNGs",
                        golden.display()
                    ));
                }
            }
        }
    }
    let mut frame_no = 0usize;
    let decoded = decode_frames(&video, width, height, |img| {
        if frame_no >= times.len() {
            return false;
        }
        let t_us = times[frame_no];
        // No live capture (or a monitor that is no longer where `meta.json` says): the picture
        // proves nothing, so no check runs on it.
        if rows[frame_no].state == FrameState::Lost || skip_from.is_some_and(|s| frame_no >= s) {
            if rec.config.strict_frames {
                runner.report(
                    Finding {
                        kind: "frame_coverage",
                        verdict: Verdict::Fail,
                        hwnd: None,
                        t_us,
                        frame: Some(frame_no),
                        expected: None,
                        reported: None,
                        measured: None,
                        detail:
                            "capture lost or monitor geometry changed; frame cannot be verified"
                                .into(),
                        crop: None,
                    },
                    None,
                );
            }
            runner.on_lost_frame();
            frame_no += 1;
            return true;
        }
        runner.check_unexpected(img, t_us, frame_no, 1_000_000 / rec.meta.fps.max(1) as i64);
        if rec.config.strict_frames {
            let expected_path =
                expected_root.join(format!("monitor-{}/frame-{frame_no:06}.png", monitor.index));
            let seg_for_frame: Option<Result<&ContractSegment, String>> = contract_segments
                .as_ref()
                .map(|segments| segment_at(segments, t_us));
            let loaded: Result<Option<ExpectedFrame>, String> = match &seg_for_frame {
                Some(Ok(seg)) => render_contract_frame(seg, width, height),
                Some(Err(e)) => Err(e.clone()),
                None => image::read_png(&expected_path)
                    .map(|img| {
                        let n = (img.w.max(1) * img.h.max(1)) as usize;
                        Some(ExpectedFrame {
                            img,
                            tol: vec![0u8; n],
                        })
                    })
                    .map_err(|err| {
                        format!(
                            "expected frame {} is unavailable: {err}",
                            expected_path.display()
                        )
                    }),
            };
            let (mut verdict, mut detail, crop) = match loaded {
                Ok(None) => (
                    Verdict::Pass,
                    "pixel comparison skipped by the visual contract (mask_all)".into(),
                    None,
                ),
                Ok(Some(expected)) => {
                    match exact_rgb_mismatch_tol(&expected.img, img, Some(&expected.tol)) {
                        Ok((0, _)) => (Verdict::Pass, "all expected pixels match".into(), None),
                        Ok((count, first)) => (
                            Verdict::Fail,
                            format!(
                                "{count} expected pixel(s) differ; first mismatch at {first:?}"
                            ),
                            first.map(|(x, y)| Rect::new(x, y, 1, 1)),
                        ),
                        Err(detail) => (Verdict::Fail, detail, None),
                    }
                }
                Err(detail) => (Verdict::Fail, detail, None),
            };
            if let Some(Ok(seg)) = &seg_for_frame {
                let failures = contract_predicate_failures(seg, img);
                if !failures.is_empty() {
                    verdict = Verdict::Fail;
                    detail = format!("{detail}; {}", failures.join("; "));
                }
            }
            let capture_mismatch = verdict == Verdict::Fail && runner.suspects.len() < 20;
            runner.report(
                Finding {
                    kind: "exact_pixels",
                    verdict,
                    hwnd: None,
                    t_us,
                    frame: Some(frame_no),
                    expected: None,
                    reported: None,
                    measured: None,
                    detail,
                    crop,
                },
                if capture_mismatch { Some(img) } else { None },
            );
            frame_no += 1;
            return true; // Exact full-frame oracle supersedes sampled geometry/colour heuristics.
        }
        runner.observe_frame(img, t_us, frame_no);
        if frame_no.is_multiple_of(3) {
            runner.check_overlay(img, t_us, frame_no);
        }
        runner.check_stray_paint(img, t_us, frame_no);
        runner.check_drag_border_lag(img, t_us, frame_no);
        if let Some(list) = jobs.get(&frame_no) {
            for job in list {
                match *job {
                    Job::Position { exp, t_us } => runner.position_job(img, exp, t_us, frame_no),
                    Job::Interior { exp, t_us } => runner.check_interior(img, exp, t_us, frame_no),
                    Job::Border { t_us } => runner.check_borders(img, t_us, frame_no),
                    Job::Lag { track } => {
                        runner.observe_lag(img, track, t_us, rows[frame_no].rotate_stall_us)
                    }
                }
            }
        }
        runner.run_deferred(img, t_us, frame_no);
        frame_no += 1;
        true
    })?;
    for t in runner.unexp.finish() {
        runner.report_tracked(t);
    }
    if rec.config.strict_frames {
        if decoded != times.len() {
            runner.report(
                Finding {
                    kind: "frame_coverage",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: times.get(decoded).copied().unwrap_or(end_us),
                    frame: Some(decoded),
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "decoded {decoded} frames but the timeline contains {} rows",
                        times.len()
                    ),
                    crop: None,
                },
                None,
            );
        }
        let declared = rec.meta.frames.get(monitor_pos).copied().unwrap_or(0);
        if declared != times.len() as u64 {
            runner.report(
                Finding {
                    kind: "frame_coverage",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: start_us,
                    frame: None,
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "metadata declares {declared} frames but the timeline contains {} rows",
                        times.len()
                    ),
                    crop: None,
                },
                None,
            );
        }
        let nominal_us = 1_000_000 / rec.meta.fps.max(1) as i64;
        let gaps = if rec.config.strict_ignore_pacing {
            Vec::new()
        } else {
            gap_stretches(&times, nominal_us * 3 / 2)
        };
        if !gaps.is_empty() {
            runner.report(
                Finding {
                    kind: "frame_coverage",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: gaps[0].start_us,
                    frame: Some(gaps[0].first_frame),
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "{} capture timeline gap(s) exceed 1.5 frame periods",
                        gaps.len()
                    ),
                    crop: None,
                },
                None,
            );
        }
        if let Some(hz) = rec.config.pacing_refresh_hz.filter(|hz| *hz > 0.0) {
            let limit_us = (1_500_000.0 / hz) as i64;
            let late = gap_stretches(&times, limit_us);
            if let Some(first) = late.first() {
                runner.report(
                    Finding {
                        kind: "frame_pacing",
                        verdict: Verdict::Fail,
                        hwnd: None,
                        t_us: first.start_us,
                        frame: Some(first.first_frame),
                        expected: None,
                        reported: None,
                        measured: None,
                        detail: format!(
                            "{} frame interval(s) exceed 1.5x the {hz} Hz refresh period; first at frame {} ({} ms)",
                            late.len(),
                            first.first_frame,
                            first.duration_ms()
                        ),
                        crop: None,
                    },
                    None,
                );
            }
        }
        let (dropped, first_drop) = dropped_frames(&rec.events, monitor.index);
        if dropped > 0 {
            runner.report(
                Finding {
                    kind: "frame_coverage",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: first_drop.unwrap_or(start_us),
                    frame: None,
                    expected: None,
                    reported: None,
                    measured: None,
                    detail: format!(
                        "encoder dropped {dropped} frame(s) from monitor {}",
                        monitor.index
                    ),
                    crop: None,
                },
                None,
            );
        }
        if let Some((t, rect)) = change {
            runner.report(
                Finding {
                    kind: "frame_coverage",
                    verdict: Verdict::Fail,
                    hwnd: None,
                    t_us: t,
                    frame: Some(frame_index(&times, t)),
                    expected: Some(monitor.rect),
                    reported: None,
                    measured: Some(rect),
                    detail: "monitor topology changed during recording".into(),
                    crop: None,
                },
                None,
            );
        }
        return Ok((runner.checks, runner.suspects, has_planor_expectations));
    }

    runner.finish_lag();
    runner.finish_black(end_us);
    runner.finish_frozen(end_us);
    if runner.env.not_clean() {
        // Another program's window shows where the wallpaper should be: position and border pixel checks on
        // this monitor are not trustworthy, so they are reported as unmeasurable with that reason.
        let (t, frame, fraction) = runner.env.first_dirty.unwrap_or((start_us, 0, 0.0));
        let detail = format!(
            "{} of {} settled frames on monitor {} show non-wallpaper content in {:.0}% or more of the free work area outside every expected tile (first at {:.0}%); another window is behind or beside the tiles, so position and border findings on this monitor are not judged. Run the scenario with the backdrop (PLANOR_RECORD=1 test guard) or clear the desktop.",
            runner.env.dirty,
            runner.env.frames,
            monitor.index,
            ENV_FOREIGN_FRACTION * 100.0,
            fraction * 100.0
        );
        let reason = format!("{}/{} frames", runner.env.dirty, runner.env.frames);
        let Runner {
            checks, suspects, ..
        } = &mut runner;
        let n = downgrade_for_environment(checks, suspects, monitor.index, &reason);
        println!(
            "planor-rec: monitor {}: environment_not_clean ({reason}); {n} position/border finding(s) downgraded to unmeasurable",
            monitor.index
        );
        runner.report(
            Finding {
                kind: "environment_not_clean",
                verdict: Verdict::Unmeasurable,
                hwnd: None,
                t_us: t,
                frame: Some(frame),
                expected: None,
                reported: None,
                measured: None,
                detail,
                crop: None,
            },
            None,
        );
    }

    for s in &lost {
        let reason = lost_reason(&rec.events, monitor.index, s.start_us)
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        runner.extra.duration_ms = Some(s.duration_ms());
        runner.report(
            Finding {
                kind: "capture_lost",
                verdict: Verdict::Fail,
                hwnd: None,
                t_us: s.start_us,
                frame: Some(s.first_frame),
                expected: None,
                reported: None,
                measured: None,
                detail: format!(
                    "desktop capture of monitor {} was lost for {} ms{reason}; {} timeline row(s) repeat the last good frame and were not checked. This is a capture/display event, not a Planor position or black-monitor measurement",
                    monitor.index,
                    s.duration_ms(),
                    s.frames
                ),
                crop: None,
            },
            None,
        );
    }
    if let Some((t, r)) = change {
        runner.report(
            Finding {
                kind: "topology_change",
                verdict: Verdict::Unmeasurable,
                hwnd: None,
                t_us: t,
                frame: Some(frame_index(&times, t)),
                expected: Some(monitor.rect),
                reported: None,
                measured: Some(r),
                detail: format!(
                    "the monitor's desktop rectangle changed from ({},{},{},{}) to ({},{},{},{}) during the recording; later frames were not compared with the old rectangle",
                    monitor.rect.x, monitor.rect.y, monitor.rect.w, monitor.rect.h, r.x, r.y, r.w, r.h
                ),
                crop: None,
            },
            None,
        );
    }
    let (dropped, first_drop) = dropped_frames(&rec.events, monitor.index);
    if dropped > 0 {
        runner.report(
            Finding {
                kind: "frames_dropped",
                verdict: Verdict::Unmeasurable,
                hwnd: None,
                t_us: first_drop.unwrap_or(start_us),
                frame: None,
                expected: None,
                reported: None,
                measured: None,
                detail: format!(
                    "the encoder fell behind and the recorder dropped {dropped} frame(s) of monitor {} rather than stall; those instants are not in the video",
                    monitor.index
                ),
                crop: None,
            },
            None,
        );
    }

    for (i, gap_us) in pacing_gaps(&times, rec.config.frame_gap_ms) {
        let why = slow_acquire_in(&rec.events, monitor.index, times[i - 1], times[i])
            .map(|w| format!("; {w}"))
            .unwrap_or_default();
        runner.report(
            Finding {
                kind: "pacing",
                verdict: if why.is_empty() {
                    Verdict::Fail
                } else {
                    Verdict::Unmeasurable
                },
                hwnd: None,
                t_us: times[i],
                frame: Some(i),
                expected: None,
                reported: None,
                measured: None,
                detail: format!(
                    "frame pacing gap of {} ms between encoded frames (threshold {} ms){why}",
                    gap_us / 1000,
                    rec.config.frame_gap_ms
                ),
                crop: None,
            },
            None,
        );
    }

    if rec.config.strict_frames {
        for check in &mut runner.checks {
            if check.verdict == Verdict::Unmeasurable.as_str() {
                check.verdict = Verdict::Fail.as_str().into();
                check.severity = Verdict::Fail.severity();
                check.detail = format!("strict coverage missing: {}", check.detail);
            }
        }
        for suspect in &mut runner.suspects {
            if suspect.verdict == Verdict::Unmeasurable.as_str() {
                suspect.verdict = Verdict::Fail.as_str().into();
            }
        }
    }
    println!(
        "planor-rec: analyzed monitor {} - {} frames decoded of {} timeline rows, {} checks, {} suspects{}",
        monitor.index,
        decoded,
        times.len(),
        runner.checks.len(),
        runner.suspects.len(),
        if has_planor_expectations {
            ""
        } else {
            " (no EXPECT trace: OS rects used, border checks skipped)"
        }
    );
    Ok((runner.checks, runner.suspects, has_planor_expectations))
}

// ---- Report ------------------------------------------------------------------------------------

fn trim_event(e: &Value) -> Value {
    match e.get("kind").and_then(|k| k.as_str()) {
        Some("os") => json!({
            "t": e.get("t"),
            "kind": "os",
            "windows": e.get("windows").and_then(|w| w.as_array()).map(|a| a.len()).unwrap_or(0),
        }),
        _ => e.clone(),
    }
}

fn fill_nearby_events(suspects: &mut [Suspect], events: &[Value]) {
    for s in suspects.iter_mut() {
        let t = s.time_qpc_us;
        let from = events.partition_point(|e| e["t"].as_i64().unwrap_or(0) < t - 600_000);
        let mut nearby = Vec::new();
        for e in events.iter().skip(from) {
            let et = e["t"].as_i64().unwrap_or(0);
            if et > t + 600_000 || nearby.len() >= 20 {
                break;
            }
            nearby.push(trim_event(e));
        }
        s.nearby_events = nearby;
    }
}

fn rect_str(r: Option<Rect>) -> String {
    match r {
        Some(r) => format!("({},{},{},{})", r.x, r.y, r.w, r.h),
        None => "-".into(),
    }
}

fn write_markdown(path: &Path, report: &Report) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "# Planor recording report\n");
    let _ = writeln!(s, "- Recording: `{}`", report.recording.dir);
    let _ = writeln!(s, "- Started (UTC): {}", report.recording.started_utc);
    let _ = writeln!(s, "- FPS: {}", report.recording.fps);
    let _ = writeln!(
        s,
        "- Monitors: {}",
        report
            .recording
            .monitors
            .iter()
            .map(|m| format!(
                "#{} {} {}x{} at {},{}{}",
                m.index,
                m.device,
                m.rect.w,
                m.rect.h,
                m.rect.x,
                m.rect.y,
                if m.primary { " (primary)" } else { "" }
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(
        s,
        "- Planor trace: {} ({} lines, {} EXPECT/PLACE)",
        report.recording.trace.as_deref().unwrap_or("none"),
        report.recording.trace_lines,
        report.recording.trace_expectations
    );
    if let Some(c) = &report.recording.config {
        let _ = writeln!(s, "- Thresholds: `{c}`");
    }
    if let Some(reason) = &report.recording.stop_reason {
        let _ = writeln!(s, "- Stopped because: {reason}");
    }
    for h in report.recording.hotkeys.iter().filter(|h| !h.ok) {
        let _ = writeln!(s, "- Hotkey: {}", h.detail);
    }
    for c in &report.recording.capture {
        let _ = writeln!(
            s,
            "- Monitor {} capture: {} timeline ticks, {} frames encoded, {} dropped, {} lost ({} loss period(s), longest {} ms, {} reopen(s))",
            c.monitor,
            c.ticks,
            c.written,
            c.dropped,
            c.lost_ticks,
            c.lost_periods,
            c.max_lost_ms,
            c.reopens
        );
    }
    if let Some(a) = &report.recording.audio {
        let _ = writeln!(
            s,
            "- Audio `{}`: {} ms, {} Hz mono, **starts {:+} ms from the recording start** (audio start QPC {} µs). Video frames of a monitor begin later than the recording start, so line a note up with frames through the per-monitor offsets below.",
            a.file, a.duration_ms, a.sample_rate, a.offset_to_video_start_ms, a.start_qpc_us
        );
        for o in &report.recording.audio_offsets_to_first_frame_ms {
            let _ = writeln!(
                s,
                "  - monitor {}: audio starts {:+} ms from this monitor's first video frame (QPC {} µs); the video frame for audio time `a` ms is the first row of `frames-{}.csv` with `present_qpc_us >= {} + a*1000`",
                o.monitor, o.offset_ms, o.first_frame_qpc_us, o.monitor, a.start_qpc_us
            );
        }
    }
    let _ = writeln!(
        s,
        "\n**{} checks: {} fail, {} unmeasurable, {} pass. {} suspect image set(s).**\n",
        report.summary.checks,
        report.summary.fail,
        report.summary.unmeasurable,
        report.summary.pass,
        report.summary.suspects
    );
    if report.recording.trace_expectations == 0 {
        let _ = writeln!(
            s,
            "> No EXPECT/PLACE lines were found for this recording. OS-reported rectangles were used as\n\
             > expectations (labelled `position`, never claiming to know Planor's intent) and Planor border\n\
             > checks were skipped.\n"
        );
    } else if !report.recording.monitors_without_planor_tiles.is_empty() {
        let _ = writeln!(
            s,
            "> Planor has no tiles on monitor(s) {:?}; no position or border check was made there (Planor claims\n\
             > nothing for the windows on them). Black, frozen, pacing and capture checks still ran.\n",
            report.recording.monitors_without_planor_tiles
        );
    } else if !report.recording.os_fallback_monitors.is_empty() {
        let _ = writeln!(
            s,
            "> No EXPECT/PLACE rectangles were found on monitor(s) {:?}; OS-reported rectangles were used\n\
             > there and border checks were skipped for them.\n",
            report.recording.os_fallback_monitors
        );
    }

    for (title, want) in [
        ("Failures", Verdict::Fail),
        ("Unmeasurable", Verdict::Unmeasurable),
    ] {
        let list: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.verdict == want.as_str())
            .collect();
        if list.is_empty() {
            continue;
        }
        let _ = writeln!(s, "## {title}\n");
        for c in list {
            let _ = writeln!(
                s,
                "- **{}** `{}` at {} ms (monitor {}{}) — {}",
                c.verdict,
                c.kind,
                c.time_ms,
                c.monitor,
                c.hwnd.map(|h| format!(", hwnd {h}")).unwrap_or_default(),
                c.detail
            );
            if c.expected.is_some() || c.reported.is_some() || c.measured.is_some() {
                let _ = writeln!(
                    s,
                    "  - expected {} · os {} · measured {}",
                    rect_str(c.expected),
                    rect_str(c.reported),
                    rect_str(c.measured)
                );
            }
            if let Some(n) = &c.note {
                let _ = writeln!(s, "  - nearest note: {n}");
            }
            if let Some(img) = &c.suspect {
                let _ = writeln!(s, "  - image: `{img}`");
            }
        }
        let _ = writeln!(s);
    }
    let lags: Vec<&Check> = report
        .checks
        .iter()
        .filter(|c| c.kind == "lag" || c.kind == "startup_latency")
        .collect();
    if !lags.is_empty() {
        let _ = writeln!(s, "## Lag measurements\n");
        let _ = writeln!(
            s,
            "Arrival = time from Planor's EXPECT line to the first video frame showing the window at its target; late = arrival minus the configured animation (negative: early).\n"
        );
        let mut sorted = lags.clone();
        sorted.sort_by_key(|c| (c.monitor, c.time_qpc_us));
        for c in sorted {
            let _ = writeln!(
                s,
                "- monitor {} {} at {} ms: {} arrival {} ms, late {} ms — {}",
                c.monitor,
                rect_str(c.expected),
                c.time_ms,
                if c.kind == "startup_latency" {
                    "STARTUP (limit 1500 ms after EXPECT),"
                } else {
                    ""
                },
                c.arrival_ms
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into()),
                c.late_ms
                    .map(|v| format!("{v:+}"))
                    .unwrap_or_else(|| "-".into()),
                c.verdict
            );
        }
        let _ = writeln!(s);
    }
    let _ = writeln!(s, "## Passes\n");
    let _ = writeln!(
        s,
        "{} checks passed and are listed in `report.json`.",
        report.summary.pass
    );
    std::fs::write(path, s)
}

pub fn run(dir: &Path, trace_override: Option<&Path>) -> util::anyhow_lite::Result<()> {
    let dir = dir.to_path_buf();
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let meta = record::meta_from_dir(&dir)?;
    let (config, config_path) = Config::load_checked(&dir).map_err(util::fmt_err)?;
    if config.strict_frames && !meta.video_lossless {
        return util::anyhow_lite::err(
            "strict_frames requires a recording made with record --lossless",
        );
    }
    if config.strict_frames
        && !matches!(
            meta.stop_reason.as_deref(),
            Some("Ctrl+C" | "stop requested (pipe or hotkey)")
        )
    {
        return util::anyhow_lite::err(format!(
            "strict_frames requires a complete recording stopped explicitly; stop reason: {:?}",
            meta.stop_reason
        ));
    }
    let trace_file = match trace_override {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => Some((path.to_path_buf(), text)),
            Err(e) => {
                // An isolated test daemon deletes its trace when it exits; the recorder kept its own copy
                // (`trace.log` in the recording) while it ran.
                match trace::load(&dir) {
                    Some(found) => {
                        eprintln!(
                            "planor-rec: --trace {}: {e}; using the recording's own copy {}",
                            path.display(),
                            found.0.display()
                        );
                        Some(found)
                    }
                    None => {
                        return util::anyhow_lite::err(format!("--trace {}: {e}", path.display()));
                    }
                }
            }
        },
        None => trace::load(&dir),
    };
    let trace = match &trace_file {
        Some((_, text)) => trace::parse(text, meta.qpc_start_us, meta.utc_start_unix_ms),
        None => Trace::default(),
    };
    let events_path = dir.join("events.jsonl");
    let events = if events_path.is_file() {
        load_events(&events_path)?
    } else {
        eprintln!("planor-rec: no events.jsonl; analyzing video only");
        Vec::new()
    };
    let os = extract_os(&events);
    let marks = extract_marks(&events);
    let notes = trace.notes.clone();
    println!(
        "planor-rec: {} events, {} OS snapshots, {} markers, {} trace expectations",
        events.len(),
        os.len(),
        marks.len(),
        trace.expectations.len()
    );
    if let Some((path, _)) = &trace_file {
        println!("planor-rec: Planor trace: {}", path.display());
    } else {
        println!("planor-rec: no Planor trace found; using OS rectangles as expectations");
    }
    if let Some(path) = &config_path {
        println!("planor-rec: thresholds: {}", path.display());
    }

    let rec = Recording {
        meta: meta.clone(),
        trace: trace.clone(),
        trace_path: trace_file.as_ref().map(|(p, _)| p.clone()),
        events,
        os,
        marks,
        notes,
        config,
        dir: dir.clone(),
    };

    let suspects_dir = dir.join("suspects");
    if suspects_dir.exists() {
        let _ = std::fs::remove_dir_all(&suspects_dir);
    }
    util::ensure_dir(&suspects_dir)?;

    let mut checks = Vec::new();
    let mut suspects = Vec::new();
    let mut os_fallback_monitors = Vec::new();
    let mut monitors_without_planor_tiles: Vec<u32> = Vec::new();
    let mut next_id = 1u64;
    let mut analyzed = 0usize;
    let mut first_frames: Vec<(u32, i64)> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for monitor in &meta.monitors {
        let video = dir.join(format!("video-{}.mp4", monitor.index));
        let frames_path = dir.join(format!("frames-{}.csv", monitor.index));
        if !video.is_file() || !frames_path.is_file() {
            continue;
        }
        println!(
            "planor-rec: analyzing monitor {} ({}) ...",
            monitor.index,
            video.display()
        );
        // A monitor whose capture failed (no frames) is reported and skipped; the others are still analyzed.
        let rows = match load_frames(&frames_path) {
            Ok(rows) => rows,
            Err(e) => {
                println!("planor-rec: skipping monitor {}: {e}", monitor.index);
                skipped.push(format!("monitor {}: {e}", monitor.index));
                continue;
            }
        };
        first_frames.push((monitor.index, rows[0].present_us));
        let (mut c, mut s, has_expect) = analyze_monitor(&rec, monitor, rows, &mut next_id)?;
        checks.append(&mut c);
        suspects.append(&mut s);
        if !has_expect {
            if trace.expectations.iter().any(|e| e.kind != "place") {
                monitors_without_planor_tiles.push(monitor.index);
            } else {
                os_fallback_monitors.push(monitor.index);
            }
        }
        analyzed += 1;
    }
    if analyzed == 0 {
        return util::anyhow_lite::err(format!(
            "no video-<monitor>.mp4 + frames-<monitor>.csv pairs found in {}",
            dir.display()
        ));
    }

    fill_nearby_events(&mut suspects, &rec.events);
    checks.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.time_qpc_us.cmp(&b.time_qpc_us))
            .then_with(|| a.id.cmp(&b.id))
    });
    let fail = checks.iter().filter(|c| c.verdict == "fail").count();
    let unmeasurable = checks
        .iter()
        .filter(|c| c.verdict == "unmeasurable")
        .count();
    let pass = checks.iter().filter(|c| c.verdict == "pass").count();
    let summary = Summary {
        checks: checks.len(),
        fail,
        unmeasurable,
        pass,
        suspects: suspects.len(),
    };
    let report = Report {
        recording: RecordingInfo {
            dir: dir.display().to_string(),
            started_utc: meta.utc_start.clone(),
            fps: meta.fps,
            qpc_frequency: meta.qpc_frequency,
            monitors: meta.monitors.clone(),
            trace: rec.trace_path.as_ref().map(|p| p.display().to_string()),
            trace_lines: trace.lines,
            trace_expectations: trace.expectations.len(),
            config: config_path.as_ref().map(|p| p.display().to_string()),
            os_fallback_monitors,
            monitors_without_planor_tiles,
            analysis_version: env!("CARGO_PKG_VERSION").into(),
            audio: meta.audio.clone(),
            capture: meta.capture.clone(),
            hotkeys: meta.hotkeys.clone(),
            stop_reason: meta.stop_reason.clone(),
            audio_offsets_to_first_frame_ms: meta
                .audio
                .as_ref()
                .map(|a| audio_offsets(a, &first_frames))
                .unwrap_or_default(),
        },
        summary,
        checks,
        suspects,
    };
    util::write_json(&dir.join("report.json"), &report)?;
    write_markdown(&dir.join("report.md"), &report)
        .map_err(|e| util::fmt_err(format!("writing report.md: {e}")))?;
    util::write_json(&dir.join("suspects/suspects.json"), &report.suspects)?;
    println!(
        "planor-rec: report: {} checks ({} fail, {} unmeasurable, {} pass), {} suspects",
        report.summary.checks,
        report.summary.fail,
        report.summary.unmeasurable,
        report.summary.pass,
        report.summary.suspects
    );
    println!("planor-rec: wrote {}", dir.join("report.json").display());
    println!("planor-rec: wrote {}", dir.join("report.md").display());
    println!(
        "planor-rec: wrote {}",
        dir.join("suspects/suspects.json").display()
    );
    if rec.config.strict_frames && (report.summary.fail > 0 || report.summary.unmeasurable > 0) {
        return util::anyhow_lite::err(format!(
            "strict frame verification failed: {} failed, {} unmeasurable; see {}",
            report.summary.fail,
            report.summary.unmeasurable,
            dir.join("report.json").display()
        ));
    }
    Ok(())
}

/// `planor-rec probe <dir> --monitor N --rect x,y,w,h --from-ms A --to-ms B`: print, frame by frame
/// (times in ms since the recording start), where the outline fit finds `rect` (desktop coordinates).
/// A diagnostic for checking the lag measurement against the pixels by hand.
pub fn probe(
    dir: &Path,
    monitor_index: u32,
    rect: Rect,
    from_ms: i64,
    to_ms: i64,
    scan_row: Option<i32>,
) -> util::anyhow_lite::Result<()> {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let meta = record::meta_from_dir(&dir)?;
    let (config, _) = Config::load(&dir);
    let monitor = meta
        .monitors
        .iter()
        .find(|m| m.index == monitor_index)
        .ok_or_else(|| util::fmt_err(format!("monitor {monitor_index} is not in meta.json")))?
        .clone();
    let rows = load_frames(&dir.join(format!("frames-{monitor_index}.csv")))?;
    let origin = (monitor.rect.x, monitor.rect.y);
    let taskbars: Vec<Rect> = meta
        .taskbars
        .iter()
        .filter(|t| t.overlap_area(monitor.rect) > 0)
        .map(|t| Rect::new(t.x - origin.0, t.y - origin.1, t.w, t.h))
        .collect();
    let work = Rect::new(
        monitor.work.x - origin.0,
        monitor.work.y - origin.1,
        monitor.work.w,
        monitor.work.h,
    );
    let layout = image::LayoutContext::new(work, taskbars, config.gap_px);
    let local = Rect::new(rect.x - origin.0, rect.y - origin.1, rect.w, rect.h);
    let video = dir.join(format!("video-{monitor_index}.mp4"));
    let mut n = 0usize;
    println!("frame  t_ms  state     measured(desktop coords)           max_side_diff  score");
    decode_frames(&video, monitor.rect.w, monitor.rect.h, |img| {
        let Some(row) = rows.get(n) else {
            return false;
        };
        let t_ms = (row.present_us - meta.qpc_start_us) / 1000;
        if t_ms > to_ms {
            return false;
        }
        if t_ms >= from_ms {
            let fit = image::fit_outline(
                img,
                local,
                config.edge_search_px,
                config.min_edge_score,
                &layout,
            );
            let measured = fit
                .measured
                .map(|m| Rect::new(m.x + origin.0, m.y + origin.1, m.w, m.h));
            println!(
                "{n:5} {t_ms:5}  {:8}  {:34} {:>13}  {:.3}",
                row.state.as_str(),
                rect_str(measured),
                measured
                    .map(|m| m.max_side_diff(rect).to_string())
                    .unwrap_or_else(|| "-".into()),
                fit.score
            );
            if let Some(y) = scan_row {
                // Wallpaper / window runs along one row, in desktop x coordinates, long runs only.
                let runs: Vec<String> = image::class_runs_row(img, y - origin.1, &layout.taskbars)
                    .into_iter()
                    .filter(|(_, a, b)| b - a >= 3)
                    .map(|(c, a, b)| {
                        format!(
                            "{}[{},{})",
                            &format!("{c:?}")[..1],
                            a + origin.0,
                            b + origin.0
                        )
                    })
                    .collect();
                println!("        row {y}: {}", runs.join(" "));
            }
        }
        n += 1;
        true
    })?;
    Ok(())
}
/// Samples 1-3 px outside `r` on all four sides (every 8 px, 16 px in from the corners). Points outside the work
/// area or the frame (a window hanging off the monitor) are not counted; points on a taskbar only count towards
/// the third value (border colour painted over the taskbar). Returns (matching, counted, on_taskbar).
fn drag_border_samples(
    img: &Image,
    r: Rect,
    rgb: [u8; 3],
    work: Rect,
    taskbars: &[Rect],
) -> (usize, usize, usize) {
    let frame_rect = Rect::new(0, 0, img.w, img.h);
    let near = |x: i32, y: i32| {
        img.in_bounds(x, y) && {
            let p = img.rgb(x, y);
            (0..3).all(|k| (p[k] as i32 - rgb[k] as i32).abs() <= 40)
        }
    };
    let (mut total, mut hit, mut on_taskbar) = (0usize, 0usize, 0usize);
    for side in 0..4 {
        let (lo, hi) = if side < 2 {
            (r.y, r.bottom())
        } else {
            (r.x, r.right())
        };
        let mut along = lo + 16;
        while along < hi - 16 {
            let (mut counted, mut matched) = (false, false);
            for o in 1..=3 {
                let (x, y) = match side {
                    0 => (r.x - o, along),
                    1 => (r.right() - 1 + o, along),
                    2 => (along, r.y - o),
                    _ => (along, r.bottom() - 1 + o),
                };
                if taskbars.iter().any(|t| t.contains(x, y)) {
                    if near(x, y) {
                        on_taskbar += 1;
                    }
                    continue;
                }
                if !work.contains(x, y) || !frame_rect.contains(x, y) {
                    continue;
                }
                counted = true;
                matched |= near(x, y);
            }
            if counted {
                total += 1;
                hit += usize::from(matched);
            }
            along += 8;
        }
    }
    (hit, total, on_taskbar)
}

/// Colour tolerance for stray border / cue pixels (tighter than the border search: content must not match).
const STRAY_TOLERANCE: i32 = 30;
/// A frame with at least this many stray border-coloured pixels has a `stray_paint`.
const STRAY_MIN_PIXELS: usize = 40;

/// Pixels of the border colours that lie in none of `allowed`. Returns their count and bounding box.
fn stray_paint(
    img: &Image,
    allowed: &[Rect],
    colours: &[(&str, [u8; 3])],
    tolerance: i32,
    min_pixels: usize,
) -> Option<(usize, Rect)> {
    let (mut count, mut x0, mut y0, mut x1, mut y1) =
        (0usize, i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for y in 0..img.h {
        for x in 0..img.w {
            let p = img.rgb(x, y);
            if !colours
                .iter()
                .any(|(_, c)| (0..3).all(|k| (p[k] as i32 - c[k] as i32).abs() <= tolerance))
            {
                continue;
            }
            if allowed.iter().any(|r| r.contains(x, y)) {
                continue;
            }
            count += 1;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    (count >= min_pixels).then(|| (count, Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)))
}

/// Mouse pointer samples (time, x, y) from the event stream.
fn pointer_samples(events: &[Value]) -> Vec<(i64, i32, i32)> {
    let mut out: Vec<(i64, i32, i32)> = events
        .iter()
        .filter(|e| {
            e.get("kind").and_then(|k| k.as_str()) == Some("input")
                && e.get("input").and_then(|i| i.as_str()) == Some("mouse")
        })
        .filter_map(|e| {
            Some((
                e.get("t")?.as_i64()?,
                e.get("x")?.as_i64()? as i32,
                e.get("y")?.as_i64()? as i32,
            ))
        })
        .collect();
    out.sort_by_key(|p| p.0);
    out
}

/// Times of everything that can legitimately change the picture: trace scene / drag / cue lines, window rectangles
/// moving in the OS snapshots, and the pointer moving (a drag follows it).
fn unexpected_event_times(rec: &Recording, exps: &[Exp]) -> Vec<i64> {
    let mut out: Vec<i64> = exps.iter().map(|e| e.t_us).collect();
    out.extend(rec.trace.drags.iter().copied());
    out.extend(rec.trace.fg_changes.iter().copied());
    // `PLACE` lines (Planor moved a real window) are dropped from the expectations when EXPECT lines exist, but
    // the window still changes the picture when it moves.
    out.extend(
        rec.trace
            .expectations
            .iter()
            .filter(|e| e.kind == "place")
            .map(|e| e.t_us),
    );
    out.extend(rec.trace.cues.iter().map(|c| c.t_us));
    out.extend(rec.trace.drag_borders.iter().map(|d| d.t_us));
    out.extend(pointer_samples(&rec.events).into_iter().map(|p| p.0));
    let mut prev: Option<&OsSnapshot> = None;
    for s in &rec.os {
        let changed = prev.is_none_or(|p| {
            p.windows.len() != s.windows.len()
                || s.windows.iter().any(|w| {
                    p.windows.iter().find(|o| o.hwnd == w.hwnd).is_none_or(|o| {
                        o.rect != w.rect || o.z != w.z || o.minimized != w.minimized
                    })
                })
        });
        if changed {
            out.push(s.t_us);
        }
        prev = Some(s);
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall() -> Image {
        Image::solid(240, 180, [0, 0, 90])
    }

    #[test]
    fn exact_rgb_compares_every_pixel_without_tolerance() {
        let expected = Image::solid(3, 2, [0, 0, 90]);
        let mut actual = expected.clone();
        assert_eq!(exact_rgb_mismatch(&expected, &actual), Ok((0, None)));
        actual.fill(Rect::new(2, 1, 1, 1), [0, 0, 91]);
        assert_eq!(
            exact_rgb_mismatch(&expected, &actual),
            Ok((1, Some((2, 1))))
        );
        assert!(exact_rgb_mismatch(&expected, &Image::solid(2, 2, [0, 0, 90])).is_err());
    }

    #[test]
    fn exact_rgb_mask_checks_only_explicit_opaque_pixels() {
        let mut expected = Image::solid(2, 1, [10, 20, 30]);
        expected.bgra[3] = 0;
        let mut actual = Image::solid(2, 1, [10, 20, 30]);
        actual.fill(Rect::new(0, 0, 1, 1), [99, 99, 99]);
        assert_eq!(exact_rgb_mismatch(&expected, &actual), Ok((0, None)));
        actual.fill(Rect::new(1, 0, 1, 1), [10, 20, 31]);
        assert_eq!(
            exact_rgb_mismatch(&expected, &actual),
            Ok((1, Some((1, 0))))
        );
        expected.bgra[7] = 0;
        assert!(
            exact_rgb_mismatch(&expected, &actual)
                .unwrap_err()
                .contains("no covered pixels")
        );
        expected.bgra[7] = 128;
        assert!(
            exact_rgb_mismatch(&expected, &actual)
                .unwrap_err()
                .contains("partial alpha")
        );
    }
    #[test]
    fn position_verdict_never_passes_without_measurement() {
        let e = Rect::new(20, 20, 100, 80);
        let (v, d) = position_verdict(e, Some(e), None, 2, 0.01);
        assert_eq!(v, Verdict::Unmeasurable);
        assert!(d.contains("not measurable"), "{d}");
    }

    #[test]
    fn position_verdict_checks_every_pair() {
        let e = Rect::new(20, 20, 100, 80);
        assert_eq!(
            position_verdict(e, Some(e), Some(e), 2, 0.5).0,
            Verdict::Pass
        );
        let m = Rect::new(23, 20, 100, 80);
        assert_eq!(
            position_verdict(e, Some(e), Some(m), 2, 0.5).0,
            Verdict::Fail
        );
        let r = Rect::new(20, 25, 100, 80);
        assert_eq!(
            position_verdict(e, Some(r), Some(r), 2, 0.5).0,
            Verdict::Fail
        );
        // Measured but no OS rect: honest unmeasurable, not a pass.
        assert_eq!(
            position_verdict(e, None, Some(e), 2, 0.5).0,
            Verdict::Unmeasurable
        );
    }

    #[test]
    fn lag_finds_the_first_matching_frame() {
        let cfg = Config::default();
        let target = Rect::new(60, 40, 90, 70);
        let mut base = wall();
        let mut late = wall();
        late.fill(target, [220, 220, 220]);
        late.outline(target, BORDER_COLOURS[0].1, 2);
        let layout = image::LayoutContext::for_image(&base);
        let mut track = LagTrack::new(target, 1_000_000);
        // Three frames at the old position, then the window arrives.
        for i in 0..3 {
            track.observe(&base, (0, 0), 1_017_000 + i * 16_667, 0, &cfg, &layout);
        }
        assert_eq!(track.latency_us, None);
        let img = late.clone();
        track.observe(&img, (0, 0), 1_100_000, 0, &cfg, &layout);
        assert_eq!(track.latency_us, Some(100_000));
        assert!(track.done);
        // Any later frame cannot change the latency.
        base.fill(target, [200, 200, 200]);
        track.observe(&base, (0, 0), 1_500_000, 0, &cfg, &layout);
        assert_eq!(track.latency_us, Some(100_000));
    }

    #[test]
    fn lag_is_not_matched_by_a_fit_that_only_verified_the_flush_sides() {
        // Real case from a recording: the strip scrolls by 108 px. Before the move the target position is
        // inside another window, so its left and right sides cannot be measured; top and bottom are flush
        // with the frame edges and are. Those two alone must not count as arrival.
        let cfg = Config::default();
        let layout_img = Image::solid(320, 200, [0, 0, 90]);
        let layout = image::LayoutContext::for_image(&layout_img);
        let target = Rect::new(54, 0, 224, 200);
        let mut old = Image::solid(320, 200, [0, 0, 90]);
        old.fill(Rect::new(0, 0, 170, 200), [24, 24, 24]); // window A, scrolled left (starts off frame)
        old.fill(Rect::new(176, 0, 144, 200), [30, 30, 30]); // window B
        let mut new = Image::solid(320, 200, [0, 0, 90]);
        new.fill(Rect::new(54, 0, 224, 200), [24, 24, 24]); // window A at its target
        new.fill(Rect::new(284, 0, 36, 200), [30, 30, 30]);
        let fit_old = image::fit_outline(
            &old,
            target,
            cfg.edge_search_px,
            cfg.min_edge_score,
            &layout,
        );
        assert!(
            fit_old
                .measured
                .is_some_and(|m| m.max_side_diff(target) <= 2),
            "the old frame reproduces the false match: {fit_old:?}"
        );
        assert_eq!(fit_old.sides, [false, false, true, true]);
        let mut track = LagTrack::new(target, 1_180_000).with_expect(1_000_000, 180);
        track.observe(&old, (0, 0), 1_050_000, 0, &cfg, &layout);
        assert_eq!(track.latency_us, None, "not arrived yet");
        track.observe(&new, (0, 0), 1_187_000, 0, &cfg, &layout);
        assert_eq!(track.latency_us, Some(7_000));
        assert_eq!(track.arrival_us, Some(187_000));
    }

    #[test]
    fn lag_never_arriving_is_detectable_as_unmeasurable() {
        let cfg = Config::default();
        let target = Rect::new(60, 40, 90, 70);
        let wall = wall();
        let layout = image::LayoutContext::for_image(&wall);
        let mut track = LagTrack::new(target, 1_000_000);
        track.observe(&wall, (0, 0), 1_017_000, 0, &cfg, &layout);
        assert!(!track.done);
        assert!(track.max_score < cfg.min_edge_score);
    }

    #[test]
    fn run_tracker_fires_once_after_the_threshold() {
        let mut r = RunTracker::default();
        assert!(!r.observe(true, 0, 300));
        assert!(!r.observe(true, 200_000, 300));
        assert!(r.observe(true, 300_000, 300));
        assert!(!r.observe(true, 900_000, 300));
        // A change resets the run and allows a new report later.
        assert!(!r.observe(false, 1_000_000, 300));
        assert!(!r.observe(true, 1_100_000, 300));
        assert!(r.observe(true, 1_500_000, 300));
    }

    #[test]
    fn pacing_finds_gaps() {
        let times = [0, 16_667, 33_334, 250_000, 266_667];
        let gaps = pacing_gaps(&times, 100);
        assert_eq!(gaps, vec![(3, 216_666)]);
        assert!(pacing_gaps(&times, 300).is_empty());
    }

    #[test]
    fn frame_index_is_the_first_frame_at_or_after() {
        let times = [0, 10, 20, 30];
        assert_eq!(frame_index(&times, 0), 0);
        assert_eq!(frame_index(&times, 10), 1);
        assert_eq!(frame_index(&times, 15), 2);
        assert_eq!(frame_index(&times, 99), 4);
    }

    #[test]
    fn expectations_merge_identical_scenes_and_close_on_change() {
        let monitors = vec![MonitorInfo {
            index: 0,
            device: "DISPLAY1".into(),
            rect: Rect::new(0, 0, 1920, 1200),
            work: Rect::new(0, 0, 1920, 1160),
            dpi: 96,
            primary: true,
        }];
        let cfg = Config::default();
        let mk = |t, x| trace::Expectation {
            t_us: t,
            hwnd: 7,
            rect: Rect::new(x, 10, 100, 100),
            monitor: "m".into(),
            kind: "tile".into(),
            hidden: false,
            animate_ms: 180,
            startup: false,
            live: false,
            cover: false,
            scene: 0,
        };
        let exps = merge_expectations(
            &[mk(1_000_000, 0), mk(1_100_000, 0), mk(1_200_000, 300)],
            &monitors,
            900_000,
            3_000_000,
            &cfg,
        );
        assert_eq!(exps.len(), 2);
        assert_eq!(exps[0].t_us, 1_000_000);
        assert_eq!(exps[0].end_us, 1_200_000);
        assert_eq!(exps[1].settle_us, 1_200_000 + 180_000 + 80_000);
    }

    fn mon0() -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            index: 0,
            device: "DISPLAY1".into(),
            rect: Rect::new(0, 0, 1920, 1200),
            work: Rect::new(0, 0, 1920, 1160),
            dpi: 96,
            primary: true,
        }]
    }

    fn scene_exp(t: i64, hwnd: i64, x: i32, scene: u64) -> trace::Expectation {
        trace::Expectation {
            t_us: t,
            hwnd,
            rect: Rect::new(x, 10, 100, 100),
            monitor: "m".into(),
            kind: "tile".into(),
            hidden: false,
            animate_ms: 180,
            startup: false,
            live: false,
            cover: false,
            scene,
        }
    }

    #[test]
    fn a_window_missing_from_the_next_scene_is_no_longer_expected_and_must_arrive_again() {
        // Scene 1 lists windows 1 and 2; scene 2 only window 2 (window 1 is being dragged); scene 3 both again,
        // window 1 back at the very same rectangle.
        let all = [
            scene_exp(1_000_000, 1, 0, 1),
            scene_exp(1_000_000, 2, 200, 1),
            scene_exp(2_000_000, 2, 200, 2),
            scene_exp(4_000_000, 1, 0, 3),
            scene_exp(4_000_000, 2, 200, 3),
        ];
        let exps = merge_expectations(&all, &mon0(), 900_000, 9_000_000, &Config::default());
        let w1: Vec<(i64, i64)> = exps
            .iter()
            .filter(|e| e.hwnd == 1)
            .map(|e| (e.t_us, e.end_us))
            .collect();
        assert_eq!(
            w1,
            vec![(1_000_000, 2_000_000), (4_000_000, 9_000_000)],
            "window 1 is expected only while a scene lists it"
        );
        let w2: Vec<(i64, i64)> = exps
            .iter()
            .filter(|e| e.hwnd == 2)
            .map(|e| (e.t_us, e.end_us))
            .collect();
        assert_eq!(
            w2,
            vec![(1_000_000, 9_000_000)],
            "window 2 stays in every scene: one expectation"
        );
        // Back in the same place after being away: a new arrival to wait for, not "already there".
        let times: Vec<i64> = (0..600).map(|i| 1_000_000 + i * 16_667).collect();
        let (_, _, exp_track) = build_jobs(
            &exps,
            &[],
            &times,
            9_000_000,
            &Config::default(),
            mon0()[0].rect,
        );
        let back = exps
            .iter()
            .position(|e| e.hwnd == 1 && e.t_us == 4_000_000)
            .unwrap();
        assert!(exp_track[back].is_some());
    }

    #[test]
    fn nothing_is_expected_after_the_daemon_stop_marker() {
        let marks = vec![
            (1_000_000, "scenario-start".to_string()),
            (5_000_000, "daemon-stopped".into()),
            (7_000_000, "daemon-stopped".into()),
        ];
        assert_eq!(
            daemon_stop_us(&marks),
            Some(5_000_000),
            "the first marker counts"
        );
        assert_eq!(daemon_stop_us(&marks[..1]), None);
        let mut exps = vec![
            exp_at(1, 1_000_000, 0, false),
            exp_at(2, 6_000_000, 200, false),
        ];
        end_expectations_at(&mut exps, 5_000_000);
        assert_eq!(
            exps.len(),
            1,
            "an expectation that begins after the stop is dropped"
        );
        assert_eq!(exps[0].end_us, 5_000_000);
    }

    #[test]
    fn black_and_frozen_monitors_are_detected() {
        // Monitor black: the summary mean is near zero.
        let black = image::summarize(&Image::black(320, 180));
        assert!(black.mean < 3.0);
        // Monitor frozen: identical frames plus activity for more than the threshold.
        let a = image::summarize(&Image::solid(320, 180, [0, 0, 90]));
        let b = image::summarize(&Image::solid(320, 180, [0, 0, 90]));
        assert!(image::is_static(&a, &b));
        let mut static_run = RunTracker::default();
        assert!(!static_run.observe(true, 0, 300));
        assert!(!static_run.observe(true, 250_000, 300));
        assert!(static_run.observe(true, 300_000, 300));
        // A single changed block ends the run.
        assert!(!static_run.observe(false, 330_000, 300));
        assert!(!static_run.observe(true, 400_000, 300));
        assert!(static_run.observe(true, 750_000, 300));
    }

    #[test]
    fn old_trace_lines_are_clamped_to_the_recording() {
        let monitors = vec![MonitorInfo {
            index: 0,
            device: "DISPLAY1".into(),
            rect: Rect::new(0, 0, 1920, 1200),
            work: Rect::new(0, 0, 1920, 1160),
            dpi: 96,
            primary: true,
        }];
        let cfg = Config::default();
        let mk = |t, x| trace::Expectation {
            t_us: t,
            hwnd: 7,
            rect: Rect::new(x, 10, 100, 100),
            monitor: "m".into(),
            kind: "tile".into(),
            hidden: false,
            animate_ms: 180,
            startup: false,
            live: false,
            cover: false,
            scene: 0,
        };
        // Trace history from before the recording; only the layout live at the start survives.
        let exps = merge_expectations(
            &[mk(10_000, 0), mk(20_000, 300)],
            &monitors,
            1_000_000,
            3_000_000,
            &cfg,
        );
        assert_eq!(exps.len(), 1);
        assert_eq!(exps[0].rect.x, 300);
        assert!(exps[0].clamped);
        assert_eq!(exps[0].t_us, 1_000_000);
        assert_eq!(exps[0].settle_us, 1_000_000 + 80_000);
    }

    #[test]
    fn a_five_px_shifted_window_fails_the_position_verdict() {
        let cfg = Config::default();
        let mut img = Image::solid(320, 200, [0, 0, 90]);
        let actual = Rect::new(5, 0, 150, 200);
        let right = Rect::new(161, 0, 159, 200);
        img.fill(actual, [24, 24, 24]);
        img.fill(right, [30, 30, 30]);
        let expected = Rect::new(0, 0, 150, 200);
        let ctx = image::LayoutContext::for_image(&img);
        let fit = image::fit_outline(&img, expected, cfg.edge_search_px, cfg.min_edge_score, &ctx);
        assert_eq!(fit.measured, Some(actual), "{fit:?}");
        let (verdict, detail) = position_verdict(
            expected,
            Some(actual),
            fit.measured,
            cfg.position_tolerance_px,
            fit.score,
        );
        assert_eq!(verdict, Verdict::Fail, "{detail}");
    }

    fn row(t: i64, state: FrameState) -> FrameRow {
        FrameRow {
            present_us: t,
            state,
            rotate_stall_us: 0,
        }
    }

    #[test]
    fn frozen_needs_the_picture_to_stay_unchanged_after_the_activity_began() {
        let thr = 300_000;
        // Idle since 0, a window moves at 2.0 s: at 2.05 s it is too early to call it frozen ...
        assert_eq!(frozen_since(&[2_000_000], 0, 2_050_000, thr), None);
        // ... and only if the screen is still identical 300 ms after the activity is it a freeze,
        // reported at the time of the activity.
        assert_eq!(
            frozen_since(&[2_000_000], 0, 2_300_000, thr),
            Some(2_000_000)
        );
        // Activity before the static run began does not count.
        assert_eq!(frozen_since(&[100], 1_000_000, 9_000_000, thr), None);
        // No activity at all: an idle screen is not frozen.
        assert_eq!(frozen_since(&[], 0, 9_000_000, thr), None);
        // The first activity inside the run decides.
        assert_eq!(
            frozen_since(&[500_000, 900_000], 0, 900_000, thr),
            Some(500_000)
        );
    }

    #[test]
    fn os_rectangles_stand_in_only_when_there_is_no_planor_trace_at_all() {
        assert!(use_os_fallback(false, false));
        assert!(
            !use_os_fallback(true, false),
            "EXPECT exists for other monitors: nothing is claimed here"
        );
        assert!(!use_os_fallback(false, true));
        assert!(!use_os_fallback(true, true));
    }

    #[test]
    fn the_first_os_snapshot_is_a_baseline_not_window_activity() {
        let monitor = MonitorInfo {
            index: 0,
            device: "D".into(),
            rect: Rect::new(0, 0, 1920, 1200),
            work: Rect::new(0, 0, 1920, 1140),
            dpi: 96,
            primary: true,
        };
        let win = |x: i32| OsWindow {
            hwnd: 5,
            class: "App".into(),
            rect: Rect::new(x, 0, 500, 500),
            z: 0,
            cloaked: false,
            foreground: true,
            minimized: false,
        };
        let snaps = vec![
            OsSnapshot {
                t_us: 1_000,
                windows: vec![win(0)],
            },
            OsSnapshot {
                t_us: 2_000,
                windows: vec![win(0)],
            },
            OsSnapshot {
                t_us: 3_000,
                windows: vec![win(40)],
            },
        ];
        assert_eq!(monitor_activity_times(&monitor, &[], &snaps), vec![3_000]);
    }

    #[test]
    fn tiles_still_animating_are_not_settled() {
        let e = |settle| Exp {
            hwnd: 1,
            rect: Rect::new(0, 0, 10, 10),
            kind: "tile".into(),
            hidden: false,
            t_us: 1_000,
            animate_ms: 180,
            settle_us: settle,
            end_us: 10_000_000,
            clamped: false,
            startup: false,
            live: false,
            cover: false,
        };
        let exps = vec![e(1_260_000), e(500)];
        assert!(!all_settled(&exps, 1_200_000));
        assert!(all_settled(&exps, 1_300_000));
        assert!(all_settled(&[], 5));
    }

    // ---- B: nothing is measured at a rectangle before the window has been placed there ----

    fn exp_at(hwnd: i64, t_us: i64, x: i32, startup: bool) -> Exp {
        Exp {
            hwnd,
            rect: Rect::new(x, 0, 100, 100),
            kind: "tile".into(),
            hidden: false,
            t_us,
            animate_ms: 180,
            settle_us: t_us + 260_000,
            end_us: 20_000_000,
            clamped: false,
            startup,
            live: false,
            cover: false,
        }
    }

    #[test]
    fn strict_jobs_cover_every_settled_frame() {
        let mut cfg = Config::default();
        cfg.strict_frames = true;
        let times = vec![1_000_000, 1_016_667, 1_033_334, 1_050_001];
        let mut e = exp_at(1, 1_000_000, 20, false);
        e.animate_ms = 0;
        e.settle_us = 1_000_000;
        let (jobs, _, _) = build_jobs(
            &[e],
            &[],
            &times,
            2_000_000,
            &cfg,
            Rect::new(0, 0, 320, 180),
        );
        for frame in 0..times.len() {
            let frame_jobs = jobs.get(&frame).expect("every frame scheduled");
            assert!(
                frame_jobs
                    .iter()
                    .any(|j| matches!(j, Job::Position { exp: 0, .. }))
            );
            assert!(
                frame_jobs
                    .iter()
                    .any(|j| matches!(j, Job::Interior { exp: 0, .. }))
            );
            assert!(frame_jobs.iter().any(|j| matches!(j, Job::Border { .. })));
        }
    }
    #[test]
    fn a_tile_has_not_arrived_until_the_window_matched_or_the_watch_time_passed() {
        let cfg = Config::default();
        let target = Rect::new(60, 40, 90, 70);
        let base = wall();
        let mut placed = wall();
        placed.fill(target, [220, 220, 220]);
        placed.outline(target, BORDER_COLOURS[0].1, 2);
        let layout = image::LayoutContext::for_image(&base);
        let mut track = LagTrack::new(target, 1_180_000).with_expect(1_000_000, 180);
        // Not placed yet: the position/border checks must wait, however late the sample time is.
        track.observe(&base, (0, 0), 1_400_000, 0, &cfg, &layout);
        assert!(!track.arrival_resolved(1_400_000));
        assert!(!track.arrival_resolved(1_999_999));
        // The watch time (1 s after EXPECT) passing without a match also settles the question: the lag
        // finding reports it, and the position check may then say what it sees.
        assert!(track.arrival_resolved(2_000_000));
        // A match resolves it immediately.
        let mut track = LagTrack::new(target, 1_180_000).with_expect(1_000_000, 180);
        track.observe(&placed, (0, 0), 1_500_000, 0, &cfg, &layout);
        assert!(track.done);
        assert!(track.arrival_resolved(1_500_000));
    }

    #[test]
    fn every_changed_expectation_is_linked_to_its_lag_track_and_startup_waits_longer() {
        let cfg = Config::default();
        let times: Vec<i64> = (0..400).map(|i| 1_000_000 + i * 16_667).collect();
        let exps = vec![
            exp_at(1, 1_000_000, 0, true),    // first appearance, startup scene
            exp_at(2, 1_000_000, 200, false), // first appearance, ordinary
            exp_at(1, 4_000_000, 0, false), // same rect again for window 1 after a merge gap: unchanged
        ];
        let (jobs, lag, exp_track) = build_jobs(
            &exps,
            &[],
            &times,
            7_000_000,
            &cfg,
            Rect::new(0, 0, 1000, 1000),
        );
        assert_eq!(exp_track, vec![Some(0), Some(1), None]);
        assert!(lag[0].startup && !lag[1].startup);
        assert_eq!(lag[0].watch_end_us(), 1_000_000 + 2_000_000);
        assert_eq!(lag[1].watch_end_us(), 1_000_000 + 1_000_000);
        // Position samples are still scheduled; the runner defers them until the arrival resolved.
        assert!(
            jobs.values()
                .flatten()
                .any(|j| matches!(j, Job::Position { exp: 0, .. }))
        );
    }

    // ---- D: the first scene after a daemon start has its own latency check ----

    #[test]
    fn startup_latency_is_a_number_that_fails_only_above_1500_ms() {
        assert_eq!(startup_verdict(Some(0), false, true), Verdict::Pass);
        assert_eq!(
            startup_verdict(Some(740), false, true),
            Verdict::Pass,
            "the real 0.5 to 0.8 s startup passes"
        );
        assert_eq!(startup_verdict(Some(1500), false, true), Verdict::Pass);
        assert_eq!(startup_verdict(Some(1501), false, true), Verdict::Fail);
        assert_eq!(
            startup_verdict(Some(2400), true, true),
            Verdict::Unmeasurable,
            "frames missing: only an upper bound"
        );
        assert_eq!(
            startup_verdict(None, false, true),
            Verdict::Fail,
            "never arrived"
        );
        assert_eq!(
            startup_verdict(None, false, false),
            Verdict::Unmeasurable,
            "edge never visible"
        );
        // The strict threshold is untouched for every later scene: 61 ms late is a failure there.
        let cfg = Config::default();
        assert_eq!(cfg.lag_ms, 50);
    }

    // ---- C2: a desktop that is not clean is reported, and does not fail position/border ----

    #[test]
    fn foreign_windows_in_the_free_work_area_make_the_environment_dirty() {
        let tile = Rect::new(100, 60, 200, 120);
        let excluded = [tile.expand(24)];
        let area = Rect::new(0, 0, 640, 360);
        let mut clean = Image::solid(640, 360, [0, 0, 90]);
        clean.fill(tile, [200, 200, 200]);
        let f = image::foreign_content_fraction(&clean, area, &excluded, 8).unwrap();
        assert!(f < 0.01, "{f}");
        // A user's window (here: a big light block) behind the tiles and showing past them.
        let mut dirty = clean.clone();
        dirty.fill(Rect::new(320, 0, 320, 360), [230, 230, 235]);
        let f = image::foreign_content_fraction(&dirty, area, &excluded, 8).unwrap();
        assert!(f > 0.4, "{f}");
        // The tile itself (and the margin around it for shadow and border) never counts as foreign.
        let mut only_tile = Image::solid(640, 360, [0, 0, 90]);
        only_tile.fill(tile.expand(20), [10, 200, 10]);
        let f = image::foreign_content_fraction(&only_tile, area, &excluded, 8).unwrap();
        assert!(f < 0.01, "{f}");
        // Too small a free area says nothing.
        assert_eq!(
            image::foreign_content_fraction(&clean, Rect::new(0, 0, 16, 16), &[], 8),
            None
        );

        let mut env = EnvTracker::default();
        env.observe(10, 0, Some(0.0));
        assert!(!env.not_clean());
        env.observe(20, 1, Some(0.6));
        env.observe(30, 2, Some(0.7));
        assert!(env.not_clean());
        assert_eq!(env.first_dirty.map(|d| d.0), Some(20));
        // Frames that could not be measured are not counted either way.
        env.observe(40, 3, None);
        assert_eq!(env.frames, 3);
    }

    #[test]
    fn a_foreign_window_raised_over_a_tile_is_found_in_the_os_snapshot() {
        let win = |hwnd: i64, class: &str, z: i64, rect: Rect| OsWindow {
            hwnd,
            class: class.into(),
            rect,
            z,
            cloaked: false,
            foreground: false,
            minimized: false,
        };
        let tile = Rect::new(0, 0, 957, 1140);
        let tiles = [(10i64, tile), (11, Rect::new(963, 0, 957, 1140))];
        let tile_windows = [
            win(10, "Sentinel", 5, tile),
            win(11, "Sentinel", 6, Rect::new(963, 0, 957, 1140)),
        ];
        let with = |extra: OsWindow| {
            let mut v = vec![extra];
            v.extend(tile_windows.iter().cloned());
            v
        };
        // The developer's app, above the tiles and covering one of them.
        let app = win(99, "Chrome_WidgetWin_1", 0, Rect::new(100, 50, 1400, 1000));
        assert_eq!(
            occluding_foreign_window(&with(app.clone()), &tiles).as_deref(),
            Some("Chrome_WidgetWin_1")
        );
        // The same window below the tiles is hidden by them: fine.
        let below = OsWindow {
            z: 9,
            ..app.clone()
        };
        assert_eq!(occluding_foreign_window(&with(below), &tiles), None);
        // Planor's overlay, the taskbar, tiny, cloaked and minimised windows never count.
        for other in [
            OsWindow {
                class: "Planor.Composition".into(),
                ..app.clone()
            },
            OsWindow {
                class: "Shell_TrayWnd".into(),
                ..app.clone()
            },
            OsWindow {
                rect: Rect::new(100, 50, 60, 60),
                ..app.clone()
            },
            OsWindow {
                cloaked: true,
                ..app.clone()
            },
            OsWindow {
                minimized: true,
                ..app.clone()
            },
            OsWindow {
                rect: Rect::new(1900, 1100, 400, 400),
                ..app.clone()
            }, // barely touches a tile
        ] {
            assert_eq!(occluding_foreign_window(&with(other), &tiles), None);
        }
    }

    fn mk_check(id: u64, kind: &str, verdict: &str, monitor: u32) -> Check {
        Check {
            id,
            kind: kind.into(),
            verdict: verdict.into(),
            monitor,
            hwnd: None,
            frame_index: None,
            time_qpc_us: 0,
            time_ms: 0,
            expected: None,
            reported: None,
            measured: None,
            diff_expected_reported_px: None,
            diff_expected_measured_px: None,
            diff_reported_measured_px: None,
            detail: "9 px off".into(),
            note: None,
            suspect: None,
            duration_ms: None,
            arrival_ms: None,
            late_ms: None,
            severity: 2,
        }
    }

    #[test]
    fn a_dirty_monitor_downgrades_its_position_and_border_failures_only() {
        let mut checks = vec![
            mk_check(1, "position", "fail", 0),
            mk_check(2, "border_missing", "fail", 0),
            mk_check(3, "border", "fail", 0),
            mk_check(4, "position", "fail", 1), // another monitor: untouched
            mk_check(5, "lag", "fail", 0), // arrival is read from the same pixels: downgraded too
            mk_check(6, "position", "pass", 0), // a pass stays a pass
            mk_check(7, "pacing", "fail", 0),
        ];
        let mut suspects = vec![Suspect {
            check_id: 1,
            monitor: 0,
            frame_index: None,
            time_qpc_us: 0,
            time_ms: 0,
            kind: "position".into(),
            verdict: "fail".into(),
            detail: String::new(),
            note: None,
            expected: None,
            measured: None,
            crop: None,
            monitor_png: None,
            nearby_events: vec![],
        }];
        let n = downgrade_for_environment(&mut checks, &mut suspects, 0, "5/5 frames");
        assert_eq!(n, 4);
        let v: Vec<&str> = checks.iter().map(|c| c.verdict.as_str()).collect();
        assert_eq!(
            v,
            [
                "unmeasurable",
                "unmeasurable",
                "unmeasurable",
                "fail",
                "unmeasurable",
                "pass",
                "fail"
            ]
        );
        assert!(
            checks[0]
                .detail
                .starts_with("environment_not_clean (5/5 frames)"),
            "{}",
            checks[0].detail
        );
        assert!(checks[0].detail.contains("9 px off"));
        assert_eq!(checks[0].severity, 1);
        assert_eq!(suspects[0].verdict, "unmeasurable");
    }

    // ---- E: a pacing gap is attributed to the recorder when it stalled itself ----

    #[test]
    fn a_pacing_gap_is_explained_by_a_slow_capture_call_of_the_same_monitor() {
        let events = vec![
            json!({"kind":"capture","event":"slow_acquire","monitor":2,"t":1_000_000,"ms":70,
                   "acquire_next_frame_ms":2,"gpu_copy_map_ms":6,"cpu_copy_rotate_ms":62}),
            json!({"kind":"capture","event":"slow_acquire","monitor":1,"t":5_000_000,"ms":90}),
        ];
        let text =
            slow_acquire_in(&events, 2, 1_010_000, 1_090_000).expect("overlaps the 70 ms call");
        assert!(
            text.contains("70 ms") && text.contains("CPU copy/rotate 62 ms"),
            "{text}"
        );
        assert!(text.contains("recorder stall"));
        // Another monitor's call, or a gap that does not overlap, is not an explanation.
        assert_eq!(slow_acquire_in(&events, 0, 1_010_000, 1_090_000), None);
        assert_eq!(slow_acquire_in(&events, 2, 2_000_000, 2_100_000), None);
        assert_eq!(slow_acquire_in(&events, 2, 5_000_000, 5_090_000), None);
    }

    #[test]
    fn gaps_in_the_timeline_are_stretches_of_missing_frames() {
        let times = [0, 16_667, 33_334, 200_000, 216_667];
        let gaps = gap_stretches(&times, 50_000);
        assert_eq!(gaps.len(), 1);
        assert_eq!((gaps[0].start_us, gaps[0].end_us), (33_334, 200_000));
        assert!(gap_stretches(&times, 300_000).is_empty());
    }

    #[test]
    fn lost_stretches_are_found_with_start_duration_and_frame_count() {
        let p = 16_667;
        let mut rows = Vec::new();
        for i in 0..10 {
            rows.push(row(1_000_000 + i * p, FrameState::Ok));
        }
        for i in 10..40 {
            rows.push(row(1_000_000 + i * p, FrameState::Lost));
        }
        rows.push(row(1_000_000 + 40 * p, FrameState::Reopened));
        for i in 41..50 {
            rows.push(row(1_000_000 + i * p, FrameState::Ok));
        }
        let lost = lost_stretches(&rows);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].first_frame, 10);
        assert_eq!(lost[0].frames, 30);
        assert_eq!(lost[0].start_us, 1_000_000 + 10 * p);
        assert_eq!(lost[0].duration_ms(), 500);
        // A loss that lasts until the recording ends still has a duration.
        let tail = vec![
            row(0, FrameState::Ok),
            row(16_000, FrameState::Lost),
            row(32_000, FrameState::Lost),
        ];
        let lost = lost_stretches(&tail);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].frames, 2);
        assert_eq!(lost[0].duration_ms(), 32);
        assert!(lost_stretches(&[row(0, FrameState::Ok), row(1, FrameState::Reopened)]).is_empty());
    }

    #[test]
    fn a_rectangle_change_is_read_from_capture_events() {
        let monitor = MonitorInfo {
            index: 1,
            device: "\\\\.\\DISPLAY2".into(),
            rect: Rect::new(1920, 0, 2560, 1440),
            work: Rect::new(1920, 0, 2560, 1400),
            dpi: 96,
            primary: false,
        };
        let same = json!({"kind":"capture","event":"reopened","monitor":1,"t":5,"rect":[1920,0,2560,1440]});
        assert_eq!(rect_change(&[same], &monitor), None);
        let moved =
            json!({"kind":"capture","event":"reopened","monitor":1,"t":9,"rect":[0,0,2560,1440]});
        assert_eq!(
            rect_change(&[moved], &monitor),
            Some((9, Rect::new(0, 0, 2560, 1440)))
        );
        let other = json!({"kind":"capture","event":"reopened","monitor":0,"t":9,"rect":[0,0,1,1]});
        assert_eq!(rect_change(&[other], &monitor), None);
        let topo = json!({"kind":"capture","event":"topology","t":7,"monitors":[
            {"index":0,"device":"\\\\.\\DISPLAY1","rect":[0,0,1920,1200]},
            {"index":1,"device":"\\\\.\\DISPLAY2","rect":[1920,0,1920,1080]}]});
        assert_eq!(
            rect_change(&[topo], &monitor),
            Some((7, Rect::new(1920, 0, 1920, 1080)))
        );
        let ok = json!({"kind":"capture","event":"topology","t":7,"monitors":[
            {"index":1,"device":"\\\\.\\DISPLAY2","rect":[1920,0,2560,1440]}]});
        assert_eq!(rect_change(&[ok], &monitor), None);
    }

    #[test]
    fn audio_offsets_are_relative_to_each_monitors_first_frame() {
        let audio = AudioMeta {
            start_qpc_us: 10_000_000 + 1_603_000,
            ..AudioMeta::default()
        };
        let offsets = audio_offsets(&audio, &[(0, 10_000_000), (2, 10_050_000)]);
        assert_eq!(
            offsets[0],
            AudioOffset {
                monitor: 0,
                first_frame_qpc_us: 10_000_000,
                offset_ms: 1603
            }
        );
        assert_eq!(offsets[1].offset_ms, 1553);
        // Audio that began before the first frame has a negative offset.
        let early = AudioMeta {
            start_qpc_us: 9_900_000,
            ..AudioMeta::default()
        };
        assert_eq!(audio_offsets(&early, &[(0, 10_000_000)])[0].offset_ms, -100);
    }

    #[test]
    fn the_lost_reason_and_dropped_frames_come_from_capture_events() {
        let events = vec![
            json!({"kind":"capture","event":"lost","monitor":2,"t":1_000_000,"reason":"ACCESS_LOST"}),
            json!({"kind":"capture","event":"lost","monitor":1,"t":1_000_100,"reason":"other monitor"}),
            json!({"kind":"capture","event":"encoder_behind","monitor":2,"t":2_000_000,"dropped":7}),
            json!({"kind":"capture","event":"encoder_behind","monitor":2,"t":3_000_000,"dropped":3}),
        ];
        assert_eq!(
            lost_reason(&events, 2, 1_010_000).as_deref(),
            Some("ACCESS_LOST")
        );
        assert_eq!(lost_reason(&events, 2, 9_000_000), None);
        assert_eq!(dropped_frames(&events, 2), (10, Some(2_000_000)));
        assert_eq!(dropped_frames(&events, 0), (0, None));
    }

    #[test]
    fn os_fallback_ignores_the_desktop_and_taskbar() {
        let monitors = vec![MonitorInfo {
            index: 0,
            device: "DISPLAY1".into(),
            rect: Rect::new(0, 0, 1920, 1200),
            work: Rect::new(0, 0, 1920, 1160),
            dpi: 96,
            primary: true,
        }];
        let snap = OsSnapshot {
            t_us: 1_000_000,
            windows: vec![
                OsWindow {
                    hwnd: 1,
                    class: "Progman".into(),
                    rect: Rect::new(0, 0, 1920, 1200),
                    z: 0,
                    cloaked: false,
                    foreground: false,
                    minimized: false,
                },
                OsWindow {
                    hwnd: 2,
                    class: "Notepad".into(),
                    rect: Rect::new(100, 100, 500, 400),
                    z: 1,
                    cloaked: false,
                    foreground: true,
                    minimized: false,
                },
            ],
        };
        let exps = synth_expectations_from_os(&[snap], &monitors, 2_000_000);
        assert_eq!(exps.len(), 1);
        assert_eq!(exps[0].hwnd, 2);
        assert_eq!(exps[0].kind, "os");
    }
}

#[cfg(test)]
mod lag_slack_tests {
    use super::*;

    /// The 61 ms lag that failed the 50 ms threshold on the portrait monitor of run drag-to-other-landscape-monitor-15292:
    /// its arrival frame followed a 34 ms gap in the frame stream (no slow_acquire event is logged below 40 ms),
    /// so its timestamp carried about 34 ms of recorder work. Measured against 50 + 34 ms it passes.
    #[test]
    fn rotated_arrival_frame_is_judged_with_its_recorder_stall() {
        assert!(
            61_000 <= lag_limit_us(50, 34_000),
            "61 ms must pass when 34 ms of it is recorder stall"
        );
        assert!(
            61_000 > lag_limit_us(50, 0),
            "an unrotated monitor keeps the plain 50 ms threshold"
        );
    }

    #[test]
    fn stall_widens_the_limit_by_exactly_the_stall() {
        assert_eq!(lag_limit_us(50, 0), 50_000);
        assert_eq!(lag_limit_us(50, 34_000), 84_000);
        assert_eq!(
            lag_limit_us(50, -5),
            50_000,
            "a negative stall never tightens the threshold"
        );
        // A real lag beyond threshold + stall still fails.
        assert!(90_000 > lag_limit_us(50, 34_000));
    }

    #[test]
    fn frame_csv_reads_the_stall_column_and_older_layouts() {
        let rows = parse_frame_rows(
            "index,present_qpc_us,changed,state,rotate_stall_us\n0,1000,1,ok,34000\n1,2000,0,ok,0\n",
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].present_us, rows[0].rotate_stall_us),
            (1000, 34_000)
        );
        assert_eq!(rows[1].rotate_stall_us, 0);

        // Recordings made before the stall column existed: the stall is zero, nothing else changes.
        let old =
            parse_frame_rows("index,present_qpc_us,changed,state\n0,1000,1,ok\n1,2000,0,lost\n")
                .unwrap();
        assert_eq!(old[1].state, FrameState::Lost);
        assert!(old.iter().all(|r| r.rotate_stall_us == 0));
        let oldest = parse_frame_rows("index,present_qpc_us\n0,1000\n").unwrap();
        assert_eq!(
            (
                oldest[0].present_us,
                oldest[0].state,
                oldest[0].rotate_stall_us
            ),
            (1000, FrameState::Ok, 0)
        );
    }

    #[test]
    fn drag_border_off_monitor_part_is_not_sampled() {
        // monitor 240x180, work 240x140 (taskbar below); the dragged window hangs off the bottom
        let mut img = Image::solid(240, 180, [0, 0, 90]);
        let blue = [59u8, 130, 246];
        let r = Rect::new(40, 30, 120, 300);
        // outline painted only where it is visible (left, right, top)
        img.fill(Rect::new(38, 28, 124, 2), blue);
        img.fill(Rect::new(38, 28, 2, 112), blue);
        img.fill(Rect::new(160, 28, 2, 112), blue);
        let work = Rect::new(0, 0, 240, 140);
        let tb = [Rect::new(0, 140, 240, 40)];
        let (hit, total, on_tb) = drag_border_samples(&img, r, blue, work, &tb);
        assert!(total > 0 && hit == total, "{hit}/{total}");
        assert_eq!(on_tb, 0);
        // the unpainted bottom (y=330) lies outside the frame and adds no samples
        let (_, total_small, _) =
            drag_border_samples(&img, Rect::new(40, 30, 120, 100), blue, work, &tb);
        assert!(total_small > 0);
        // a missing outline is still detected
        let plain = Image::solid(240, 180, [0, 0, 90]);
        let (hit0, total0, _) = drag_border_samples(&plain, r, blue, work, &tb);
        assert!(total0 > 0 && hit0 == 0);
    }

    #[test]
    fn stray_paint_flags_border_colour_outside_allowed_regions() {
        let blue = [59u8, 130, 246];
        let mut img = Image::solid(300, 200, [0, 0, 90]);
        img.outline(Rect::new(20, 20, 100, 80), blue, 2);
        let allowed = [Rect::new(10, 10, 120, 100)];
        assert!(stray_paint(&img, &allowed, &BORDER_COLOURS, 30, 40).is_none());
        // the same outline painted on another part of the screen (e.g. another monitor) is stray
        img.outline(Rect::new(180, 100, 90, 70), blue, 2);
        let (n, bb) = stray_paint(&img, &allowed, &BORDER_COLOURS, 30, 40).unwrap();
        assert!(n >= 40);
        assert!(bb.x >= 180 && bb.y >= 100, "{bb:?}");
        // a few stray pixels (below the threshold) are ignored
        let mut few = Image::solid(300, 200, [0, 0, 90]);
        few.fill(Rect::new(200, 150, 5, 5), blue);
        assert!(stray_paint(&few, &allowed, &BORDER_COLOURS, 30, 40).is_none());
    }
}
