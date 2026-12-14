//! Live rule-violation auto-flagger with selectable CPU effort levels.
//!
//! Effort levels (`diagnostics.auto_flagger_level`):
//! - `off`:      Disabled (0% CPU).
//! - `light`:    In-memory geometry & window-rule invariants on settle + every 2s.
//! - `standard`: `light` + Win32 OS rect drift, Z-order border-clip-through-unmanaged-app,
//!               and ghost-border checks on settle + every 1s.
//! - `deep`:     `standard` + pixel-level border-clip & taskbar scan on sampled DXGI frames (~4 Hz).
//! - `full`:     `deep` + pixel scan on every captured DXGI frame + automatic incident evidence pinning.
//!
//! All findings are labeled with `rule_code`, `severity`, `layer`, `process_name`, `expected_rect`,
//! and `actual_rect`, deduplicated into episodes, and persisted in `planor.db` (`verification_findings`).

use crate::db::{DbEvent, DiagnosticsConfig, FindingRow, FlaggerLevel, IncidentRequest};
use planor::Rect;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct MonitorSnap {
    pub index: i64,
    pub name: String,
    pub bounds: Rect,
    pub work: Rect,
    pub taskbar_rects: Vec<Rect>,
}

#[derive(Clone, Debug)]
pub struct TileSnap {
    pub hwnd: isize,
    pub monitor_index: i64,
    pub monitor_name: String,
    pub expected: Rect,
    pub actual_os: Option<Rect>,
    pub parked: bool,
    pub hidden: bool,
    pub fullscreen: bool,
    pub focused: bool,
    pub stacked_inactive: bool,
    pub process_name: Option<String>,
    pub rule_action: Option<String>,
    pub is_elevated: Option<bool>,
    pub is_cloaked: bool,
    pub is_minimized: bool,
    pub is_alive: bool,
    pub is_on_current_desktop: bool,
}

#[derive(Clone, Debug)]
pub struct BorderSnap {
    pub hwnd: isize,
    pub monitor_index: i64,
    pub rect: Rect,
    pub stroke_px: i32,
    pub rgb: [u8; 3],
}

#[derive(Clone, Debug)]
pub struct UnmanagedSnap {
    pub hwnd: isize,
    pub rect: Rect,
    pub process_name: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SceneSnapshot {
    pub qpc_us: i64,
    pub seq: i64,
    pub settled: bool,
    pub monitors: Vec<MonitorSnap>,
    pub tiles: Vec<TileSnap>,
    pub borders: Vec<BorderSnap>,
    pub holes: Vec<Rect>,
    pub unmanaged_above: Vec<UnmanagedSnap>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagCandidate {
    pub monitor_index: i64,
    pub rule_code: &'static str,
    pub severity: &'static str,
    pub layer: &'static str,
    pub window_hwnd: Option<isize>,
    pub process_name: Option<String>,
    pub expected_rect: Option<Rect>,
    pub actual_rect: Option<Rect>,
    pub detail: String,
}

static SCENE: OnceLock<RwLock<Option<Arc<SceneSnapshot>>>> = OnceLock::new();
static TOTAL_FLAGS: AtomicU64 = AtomicU64::new(0);
static LAST_EMIT: OnceLock<Mutex<HashMap<(String, Option<isize>), Instant>>> = OnceLock::new();
static LAST_PIN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_DIAG: OnceLock<RwLock<DiagnosticsConfig>> = OnceLock::new();

fn scene_lock() -> &'static RwLock<Option<Arc<SceneSnapshot>>> {
    SCENE.get_or_init(|| RwLock::new(None))
}

fn emit_cooldown_lock() -> &'static Mutex<HashMap<(String, Option<isize>), Instant>> {
    LAST_EMIT.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pin_cooldown_lock() -> &'static Mutex<Option<Instant>> {
    LAST_PIN.get_or_init(|| Mutex::new(None))
}

fn diag_lock() -> &'static RwLock<DiagnosticsConfig> {
    LAST_DIAG.get_or_init(|| RwLock::new(DiagnosticsConfig::default()))
}

/// Update the active diagnostics config snapshot so render/daemon animation detectors can emit flags.
pub fn set_diag(diag: &DiagnosticsConfig) {
    if let Ok(mut g) = diag_lock().write() {
        *g = diag.clone();
    }
}

/// True when an OS frame sits on one of Planor's 1 px monitor edge-park strips (e.g. y = mon.h - 1).
pub fn is_edge_parked_on_monitor(actual: Rect, mon_bounds: Rect) -> bool {
    let at_bottom =
        actual.y >= mon_bounds.y + mon_bounds.h - 2 && actual.y <= mon_bounds.y + mon_bounds.h + 2;
    let at_top = actual.y + actual.h <= mon_bounds.y + 2 && actual.y + actual.h >= mon_bounds.y - 2;
    let at_right =
        actual.x >= mon_bounds.x + mon_bounds.w - 2 && actual.x <= mon_bounds.x + mon_bounds.w + 2;
    let at_left =
        actual.x + actual.w <= mon_bounds.x + 2 && actual.x + actual.w >= mon_bounds.x - 2;
    at_bottom || at_top || at_right || at_left
}

/// Detect non-1:1 proxy scaling (> 3% on either axis or aspect distortion) or wide 1 px edge-smear strips (> 32 px).
pub fn check_proxy_aspect(src: Rect, dst: Rect) -> Option<String> {
    if src.w <= 0 || src.h <= 0 || dst.w <= 0 || dst.h <= 0 {
        return None;
    }
    if (src.w == 1 && dst.w > 32) || (src.h == 1 && dst.h > 32) {
        return Some(format!(
            "1px edge-smear proxy src={}x{} stretched to dst={}x{}",
            src.w, src.h, dst.w, dst.h
        ));
    }
    let sx = dst.w as f64 / src.w as f64;
    let sy = dst.h as f64 / src.h as f64;
    if (sx - 1.0).abs() > 0.03
        || (sy - 1.0).abs() > 0.03
        || (sy > 0.0 && (sx / sy - 1.0).abs() > 0.03)
    {
        return Some(format!(
            "deformed proxy scale src={}x{} -> dst={}x{} (scale_x={sx:.2}, scale_y={sy:.2})",
            src.w, src.h, dst.w, dst.h
        ));
    }
    None
}

/// Emit a single animation/runtime auto-flagger finding from render or daemon threads.
#[allow(clippy::too_many_arguments)]
pub fn emit_runtime_flag(
    rule_code: &'static str,
    severity: &'static str,
    layer: &'static str,
    seq: i64,
    window_hwnd: Option<isize>,
    expected_rect: Option<Rect>,
    actual_rect: Option<Rect>,
    detail: String,
) {
    let diag = diag_lock().read().map(|g| g.clone()).unwrap_or_default();
    if diag.eff_flagger_level() == FlaggerLevel::Off {
        return;
    }
    emit_candidates(
        vec![FlagCandidate {
            monitor_index: 0,
            rule_code,
            severity,
            layer,
            window_hwnd,
            process_name: None,
            expected_rect,
            actual_rect,
            detail,
        }],
        crate::perf::qpc_us(),
        seq,
        &diag,
    );
}

pub fn total_flags() -> u64 {
    TOTAL_FLAGS.load(Ordering::Relaxed)
}

/// Publish the latest daemon scene snapshot so the recorder thread can run pixel checks with 0 daemon stall.
pub fn publish_scene(snap: Arc<SceneSnapshot>) {
    if let Ok(mut g) = scene_lock().write() {
        *g = Some(snap);
    }
}

pub fn clear_scene() {
    if let Ok(mut g) = scene_lock().write() {
        *g = None;
    }
}

pub fn latest_scene() -> Option<Arc<SceneSnapshot>> {
    scene_lock().read().ok().and_then(|g| g.clone())
}

/// How frequently the daemon tick runs geometry/OS audits for each effort tier.
pub fn daemon_poll_interval(level: FlaggerLevel) -> Option<Duration> {
    match level {
        FlaggerLevel::Off => None,
        FlaggerLevel::Light => Some(Duration::from_secs(2)),
        FlaggerLevel::Standard => Some(Duration::from_secs(1)),
        FlaggerLevel::Deep => Some(Duration::from_millis(750)),
        FlaggerLevel::Full => Some(Duration::from_millis(500)),
    }
}

/// Pixel scan stride on captured DXGI frames (1 = every frame, 4 = every 4th frame).
pub fn pixel_frame_stride(level: FlaggerLevel) -> Option<i64> {
    match level {
        FlaggerLevel::Deep => Some(4),
        FlaggerLevel::Full => Some(1),
        _ => None,
    }
}

/// Compute taskbar strip rects from a monitor's full bounds and work area.
pub fn taskbar_rects_for_monitor(bounds: Rect, work: Rect) -> Vec<Rect> {
    let mut out = Vec::new();
    if work.y > bounds.y {
        out.push(Rect {
            x: bounds.x,
            y: bounds.y,
            w: bounds.w,
            h: work.y - bounds.y,
        });
    }
    let b_bot = bounds.y + bounds.h;
    let w_bot = work.y + work.h;
    if b_bot > w_bot {
        out.push(Rect {
            x: bounds.x,
            y: w_bot,
            w: bounds.w,
            h: b_bot - w_bot,
        });
    }
    if work.x > bounds.x {
        out.push(Rect {
            x: bounds.x,
            y: work.y,
            w: work.x - bounds.x,
            h: work.h,
        });
    }
    let b_right = bounds.x + bounds.w;
    let w_right = work.x + work.w;
    if b_right > w_right {
        out.push(Rect {
            x: w_right,
            y: work.y,
            w: b_right - w_right,
            h: work.h,
        });
    }
    out
}

/// Parse `#RRGGBB` hex color into `[r, g, b]`.
pub fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let s = hex.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}

fn rect_json(r: Rect) -> String {
    format!("[{},{},{},{}]", r.x, r.y, r.w, r.h)
}

fn border_edge_strips(r: Rect, stroke_px: i32) -> [Rect; 4] {
    let s = stroke_px.clamp(2, 16);
    [
        Rect {
            x: r.x,
            y: r.y,
            w: r.w,
            h: s.min(r.h),
        },
        Rect {
            x: r.x,
            y: (r.y + r.h - s).max(r.y),
            w: r.w,
            h: s.min(r.h),
        },
        Rect {
            x: r.x,
            y: r.y,
            w: s.min(r.w),
            h: r.h,
        },
        Rect {
            x: (r.x + r.w - s).max(r.x),
            y: r.y,
            w: s.min(r.w),
            h: r.h,
        },
    ]
}

fn intersect_gt(a: Rect, b: Rect, min_px: i32) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    let ov = Rect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    };
    if ov.w > min_px && ov.h > min_px {
        Some(ov)
    } else {
        None
    }
}

/// Light effort: fast in-memory geometry & window-rule checks (zero extra Win32 calls).
pub fn evaluate_light(snap: &SceneSnapshot) -> Vec<FlagCandidate> {
    let mut out = Vec::new();
    let visible_tiles: Vec<&TileSnap> = snap
        .tiles
        .iter()
        .filter(|t| !t.parked && !t.hidden && !t.stacked_inactive)
        .collect();

    for i in 0..visible_tiles.len() {
        for j in (i + 1)..visible_tiles.len() {
            let a = visible_tiles[i];
            let b = visible_tiles[j];
            if a.monitor_name != b.monitor_name || a.fullscreen || b.fullscreen {
                continue;
            }
            if let Some(ov) = intersect_gt(a.expected, b.expected, 2) {
                out.push(FlagCandidate {
                    monitor_index: a.monitor_index,
                    rule_code: "tile_overlap",
                    severity: "error",
                    layer: "geometry",
                    window_hwnd: Some(a.hwnd),
                    process_name: a.process_name.clone(),
                    expected_rect: Some(a.expected),
                    actual_rect: Some(b.expected),
                    detail: format!(
                        "tiled windows {} ({}) and {} ({}) overlap by {}x{} at ({},{})",
                        a.hwnd,
                        a.process_name.as_deref().unwrap_or("?"),
                        b.hwnd,
                        b.process_name.as_deref().unwrap_or("?"),
                        ov.w,
                        ov.h,
                        ov.x,
                        ov.y
                    ),
                });
            }
        }
    }

    for t in &visible_tiles {
        if t.fullscreen {
            continue;
        }
        let Some(mon) = snap.monitors.iter().find(|m| m.name == t.monitor_name) else {
            continue;
        };
        let bleed_left = (mon.work.x - t.expected.x).max(0);
        let bleed_top = (mon.work.y - t.expected.y).max(0);
        let bleed_right = ((t.expected.x + t.expected.w) - (mon.work.x + mon.work.w)).max(0);
        let bleed_bot = ((t.expected.y + t.expected.h) - (mon.work.y + mon.work.h)).max(0);
        let max_bleed = bleed_left.max(bleed_top).max(bleed_right).max(bleed_bot);
        if max_bleed > 2 {
            out.push(FlagCandidate {
                monitor_index: mon.index,
                rule_code: "work_area_bleed",
                severity: "warning",
                layer: "geometry",
                window_hwnd: Some(t.hwnd),
                process_name: t.process_name.clone(),
                expected_rect: Some(mon.work),
                actual_rect: Some(t.expected),
                detail: format!(
                    "tile {} ({}) extends {}px past work area (l={bleed_left} t={bleed_top} r={bleed_right} b={bleed_bot})",
                    t.hwnd,
                    t.process_name.as_deref().unwrap_or("?"),
                    max_bleed
                ),
            });
        }
    }

    for b in &snap.borders {
        let Some(mon) = snap.monitors.iter().find(|m| m.index == b.monitor_index) else {
            continue;
        };
        for tb in &mon.taskbar_rects {
            let mut hit: Option<Rect> = None;
            for strip in border_edge_strips(b.rect, b.stroke_px) {
                for piece in crate::daemon::subtract_rects(strip, &snap.holes) {
                    if let Some(ov) = intersect_gt(piece, *tb, 0) {
                        hit = Some(ov);
                        break;
                    }
                }
                if hit.is_some() {
                    break;
                }
            }
            if let Some(ov) = hit {
                let proc_name = snap
                    .tiles
                    .iter()
                    .find(|t| t.hwnd == b.hwnd)
                    .and_then(|t| t.process_name.clone());
                out.push(FlagCandidate {
                    monitor_index: mon.index,
                    rule_code: "border_on_taskbar",
                    severity: "error",
                    layer: "geometry",
                    window_hwnd: Some(b.hwnd),
                    process_name: proc_name,
                    expected_rect: Some(mon.work),
                    actual_rect: Some(ov),
                    detail: format!(
                        "border for hwnd {} overlaps taskbar by {}x{} at ({},{})",
                        b.hwnd, ov.w, ov.h, ov.x, ov.y
                    ),
                });
                break;
            }
        }
        for other in &snap.monitors {
            if other.index == b.monitor_index {
                continue;
            }
            let mut bleed: Option<Rect> = None;
            for strip in border_edge_strips(b.rect, b.stroke_px) {
                for piece in crate::daemon::subtract_rects(strip, &snap.holes) {
                    if let Some(ov) = intersect_gt(piece, other.bounds, 0) {
                        bleed = Some(ov);
                        break;
                    }
                }
                if bleed.is_some() {
                    break;
                }
            }
            if let Some(ov) = bleed {
                let proc_name = snap
                    .tiles
                    .iter()
                    .find(|t| t.hwnd == b.hwnd)
                    .and_then(|t| t.process_name.clone());
                out.push(FlagCandidate {
                    monitor_index: other.index,
                    rule_code: "border_bleed_other_monitor",
                    severity: "error",
                    layer: "geometry",
                    window_hwnd: Some(b.hwnd),
                    process_name: proc_name,
                    expected_rect: Some(mon.work),
                    actual_rect: Some(ov),
                    detail: format!(
                        "border for hwnd {} on monitor {} bleeds onto monitor {} by {}x{} at ({},{})",
                        b.hwnd, mon.index, other.index, ov.w, ov.h, ov.x, ov.y
                    ),
                });
                break;
            }
        }
    }

    for t in &snap.tiles {
        if t.focused && (t.parked || t.hidden) {
            out.push(FlagCandidate {
                monitor_index: t.monitor_index,
                rule_code: "park_or_focus_violation",
                severity: "error",
                layer: "geometry",
                window_hwnd: Some(t.hwnd),
                process_name: t.process_name.clone(),
                expected_rect: Some(t.expected),
                actual_rect: t.actual_os,
                detail: format!(
                    "focused tile {} ({}) is unexpectedly parked={} hidden={}",
                    t.hwnd,
                    t.process_name.as_deref().unwrap_or("?"),
                    t.parked,
                    t.hidden
                ),
            });
        }
        if t.parked
            && !t.hidden
            && !t.is_minimized
            && !t.is_cloaked
            && let Some(check_rect) = t.actual_os
        {
            for mon in &snap.monitors {
                if let Some(ov) = intersect_gt(check_rect, mon.work, 4) {
                    out.push(FlagCandidate {
                        monitor_index: mon.index,
                        rule_code: "park_or_focus_violation",
                        severity: "warning",
                        layer: "geometry",
                        window_hwnd: Some(t.hwnd),
                        process_name: t.process_name.clone(),
                        expected_rect: None,
                        actual_rect: Some(check_rect),
                        detail: format!(
                            "parked window {} ({}) still overlaps monitor {} work area by {}x{}",
                            t.hwnd,
                            t.process_name.as_deref().unwrap_or("?"),
                            mon.index,
                            ov.w,
                            ov.h
                        ),
                    });
                    break;
                }
            }
        }
        if let Some(ref action) = t.rule_action
            && matches!(action.as_str(), "ignore" | "float")
        {
            out.push(FlagCandidate {
                monitor_index: t.monitor_index,
                rule_code: "window_rule_mismatch",
                severity: "error",
                layer: "geometry",
                window_hwnd: Some(t.hwnd),
                process_name: t.process_name.clone(),
                expected_rect: Some(t.expected),
                actual_rect: t.actual_os,
                detail: format!(
                    "window {} ({}) matches rule action='{action}' but is currently tiled",
                    t.hwnd,
                    t.process_name.as_deref().unwrap_or("?")
                ),
            });
        }
    }
    out
}

/// Standard effort: OS rect drift, border clipping through unmanaged apps, and ghost borders.
pub fn evaluate_standard(snap: &SceneSnapshot) -> Vec<FlagCandidate> {
    let mut out = Vec::new();

    if snap.settled {
        for t in &snap.tiles {
            if t.parked || t.hidden || t.stacked_inactive || t.fullscreen {
                continue;
            }
            let Some(actual) = t.actual_os else {
                continue;
            };
            if let Some(mon) = snap.monitors.iter().find(|m| m.name == t.monitor_name)
                && is_edge_parked_on_monitor(actual, mon.bounds)
            {
                out.push(FlagCandidate {
                    monitor_index: t.monitor_index,
                    rule_code: "edge_park_stuck_on_settle",
                    severity: "error",
                    layer: "animation",
                    window_hwnd: Some(t.hwnd),
                    process_name: t.process_name.clone(),
                    expected_rect: Some(t.expected),
                    actual_rect: Some(actual),
                    detail: format!(
                        "settled tile {} ({}) is still stuck at edge-park ({},{},{}x{}) while expected at ({},{},{}x{})",
                        t.hwnd,
                        t.process_name.as_deref().unwrap_or("?"),
                        actual.x,
                        actual.y,
                        actual.w,
                        actual.h,
                        t.expected.x,
                        t.expected.y,
                        t.expected.w,
                        t.expected.h,
                    ),
                });
                continue;
            }
            let dx = (actual.x - t.expected.x).abs();
            let dy = (actual.y - t.expected.y).abs();
            let dw = (actual.w - t.expected.w).abs();
            let dh = (actual.h - t.expected.h).abs();
            let max_delta = dx.max(dy).max(dw).max(dh);
            if max_delta > 8 {
                let sev = if max_delta > 40 { "error" } else { "warning" };
                let elev = if t.is_elevated == Some(true) {
                    " [elevated/UIPI]"
                } else {
                    ""
                };
                out.push(FlagCandidate {
                    monitor_index: t.monitor_index,
                    rule_code: "rect_drift",
                    severity: sev,
                    layer: "os_state",
                    window_hwnd: Some(t.hwnd),
                    process_name: t.process_name.clone(),
                    expected_rect: Some(t.expected),
                    actual_rect: Some(actual),
                    detail: format!(
                        "bad placement on {} ({}){elev}: max_delta={max_delta}px (dx={dx} dy={dy} dw={dw} dh={dh})",
                        t.hwnd,
                        t.process_name.as_deref().unwrap_or("?"),
                    ),
                });
            }
        }
    }

    for b in &snap.borders {
        let strips = border_edge_strips(b.rect, b.stroke_px);
        let uncarved: Vec<Rect> = strips
            .into_iter()
            .flat_map(|s| crate::daemon::subtract_rects(s, &snap.holes))
            .collect();
        for u in &snap.unmanaged_above {
            if u.hwnd == b.hwnd {
                continue;
            }
            let mut worst_ov: Option<Rect> = None;
            let mut worst_len = 0i32;
            for piece in &uncarved {
                if let Some(ov) = intersect_gt(*piece, u.rect, 0) {
                    let span = ov.w.max(ov.h);
                    if span >= 4 && span > worst_len {
                        worst_len = span;
                        worst_ov = Some(ov);
                    }
                }
            }
            if let Some(ov) = worst_ov {
                let tile_proc = snap
                    .tiles
                    .iter()
                    .find(|t| t.hwnd == b.hwnd)
                    .and_then(|t| t.process_name.as_deref())
                    .unwrap_or("?");
                out.push(FlagCandidate {
                    monitor_index: b.monitor_index,
                    rule_code: "border_clip_unmanaged",
                    severity: "error",
                    layer: "os_state",
                    window_hwnd: Some(b.hwnd),
                    process_name: u.process_name.clone().or_else(|| Some(tile_proc.to_string())),
                    expected_rect: Some(u.rect),
                    actual_rect: Some(ov),
                    detail: format!(
                        "border for hwnd {} ({tile_proc}) clips through unmanaged hwnd {} ({}) by {}x{} at ({},{}) without carved hole",
                        b.hwnd,
                        u.hwnd,
                        u.process_name.as_deref().unwrap_or("?"),
                        ov.w,
                        ov.h,
                        ov.x,
                        ov.y
                    ),
                });
            }
        }
    }

    for b in &snap.borders {
        match snap.tiles.iter().find(|t| t.hwnd == b.hwnd) {
            Some(t)
                if !t.is_alive || t.is_minimized || t.is_cloaked || !t.is_on_current_desktop =>
            {
                out.push(FlagCandidate {
                    monitor_index: b.monitor_index,
                    rule_code: "ghost_border",
                    severity: "error",
                    layer: "os_state",
                    window_hwnd: Some(b.hwnd),
                    process_name: t.process_name.clone(),
                    expected_rect: None,
                    actual_rect: Some(b.rect),
                    detail: format!(
                        "border painted for hwnd {} ({}) while alive={} min={} cloaked={} on_desktop={}",
                        b.hwnd,
                        t.process_name.as_deref().unwrap_or("?"),
                        t.is_alive,
                        t.is_minimized,
                        t.is_cloaked,
                        t.is_on_current_desktop
                    ),
                });
            }
            None => {
                out.push(FlagCandidate {
                    monitor_index: b.monitor_index,
                    rule_code: "ghost_border",
                    severity: "error",
                    layer: "os_state",
                    window_hwnd: Some(b.hwnd),
                    process_name: None,
                    expected_rect: None,
                    actual_rect: Some(b.rect),
                    detail: format!("border painted for untracked hwnd {}", b.hwnd),
                });
            }
            _ => {}
        }
    }

    out
}

fn color_matches_bgra(bgra: &[u8], idx: usize, rgb: [u8; 3], tol: i16) -> bool {
    if idx + 2 >= bgra.len() {
        return false;
    }
    let b = bgra[idx] as i16;
    let g = bgra[idx + 1] as i16;
    let r = bgra[idx + 2] as i16;
    (r - rgb[0] as i16).abs() <= tol
        && (g - rgb[1] as i16).abs() <= tol
        && (b - rgb[2] as i16).abs() <= tol
}

/// Map a desktop rectangle into a possibly scaled monitor capture. Use floor for the leading edge
/// and ceil for the trailing edge so any partially covered capture pixel remains in the scan.
fn capture_rect_for_desktop(
    region: Rect,
    mon_origin: (i32, i32),
    native_size: (u32, u32),
    frame_size: (u32, u32),
) -> Option<Rect> {
    if region.w <= 0 || region.h <= 0 || native_size.0 == 0 || native_size.1 == 0 {
        return None;
    }
    fn edge(value: i32, origin: i32, frame: u32, native: u32, ceil: bool) -> i32 {
        let n = (value as i128 - origin as i128) * frame as i128;
        let d = native as i128;
        let q = if ceil {
            -((-n).div_euclid(d))
        } else {
            n.div_euclid(d)
        };
        q.clamp(i32::MIN as i128, i32::MAX as i128) as i32
    }
    let x0 = edge(region.x, mon_origin.0, frame_size.0, native_size.0, false)
        .clamp(0, frame_size.0.min(i32::MAX as u32) as i32);
    let x1 = edge(
        region.x.saturating_add(region.w),
        mon_origin.0,
        frame_size.0,
        native_size.0,
        true,
    )
    .clamp(0, frame_size.0.min(i32::MAX as u32) as i32);
    let y0 = edge(region.y, mon_origin.1, frame_size.1, native_size.1, false)
        .clamp(0, frame_size.1.min(i32::MAX as u32) as i32);
    let y1 = edge(
        region.y.saturating_add(region.h),
        mon_origin.1,
        frame_size.1,
        native_size.1,
        true,
    )
    .clamp(0, frame_size.1.min(i32::MAX as u32) as i32);
    (x1 > x0 && y1 > y0).then_some(Rect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_rect_for_border_run(
    bgra: &[u8],
    frame_w: u32,
    frame_h: u32,
    mon_origin: (i32, i32),
    native_w: u32,
    native_h: u32,
    region: Rect,
    rgb: [u8; 3],
) -> (u32, u32, u32) {
    let pixels = (frame_w as usize)
        .checked_mul(frame_h as usize)
        .and_then(|n| n.checked_mul(4));
    if pixels.is_none_or(|n| bgra.len() < n) {
        return (0, 0, 0);
    }
    let Some(mapped) =
        capture_rect_for_desktop(region, mon_origin, (native_w, native_h), (frame_w, frame_h))
    else {
        return (0, 0, 0);
    };
    let (x0, x1) = (mapped.x, mapped.x + mapped.w);
    let (y0, y1) = (mapped.y, mapped.y + mapped.h);
    let horizontal = (x1 - x0) >= (y1 - y0);
    let mut best_run = 0u32;
    let mut matched = 0u32;
    let total_axis: u32;

    if horizontal {
        total_axis = (x1 - x0) as u32;
        let mut cur_run = 0u32;
        for x in x0..x1 {
            let mut hit_col = false;
            for y in y0..y1 {
                let idx = ((y as usize) * (frame_w as usize) + (x as usize)) * 4;
                if color_matches_bgra(bgra, idx, rgb, 12) {
                    hit_col = true;
                    break;
                }
            }
            if hit_col {
                matched += 1;
                cur_run += 1;
                best_run = best_run.max(cur_run);
            } else {
                cur_run = 0;
            }
        }
    } else {
        total_axis = (y1 - y0) as u32;
        let mut cur_run = 0u32;
        for y in y0..y1 {
            let mut hit_row = false;
            for x in x0..x1 {
                let idx = ((y as usize) * (frame_w as usize) + (x as usize)) * 4;
                if color_matches_bgra(bgra, idx, rgb, 12) {
                    hit_row = true;
                    break;
                }
            }
            if hit_row {
                matched += 1;
                cur_run += 1;
                best_run = best_run.max(cur_run);
            } else {
                cur_run = 0;
            }
        }
    }
    (best_run, matched, total_axis)
}

/// Deep/Full effort: pixel-level check on captured BGRA frames strictly along border continuations.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_pixels(
    snap: &SceneSnapshot,
    monitor_index: i64,
    mon_origin: (i32, i32),
    bgra: &[u8],
    frame_w: u32,
    frame_h: u32,
    native_w: u32,
    native_h: u32,
) -> Vec<FlagCandidate> {
    let mut out = Vec::new();
    let Some(required_bytes) = (frame_w as usize)
        .checked_mul(frame_h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return out;
    };
    if bgra.len() < required_bytes {
        return out;
    }
    let scale_ratio = (frame_w as f32 / native_w.max(1) as f32).clamp(0.25, 1.0);
    let min_run = (10.0 * scale_ratio).round().max(4.0) as u32;

    for b in snap
        .borders
        .iter()
        .filter(|b| b.monitor_index == monitor_index)
    {
        let strips = border_edge_strips(b.rect, b.stroke_px.max(3));
        for u in &snap.unmanaged_above {
            if u.hwnd == b.hwnd {
                continue;
            }
            for strip in &strips {
                let Some(ov) = intersect_gt(*strip, u.rect, 0) else {
                    continue;
                };
                let (best_run, matched, total_axis) = scan_rect_for_border_run(
                    bgra, frame_w, frame_h, mon_origin, native_w, native_h, ov, b.rgb,
                );
                if best_run >= min_run && total_axis > 0 && matched * 4 >= total_axis {
                    out.push(FlagCandidate {
                        monitor_index,
                        rule_code: "pixel_border_clip_app",
                        severity: "error",
                        layer: "pixel",
                        window_hwnd: Some(b.hwnd),
                        process_name: u.process_name.clone(),
                        expected_rect: Some(u.rect),
                        actual_rect: Some(ov),
                        detail: format!(
                            "border pixels RGB({},{},{}) detected inside unmanaged hwnd {} ({}) along stroke ({best_run}px contiguous, {matched}/{total_axis}px axis coverage; desktop={},{},{},{} capture={} frame={}x{} native={}x{} origin={},{}; scaled frames use floor/ceil pixel coverage)",
                            b.rgb[0],
                            b.rgb[1],
                            b.rgb[2],
                            u.hwnd,
                            u.process_name.as_deref().unwrap_or("?"),
                            ov.x, ov.y, ov.w, ov.h,
                            capture_rect_for_desktop(ov, mon_origin, (native_w, native_h), (frame_w, frame_h)).map_or("empty".to_string(), |r| format!("{},{},{},{}", r.x, r.y, r.w, r.h)),
                            frame_w, frame_h, native_w, native_h, mon_origin.0, mon_origin.1,
                        ),
                    });
                    break;
                }
            }
        }
    }

    if let Some(mon) = snap.monitors.iter().find(|m| m.index == monitor_index) {
        for b in snap
            .borders
            .iter()
            .filter(|b| b.monitor_index == monitor_index)
        {
            for tb in &mon.taskbar_rects {
                let proj = Rect {
                    x: b.rect.x,
                    y: tb.y,
                    w: b.rect.w,
                    h: tb.h,
                };
                let Some(ov) = intersect_gt(proj, *tb, 0) else {
                    continue;
                };
                let edge_band = if tb.w >= tb.h {
                    Rect {
                        x: ov.x,
                        y: ov.y,
                        w: ov.w,
                        h: ov.h.min(6),
                    }
                } else {
                    Rect {
                        x: ov.x,
                        y: ov.y,
                        w: ov.w.min(6),
                        h: ov.h,
                    }
                };
                let (best_run, matched, total_axis) = scan_rect_for_border_run(
                    bgra, frame_w, frame_h, mon_origin, native_w, native_h, edge_band, b.rgb,
                );
                if best_run >= min_run && total_axis > 0 && matched * 4 >= total_axis {
                    out.push(FlagCandidate {
                        monitor_index,
                        rule_code: "pixel_border_on_taskbar",
                        severity: "error",
                        layer: "pixel",
                        window_hwnd: Some(b.hwnd),
                        process_name: snap
                            .tiles
                            .iter()
                            .find(|t| t.hwnd == b.hwnd)
                            .and_then(|t| t.process_name.clone()),
                        expected_rect: Some(mon.work),
                        actual_rect: Some(edge_band),
                        detail: format!(
                            "border pixels RGB({},{},{}) detected on taskbar for hwnd {} ({best_run}px contiguous, {matched}/{total_axis}px axis coverage; desktop={},{},{},{} capture={} frame={}x{} native={}x{} origin={},{}; scaled frames use floor/ceil pixel coverage)",
                            b.rgb[0], b.rgb[1], b.rgb[2], b.hwnd,
                            edge_band.x, edge_band.y, edge_band.w, edge_band.h,
                            capture_rect_for_desktop(edge_band, mon_origin, (native_w, native_h), (frame_w, frame_h)).map_or("empty".to_string(), |r| format!("{},{},{},{}", r.x, r.y, r.w, r.h)),
                            frame_w, frame_h, native_w, native_h, mon_origin.0, mon_origin.1
                        ),
                    });
                    break;
                }
            }
        }
    }

    out
}

/// Evaluate all enabled daemon-side rules for `snap` and emit deduplicated findings into `planor.db`.
pub fn evaluate_and_emit_daemon(snap: &SceneSnapshot, diag: &DiagnosticsConfig) {
    set_diag(diag);
    let level = diag.eff_flagger_level();
    if level == FlaggerLevel::Off {
        return;
    }
    let mut findings = evaluate_light(snap);
    if level >= FlaggerLevel::Standard {
        findings.extend(evaluate_standard(snap));
    }
    emit_candidates(findings, snap.qpc_us, snap.seq, diag);
}

/// Emit findings with cooldown and optional auto-incident evidence pinning.
pub fn emit_candidates(
    findings: Vec<FlagCandidate>,
    qpc_us: i64,
    seq: i64,
    diag: &DiagnosticsConfig,
) {
    if findings.is_empty() {
        return;
    }
    let level = diag.eff_flagger_level();
    if level == FlaggerLevel::Off {
        return;
    }
    let now = Instant::now();
    let cooldown = Duration::from_millis(1500);
    let pin_enabled = diag.eff_flagger_pin();

    for f in findings {
        let key = (f.rule_code.to_string(), f.window_hwnd);
        {
            let mut map = emit_cooldown_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = map.get(&key)
                && now.duration_since(*prev) < cooldown
            {
                continue;
            }
            map.insert(key, now);
            if map.len() > 512 {
                map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
            }
        }

        TOTAL_FLAGS.fetch_add(1, Ordering::Relaxed);
        crate::db::emit(DbEvent::Mark {
            qpc_us,
            name: "FLAG",
            cat: "flagger",
            tid: crate::perf::current_tid(),
            detail: format!("[{}/{}] {}", f.severity, f.rule_code, f.detail),
        });

        let mut should_pin = false;
        if pin_enabled && f.severity == "error" {
            let mut last_pin = pin_cooldown_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last_pin.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30)) {
                *last_pin = Some(now);
                should_pin = true;
            }
        }

        let row = FindingRow {
            monitor_index: f.monitor_index,
            seq,
            qpc_us,
            rule_code: f.rule_code.to_string(),
            severity: f.severity.to_string(),
            layer: f.layer.to_string(),
            effort_level: level.as_str().to_string(),
            window_hwnd: f.window_hwnd,
            process_name: f.process_name.clone(),
            expected_rect_json: f.expected_rect.map(rect_json),
            actual_rect_json: f.actual_rect.map(rect_json),
            detail: f.detail.clone(),
            incident_id: None,
        };

        if should_pin {
            let slug = format!("flag-{}", f.rule_code);
            let _ = std::thread::Builder::new()
                .name("flag-pin".into())
                .spawn(move || {
                    let incident_id = crate::db::record_incident(IncidentRequest {
                        kind: "flag".into(),
                        slug,
                        trigger_qpc_us: qpc_us,
                        note_text: Some(row.detail.clone()),
                        state_json: None,
                        perf_json: None,
                        screenshot_png: None,
                        screenshot_w: None,
                        screenshot_h: None,
                        thread_name: Some("flagger".into()),
                        stall_ms: None,
                        stall_span: Some(row.rule_code.clone()),
                    })
                    .ok();
                    let mut pinned_row = row;
                    pinned_row.incident_id = incident_id;
                    crate::db::emit(DbEvent::Finding(pinned_row));
                });
        } else {
            crate::db::emit(DbEvent::Finding(row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon0() -> MonitorSnap {
        let bounds = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        MonitorSnap {
            index: 0,
            name: "mon0".into(),
            bounds,
            work,
            taskbar_rects: taskbar_rects_for_monitor(bounds, work),
        }
    }

    fn base_tile(hwnd: isize, r: Rect) -> TileSnap {
        TileSnap {
            hwnd,
            monitor_index: 0,
            monitor_name: "mon0".into(),
            expected: r,
            actual_os: Some(r),
            parked: false,
            hidden: false,
            fullscreen: false,
            focused: false,
            stacked_inactive: false,
            process_name: Some("app.exe".into()),
            rule_action: Some("tile".into()),
            is_elevated: Some(false),
            is_cloaked: false,
            is_minimized: false,
            is_alive: true,
            is_on_current_desktop: true,
        }
    }

    #[test]
    fn light_catches_overlap_bleed_taskbar_and_rule_mismatch() {
        let m = mon0();
        let mut t1 = base_tile(
            1,
            Rect {
                x: 0,
                y: 0,
                w: 1000,
                h: 1140,
            },
        );
        t1.rule_action = Some("ignore".into());
        let t2 = base_tile(
            2,
            Rect {
                x: 900,
                y: 0,
                w: 1050,
                h: 1160,
            },
        );
        let snap = SceneSnapshot {
            qpc_us: 100,
            seq: 1,
            settled: true,
            monitors: vec![m],
            tiles: vec![t1, t2],
            borders: vec![BorderSnap {
                hwnd: 2,
                monitor_index: 0,
                rect: Rect {
                    x: 900,
                    y: 0,
                    w: 1000,
                    h: 1150,
                },
                stroke_px: 3,
                rgb: [0x3B, 0x82, 0xF6],
            }],
            holes: vec![],
            unmanaged_above: vec![],
        };
        let codes: Vec<&str> = evaluate_light(&snap).iter().map(|f| f.rule_code).collect();
        assert!(codes.contains(&"tile_overlap"), "got {codes:?}");
        assert!(codes.contains(&"work_area_bleed"), "got {codes:?}");
        assert!(codes.contains(&"border_on_taskbar"), "got {codes:?}");
        assert!(codes.contains(&"window_rule_mismatch"), "got {codes:?}");
    }

    #[test]
    fn standard_catches_border_clip_through_unmanaged_unless_carved_by_hole() {
        let m = mon0();
        let t = base_tile(
            10,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1140,
            },
        );
        let popup = Rect {
            x: 800,
            y: 200,
            w: 400,
            h: 300,
        };
        let mut snap = SceneSnapshot {
            qpc_us: 200,
            seq: 2,
            settled: true,
            monitors: vec![m],
            tiles: vec![t],
            borders: vec![BorderSnap {
                hwnd: 10,
                monitor_index: 0,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1140,
                },
                stroke_px: 3,
                rgb: [0x3B, 0x82, 0xF6],
            }],
            holes: vec![],
            unmanaged_above: vec![UnmanagedSnap {
                hwnd: 99,
                rect: popup,
                process_name: Some("popup.exe".into()),
            }],
        };
        let f1 = evaluate_standard(&snap);
        assert!(
            f1.iter().any(|f| f.rule_code == "border_clip_unmanaged"),
            "expected border_clip_unmanaged without hole, got {f1:?}"
        );

        snap.holes.push(popup);
        let f2 = evaluate_standard(&snap);
        assert!(
            !f2.iter().any(|f| f.rule_code == "border_clip_unmanaged"),
            "carved hole should prevent border_clip_unmanaged, got {f2:?}"
        );
    }

    #[test]
    fn standard_catches_rect_drift_and_ghost_border() {
        let m = mon0();
        let mut t = base_tile(
            20,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1140,
            },
        );
        t.actual_os = Some(Rect {
            x: 100,
            y: 0,
            w: 800,
            h: 1140,
        });
        t.is_elevated = Some(true);
        let mut ghost = base_tile(
            21,
            Rect {
                x: 960,
                y: 0,
                w: 960,
                h: 1140,
            },
        );
        ghost.is_cloaked = true;
        let snap = SceneSnapshot {
            qpc_us: 300,
            seq: 3,
            settled: true,
            monitors: vec![m],
            tiles: vec![t, ghost],
            borders: vec![BorderSnap {
                hwnd: 21,
                monitor_index: 0,
                rect: Rect {
                    x: 960,
                    y: 0,
                    w: 960,
                    h: 1140,
                },
                stroke_px: 3,
                rgb: [0x3B, 0x82, 0xF6],
            }],
            holes: vec![],
            unmanaged_above: vec![],
        };
        let flags = evaluate_standard(&snap);
        assert!(
            flags
                .iter()
                .any(|f| f.rule_code == "rect_drift" && f.detail.contains("UIPI"))
        );
        assert!(flags.iter().any(|f| f.rule_code == "ghost_border"));
    }

    #[test]
    fn pixel_flagger_detects_border_bleed_on_stroke_without_false_positive_elsewhere() {
        let w = 200u32;
        let h = 120u32;
        let mut bgra = vec![30u8; (w * h * 4) as usize];
        let rgb = [0x3Bu8, 0x82, 0xF6];
        let m = MonitorSnap {
            index: 0,
            name: "mon0".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                w: w as i32,
                h: h as i32,
            },
            work: Rect {
                x: 0,
                y: 0,
                w: w as i32,
                h: 100,
            },
            taskbar_rects: vec![Rect {
                x: 0,
                y: 100,
                w: w as i32,
                h: 20,
            }],
        };
        let popup = Rect {
            x: 80,
            y: 20,
            w: 60,
            h: 50,
        };
        let snap = SceneSnapshot {
            qpc_us: 400,
            seq: 4,
            settled: true,
            monitors: vec![m],
            tiles: vec![base_tile(
                30,
                Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            )],
            borders: vec![BorderSnap {
                hwnd: 30,
                monitor_index: 0,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                stroke_px: 3,
                rgb,
            }],
            holes: vec![popup],
            unmanaged_above: vec![UnmanagedSnap {
                hwnd: 77,
                rect: popup,
                process_name: Some("floating.exe".into()),
            }],
        };

        // Sparse exact-color pixels inside the overlap are not proof of border bleed.
        for y in [25, 32, 39, 46, 53] {
            let idx = ((y * w + 98) * 4) as usize;
            bgra[idx] = rgb[2];
            bgra[idx + 1] = rgb[1];
            bgra[idx + 2] = rgb[0];
        }
        let sparse = evaluate_pixels(&snap, 0, (0, 0), &bgra, w, h, w, h);
        assert!(
            sparse
                .iter()
                .all(|f| f.rule_code != "pixel_border_clip_app"),
            "sparse color matches must not prove border bleed: {sparse:?}"
        );

        for y in 30..60 {
            for x in 82..90 {
                let idx = ((y * w + x) * 4) as usize;
                bgra[idx] = rgb[2];
                bgra[idx + 1] = rgb[1];
                bgra[idx + 2] = rgb[0];
            }
        }
        let clean = evaluate_pixels(&snap, 0, (0, 0), &bgra, w, h, w, h);
        assert!(
            clean.is_empty(),
            "unrelated blue UI must not trigger flag: {clean:?}"
        );

        for y in 25..55 {
            let idx = ((y * w + 98) * 4) as usize;
            bgra[idx] = rgb[2];
            bgra[idx + 1] = rgb[1];
            bgra[idx + 2] = rgb[0];
        }
        for x in 20..60 {
            let idx = ((101 * w + x) * 4) as usize;
            bgra[idx] = rgb[2];
            bgra[idx + 1] = rgb[1];
            bgra[idx + 2] = rgb[0];
        }
        let flagged = evaluate_pixels(&snap, 0, (0, 0), &bgra, w, h, w, h);
        let app_bleed = flagged
            .iter()
            .find(|f| f.rule_code == "pixel_border_clip_app")
            .expect("expected pixel_border_clip_app");
        assert!(
            app_bleed.detail.contains("capture=97,20,3,50")
                && app_bleed
                    .detail
                    .contains("frame=200x120 native=200x120 origin=0,0"),
            "finding must preserve mapped pixel evidence: {app_bleed:?}"
        );
        assert!(
            flagged
                .iter()
                .any(|f| f.rule_code == "pixel_border_on_taskbar"),
            "expected pixel_border_on_taskbar, got {flagged:?}"
        );
    }

    #[test]
    fn capture_mapping_handles_scaled_negative_origins_and_partial_clipping() {
        let mapped = capture_rect_for_desktop(
            Rect {
                x: -99,
                y: -49,
                w: 2,
                h: 2,
            },
            (-100, -50),
            (100, 100),
            (50, 50),
        )
        .unwrap();
        assert_eq!(
            mapped,
            Rect {
                x: 0,
                y: 0,
                w: 2,
                h: 2
            }
        );

        let clipped = capture_rect_for_desktop(
            Rect {
                x: -103,
                y: -51,
                w: 5,
                h: 2,
            },
            (-100, -50),
            (100, 100),
            (50, 50),
        )
        .unwrap();
        assert_eq!(
            clipped,
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1
            }
        );
        assert_eq!(
            capture_rect_for_desktop(
                Rect {
                    x: 10,
                    y: 10,
                    w: 4,
                    h: 4
                },
                (-100, -50),
                (100, 100),
                (50, 50),
            ),
            None,
            "fully out-of-frame regions must be rejected"
        );
    }

    #[test]
    fn edge_park_stuck_on_settle_flags_visible_tile_stuck_under_taskbar() {
        let mut snap = SceneSnapshot {
            qpc_us: 1,
            seq: 6,
            settled: true,
            monitors: vec![MonitorSnap {
                index: 0,
                name: "M0".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1200,
                },
                work: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                taskbar_rects: vec![Rect {
                    x: 0,
                    y: 1140,
                    w: 1920,
                    h: 60,
                }],
            }],
            tiles: vec![TileSnap {
                hwnd: 132456,
                monitor_index: 0,
                monitor_name: "M0".into(),
                expected: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                actual_os: Some(Rect {
                    x: 0,
                    y: 1199,
                    w: 1920,
                    h: 1140,
                }),
                parked: false,
                hidden: false,
                fullscreen: false,
                focused: true,
                stacked_inactive: false,
                process_name: Some("paseo.exe".into()),
                rule_action: Some("tile".into()),
                is_elevated: Some(false),
                is_cloaked: false,
                is_minimized: false,
                is_alive: true,
                is_on_current_desktop: true,
            }],
            borders: Vec::new(),
            holes: Vec::new(),
            unmanaged_above: Vec::new(),
        };
        let flags = evaluate_standard(&snap);
        assert!(
            flags
                .iter()
                .any(|f| f.rule_code == "edge_park_stuck_on_settle"),
            "must flag settled visible window stuck at edge-park y=1199, got: {flags:?}"
        );

        snap.tiles[0].actual_os = Some(snap.tiles[0].expected);
        let flags_clean = evaluate_standard(&snap);
        assert!(
            !flags_clean
                .iter()
                .any(|f| f.rule_code == "edge_park_stuck_on_settle")
        );
    }

    #[test]
    fn check_proxy_aspect_flags_stretch_and_wide_smear_but_allows_one_to_one() {
        assert_eq!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 957,
                    h: 1140
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 957,
                    h: 1140
                },
            ),
            None
        );
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 957,
                    h: 1140
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140
                },
            )
            .is_some()
        );
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 953,
                    y: 0,
                    w: 1,
                    h: 1140
                },
                Rect {
                    x: 957,
                    y: 0,
                    w: 481,
                    h: 1140
                },
            )
            .is_some()
        );
    }

    #[test]
    fn check_proxy_aspect_catches_uniform_upscale_downscale_and_vertical_smear() {
        // Exact 1:1 and tiny <=2% rounding are allowed.
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 8,
                    y: 0,
                    w: 960,
                    h: 1140
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1140
                },
            )
            .is_none()
        );
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1140
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 964,
                    h: 1144
                },
            )
            .is_none()
        );
        // Uniform 2x blurry upscale (same aspect ratio, but 2x stretched!) must be caught.
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 480,
                    h: 285
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 570
                },
            )
            .is_some()
        );
        // Uniform 0.5x squash must be caught.
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 570
                },
            )
            .is_some()
        );
        // Vertical 1 px bottom edge smear across 400 px must be caught.
        assert!(
            check_proxy_aspect(
                Rect {
                    x: 0,
                    y: 1139,
                    w: 960,
                    h: 1
                },
                Rect {
                    x: 0,
                    y: 740,
                    w: 960,
                    h: 400
                },
            )
            .is_some()
        );
    }

    #[test]
    fn multi_monitor_border_bleed_and_taskbar_overlap_flagged() {
        let left_bounds = Rect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let left_work = Rect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1032,
        };
        let right_bounds = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let right_work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1032,
        };
        let snap = SceneSnapshot {
            qpc_us: 1,
            seq: 1,
            settled: true,
            monitors: vec![
                MonitorSnap {
                    index: 0,
                    name: "MON_L".into(),
                    bounds: left_bounds,
                    work: left_work,
                    taskbar_rects: taskbar_rects_for_monitor(left_bounds, left_work),
                },
                MonitorSnap {
                    index: 1,
                    name: "MON_R".into(),
                    bounds: right_bounds,
                    work: right_work,
                    taskbar_rects: taskbar_rects_for_monitor(right_bounds, right_work),
                },
            ],
            tiles: vec![TileSnap {
                monitor_index: 1,
                monitor_name: "MON_R".into(),
                ..base_tile(
                    501,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 960,
                        h: 1032,
                    },
                )
            }],
            borders: vec![BorderSnap {
                hwnd: 501,
                monitor_index: 1,
                // Bleeds 4 px left into MON_L and 6 px down into MON_R taskbar.
                rect: Rect {
                    x: -4,
                    y: 0,
                    w: 968,
                    h: 1038,
                },
                stroke_px: 3,
                rgb: [0x4c, 0x8d, 0xf6],
            }],
            holes: vec![],
            unmanaged_above: vec![],
        };
        let flags = evaluate_light(&snap);
        assert!(
            flags
                .iter()
                .any(|f| f.rule_code == "border_bleed_other_monitor")
        );
        assert!(flags.iter().any(|f| f.rule_code == "border_on_taskbar"));
    }

    #[test]
    fn edge_park_detection_covers_all_four_edges_and_negative_monitor() {
        let neg = Rect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        // Bottom, top, right, left 1 px edge-park strips.
        assert!(is_edge_parked_on_monitor(
            Rect {
                x: -1920,
                y: 1079,
                w: 960,
                h: 1032
            },
            neg
        ));
        assert!(is_edge_parked_on_monitor(
            Rect {
                x: -1920,
                y: -1031,
                w: 960,
                h: 1032
            },
            neg
        ));
        assert!(is_edge_parked_on_monitor(
            Rect {
                x: -1,
                y: 0,
                w: 960,
                h: 1032
            },
            neg
        ));
        assert!(is_edge_parked_on_monitor(
            Rect {
                x: -2879,
                y: 0,
                w: 960,
                h: 1032
            },
            neg
        ));
        // Normal visible tiled window inside negative monitor is NOT edge-parked.
        assert!(!is_edge_parked_on_monitor(
            Rect {
                x: -1920,
                y: 0,
                w: 960,
                h: 1032
            },
            neg
        ));
    }
}
