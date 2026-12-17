//! Unified SQLite persistence (`planor.db`): settings, window rules, crash recovery, OS backup,
//! sessions, traces, profiler spans, marks, OS/GPU counters, frame telemetry, overlay render
//! frames, embedded DXGI video frames, Win+W notes & 2-minute continuous-trace incidents,
//! recorded gestures, verification findings, and online export/import.
//!
//! Architecture:
//! - WAL mode (`journal_mode=WAL`, `synchronous=NORMAL`, `auto_vacuum=INCREMENTAL`).
//! - Hot paths (daemon, render, input, embedded video recorder) push typed `DbEvent`s onto a
//!   bounded lock-free `ArrayQueue` (never blocking window placement or DWM compositing).
//! - One dedicated `db-writer` thread batches inserts into transactions every ~50 ms, pins
//!   `[T - pre_window_sec, T + post_window_sec]` around Win+W notes and watchdog stalls,
//!   prunes expired unpinned rows, and executes safe online `Export` / `Import` swaps.

use crate::{Result, valid_value};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use crossbeam_queue::ArrayQueue;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const SCHEMA_SQL: &str = include_str!("../docs/DB_SCHEMA.sql");
pub const SCHEMA_VERSION: i64 = 4;
/// Minimal idempotent DDL for the persisted hiding-region ownership table (matches
/// `docs/DB_SCHEMA.sql`); used by the v3 -> v4 migration and by worker-thread writes.
pub(crate) const REGION_OWNERSHIP_DDL: &str = "
CREATE TABLE IF NOT EXISTS region_ownership (
    hwnd             INTEGER PRIMARY KEY,
    pid              INTEGER NOT NULL,
    process_created  INTEGER NOT NULL DEFAULT 0,
    rects_json       TEXT NOT NULL,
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
CREATE INDEX IF NOT EXISTS idx_region_ownership_state ON region_ownership(state);";
/// Crate version embedded at compile time; stored on every Win+W note and incident.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Short git commit embedded by `build.rs` (`<hash>`, `<hash>-dirty`, or `unknown` without git).
pub const BUILD_COMMIT: &str = env!("PLANOR_BUILD_COMMIT");

/// Path of the running executable, stored on notes and incidents to tell installed and dev builds apart.
pub fn current_exe_path() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
}
const EVENT_QUEUE_CAP: usize = 65_536;
const BATCH_INTERVAL_MS: u64 = 50;
const PRUNE_INTERVAL_SECS: u64 = 5;
/// Default budget of the rolling diagnostic evidence in `planor.db`: 2 GB.
pub const DEFAULT_MAX_DB_MB: u64 = 2048;
/// Rolling-log retention floor: pruning (by age or by the size budget) never deletes unpinned rows newer than this
/// (10 minutes), and never deletes pinned evidence (Win+W notes, stall and flag incidents) at all.
pub const MIN_RETAIN_SECS: u64 = 600;

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Resolve the active `planor.db` path:
/// 1. `PLANOR_DB_PATH` environment variable (tests / explicit override)
/// 2. Isolated instance (`PLANOR_INSTANCE` set): `%LOCALAPPDATA%\planor\planor.db`
/// 3. Installed executable (`%LOCALAPPDATA%\Planor\planor.exe`): `%LOCALAPPDATA%\Planor\planor.db`
/// 4. Portable / dev executable: `<exe_dir>\planor.db`
pub fn resolve_db_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("PLANOR_DB_PATH") {
        let pb = PathBuf::from(p);
        if !pb.as_os_str().is_empty() {
            return Ok(pb);
        }
    }
    if !crate::instance().is_empty() {
        return Ok(crate::folder("LOCALAPPDATA")?.join("planor.db"));
    }
    if crate::install::running_is_installed() {
        let dir = crate::install::install_dir()?;
        fs::create_dir_all(&dir)?;
        return Ok(dir.join("planor.db"));
    }
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or("cannot resolve executable directory for planor.db")?;
    Ok(dir.join("planor.db"))
}

/// Selectable CPU effort tier for the live rule-violation auto-flagger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FlaggerLevel {
    Off,
    Light,
    Standard,
    Deep,
    Full,
}

impl FlaggerLevel {
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "standard" => Self::Standard,
            "deep" => Self::Deep,
            "full" => Self::Full,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Deep => "deep",
            Self::Full => "full",
        }
    }
}

/// Effective diagnostics configuration loaded from the `settings` table (`[diagnostics]`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticsConfig {
    pub enabled: bool,
    pub traces_enabled: bool,
    pub spans_enabled: bool,
    pub render_frames_enabled: bool,
    pub video_recorder_enabled: bool,
    pub watchdog_enabled: bool,
    pub win_w_enabled: bool,
    pub continuous_traces: bool,
    pub pre_window_sec: u64,
    pub post_window_sec: u64,
    pub video_fps: u32,
    pub video_codec: String,
    pub video_scale_percent: u32,
    pub max_db_mb: u64,
    pub auto_flagger_level: String,
    pub auto_flagger_pin_incidents: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            traces_enabled: true,
            spans_enabled: true,
            render_frames_enabled: false,
            video_recorder_enabled: false,
            watchdog_enabled: true,
            win_w_enabled: true,
            continuous_traces: false,
            pre_window_sec: 60,
            post_window_sec: 60,
            video_fps: 15,
            video_codec: "lz4_delta".to_string(),
            video_scale_percent: 50,
            max_db_mb: DEFAULT_MAX_DB_MB,
            auto_flagger_level: "off".to_string(),
            auto_flagger_pin_incidents: false,
        }
    }
}

impl DiagnosticsConfig {
    pub fn from_toml(cfg: &toml::Value) -> Self {
        let d = Self::default();
        let Some(t) = cfg.get("diagnostics").and_then(|v| v.as_table()) else {
            return d;
        };
        let b = |k: &str, def: bool| t.get(k).and_then(|v| v.as_bool()).unwrap_or(def);
        let u = |k: &str, def: u64| {
            t.get(k)
                .and_then(|v| v.as_integer())
                .map(|n| n.max(0) as u64)
                .unwrap_or(def)
        };
        let s = |k: &str, def: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or(def).to_string();
        Self {
            enabled: b("enabled", d.enabled),
            traces_enabled: b("traces_enabled", d.traces_enabled),
            spans_enabled: b("spans_enabled", d.spans_enabled),
            render_frames_enabled: b("render_frames_enabled", d.render_frames_enabled),
            video_recorder_enabled: b("video_recorder_enabled", d.video_recorder_enabled),
            watchdog_enabled: b("watchdog_enabled", d.watchdog_enabled),
            win_w_enabled: b("win_w_enabled", d.win_w_enabled),
            continuous_traces: b("continuous_traces", d.continuous_traces),
            pre_window_sec: u("pre_window_sec", d.pre_window_sec).clamp(5, 600),
            post_window_sec: u("post_window_sec", d.post_window_sec).clamp(0, 600),
            video_fps: (u("video_fps", d.video_fps as u64) as u32).clamp(1, 60),
            video_codec: s("video_codec", &d.video_codec),
            video_scale_percent: (u("video_scale_percent", d.video_scale_percent as u64) as u32)
                .clamp(25, 100),
            max_db_mb: u("max_db_mb", d.max_db_mb).clamp(32, 16_384),
            auto_flagger_level: FlaggerLevel::from_str_lossy(&s(
                "auto_flagger_level",
                &d.auto_flagger_level,
            ))
            .as_str()
            .to_string(),
            auto_flagger_pin_incidents: b(
                "auto_flagger_pin_incidents",
                d.auto_flagger_pin_incidents,
            ),
        }
    }

    pub fn eff_flagger_level(&self) -> FlaggerLevel {
        if !self.enabled {
            return FlaggerLevel::Off;
        }
        FlaggerLevel::from_str_lossy(&self.auto_flagger_level)
    }
    pub fn eff_flagger_pixel(&self) -> bool {
        self.eff_flagger_level() >= FlaggerLevel::Deep
    }
    pub fn eff_flagger_pin(&self) -> bool {
        self.enabled
            && (self.auto_flagger_pin_incidents || self.eff_flagger_level() == FlaggerLevel::Full)
    }

    pub fn eff_traces(&self) -> bool {
        self.enabled && self.traces_enabled
    }
    pub fn eff_spans(&self) -> bool {
        self.enabled && self.spans_enabled
    }
    pub fn eff_render_frames(&self) -> bool {
        self.enabled && self.render_frames_enabled
    }
    pub fn eff_video_recorder(&self) -> bool {
        self.enabled && self.video_recorder_enabled
    }
    pub fn eff_watchdog(&self) -> bool {
        self.enabled && self.watchdog_enabled
    }
    pub fn eff_win_w(&self) -> bool {
        self.enabled && self.win_w_enabled
    }
    pub fn eff_continuous(&self) -> bool {
        self.enabled && self.continuous_traces
    }
}

/// A window matching rule persisted in `window_rules`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbRule {
    pub id: i64,
    pub priority: i64,
    pub process_pattern: Option<String>,
    pub class_pattern: Option<String>,
    pub action: String,
    pub enabled: bool,
}

/// Monitor metadata saved in `video_monitors`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoMonitorRow {
    pub monitor_index: i64,
    pub device_name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub rotation: i32,
    pub refresh_hz: Option<f64>,
    pub dpi: Option<i32>,
    pub is_primary: bool,
}

/// Captured desktop frame sent from the embedded DXGI recorder to the DB writer.
#[derive(Clone, Debug)]
pub struct VideoFrameRow {
    pub monitor_index: i64,
    pub seq: i64,
    pub qpc_us: i64,
    pub present_qpc_us: i64,
    pub accumulated_frames: i64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: &'static str,
    pub codec: &'static str,
    pub is_keyframe: bool,
    pub keyframe_seq: Option<i64>,
    pub dirty_rects_json: Option<String>,
    pub raw_size: i64,
    pub payload: Vec<u8>,
}

/// Trigger payload for a Win+W note or watchdog stall incident.
#[derive(Clone, Debug)]
pub struct IncidentRequest {
    pub kind: String,
    pub slug: String,
    pub note_text: Option<String>,
    pub trigger_qpc_us: i64,
    pub state_json: Option<String>,
    pub perf_json: Option<String>,
    pub screenshot_png: Option<Vec<u8>>,
    pub screenshot_w: Option<u32>,
    pub screenshot_h: Option<u32>,
    pub thread_name: Option<String>,
    pub stall_ms: Option<i64>,
    pub stall_span: Option<String>,
}

/// Lightweight telemetry event pushed onto the lock-free DB writer queue.
#[derive(Clone, Debug)]
pub enum DbEvent {
    Trace {
        qpc_us: i64,
        tid: u32,
        level: &'static str,
        category: &'static str,
        message: String,
    },
    Span {
        qpc_us: i64,
        dur_us: u64,
        name: &'static str,
        cat: &'static str,
        tid: u32,
        arg: u64,
        render_frame_id: u64,
    },
    Mark {
        qpc_us: i64,
        name: &'static str,
        cat: &'static str,
        tid: u32,
        detail: String,
    },
    Counters {
        qpc_us: i64,
        cpu_pct: Option<f64>,
        ram_bytes: Option<i64>,
        gdi_objs: Option<i64>,
        user_objs: Option<i64>,
        handles: Option<i64>,
        gpu_draw_us: Option<f64>,
        gpu_engine_pct: Option<f64>,
        vram_bytes: Option<i64>,
        dwm_fps: Option<f64>,
        refresh_hz: Option<f64>,
        sample_json: String,
    },
    FrameTelemetry {
        qpc_us: i64,
        input_to_present_us: Option<u64>,
        render_us: u64,
        interval_us: u64,
        placement_us: u64,
        thumbnail_us: u64,
        retries: u32,
    },
    RenderFrame(crate::obs::FrameRecord),
    VideoMonitor(VideoMonitorRow),
    VideoFrame(VideoFrameRow),
    WindowSeen(WindowSeenRow),
    Exception(ExceptionRow),
    Screen(ScreenRow),
    Finding(FindingRow),
}

/// Screen / monitor topology persisted to `screens` on startup and every display change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenRow {
    pub monitor_index: i64,
    pub qpc_us: i64,
    pub device_name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub work_x: i32,
    pub work_y: i32,
    pub work_w: i32,
    pub work_h: i32,
    pub dpi: u32,
    pub scale_pct: u32,
    pub refresh_hz: Option<f64>,
    pub orientation: &'static str,
    pub is_primary: bool,
    pub taskbar_edge: &'static str,
    pub taskbar_px: i32,
    pub park_edge: String,
}

/// Query per-monitor DPI and refresh Hz, resolving the GDI device name (`\\.\DISPLAYn`) via
/// `GetMonitorInfoW` so PnP monitor paths (`\\?\DISPLAY#...`) also report accurate refresh rates.
pub fn query_screen_metrics(
    device_name: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> (u32, Option<f64>) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
        MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromRect,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        let hmon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        let dpi = if !hmon.is_null()
            && GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0
            && dx > 0
        {
            dx
        } else {
            96
        };
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        let mut hz = None;
        if !hmon.is_null() {
            let mut info: MONITORINFOEXW = std::mem::zeroed();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, &mut info.monitorInfo) != 0
                && EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
                && dm.dmDisplayFrequency > 1
            {
                hz = Some(dm.dmDisplayFrequency as f64);
            }
        }
        if hz.is_none() && !device_name.is_empty() {
            let dev_w = crate::wide(device_name);
            if EnumDisplaySettingsW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
                && dm.dmDisplayFrequency > 1
            {
                hz = Some(dm.dmDisplayFrequency as f64);
            }
        }
        (dpi, hz)
    }
}

/// Observed window & app metadata persisted to `windows_seen` (exe path, admin/UIPI, min/max).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowSeenRow {
    pub hwnd: isize,
    pub pid: u32,
    pub process_name: String,
    pub exe_path: String,
    pub window_class: String,
    pub title: String,
    pub is_elevated: Option<bool>,
    pub is_cloaked: bool,
    pub dpi: Option<u32>,
    pub style: Option<u32>,
    pub ex_style: Option<u32>,
    pub min_w: Option<i32>,
    pub min_h: Option<i32>,
    pub max_w: Option<i32>,
    pub max_h: Option<i32>,
    pub rule_action: Option<String>,
    pub qpc_us: i64,
}

/// Auto-flagger / verifier rule-violation finding stored in `verification_findings`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FindingRow {
    pub monitor_index: i64,
    pub seq: i64,
    pub qpc_us: i64,
    pub rule_code: String,
    pub severity: String,
    pub layer: String,
    pub effort_level: String,
    pub window_hwnd: Option<isize>,
    pub process_name: Option<String>,
    pub expected_rect_json: Option<String>,
    pub actual_rect_json: Option<String>,
    pub detail: String,
    pub incident_id: Option<i64>,
}

/// Panic, Win32/D3D/DXGI error, or UIPI elevation denial saved to `exceptions`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExceptionRow {
    pub qpc_us: i64,
    pub created_at_ms: i64,
    pub kind: String,
    pub thread_name: String,
    pub location: String,
    pub error_code: Option<i64>,
    pub hwnd: Option<isize>,
    pub exe_path: Option<String>,
    pub message: String,
    pub backtrace: String,
}

/// Query whether a Windows process (or current process if `pid == 0`) is running elevated (Admin).
pub fn is_process_elevated(pid: u32) -> Option<bool> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    unsafe {
        let (proc_h, close_proc) = if pid == 0 {
            (GetCurrentProcess(), false)
        } else {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            (h, true)
        };
        let mut token = std::ptr::null_mut();
        let ok = OpenProcessToken(proc_h, TOKEN_QUERY, &mut token) != 0;
        let mut elevated = None;
        if ok && !token.is_null() {
            let mut info = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut ret_len = 0u32;
            if GetTokenInformation(
                token,
                TokenElevation,
                (&mut info as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            ) != 0
            {
                elevated = Some(info.TokenIsElevated != 0);
            }
            CloseHandle(token);
        }
        if close_proc {
            CloseHandle(proc_h);
        }
        elevated
    }
}

/// Full executable path + admin elevation status for a given process ID.
pub fn query_process_debug_info(pid: u32) -> (String, Option<bool>) {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    };
    let exe_path = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            String::new()
        } else {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            if ok {
                String::from_utf16_lossy(&buf[..len as usize])
            } else {
                String::new()
            }
        }
    };
    (exe_path, is_process_elevated(pid))
}

fn os_build_string() -> String {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    unsafe {
        let mut key = std::ptr::null_mut();
        let sub = crate::wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        ) != 0
        {
            return String::new();
        }
        let read_sz = |name: &str| -> String {
            let wname = crate::wide(name);
            let (mut ty, mut len) = (0u32, 0u32);
            if RegQueryValueExW(
                key,
                wname.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            ) != 0
                || ty != REG_SZ
                || len < 2
            {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize / 2) + 1];
            let mut sz = (buf.len() * 2) as u32;
            if RegQueryValueExW(
                key,
                wname.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr().cast(),
                &mut sz,
            ) != 0
            {
                return String::new();
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        };
        let product = read_sz("ProductName");
        let display = read_sz("DisplayVersion");
        let build = read_sz("CurrentBuildNumber");
        RegCloseKey(key);
        format!("{product} {display} (build {build})")
            .trim()
            .to_string()
    }
}

fn setting_bounds(key: &str, v: &toml::Value) -> (Option<String>, Option<String>) {
    match v {
        toml::Value::Integer(_) => {
            let min = match key {
                "video_fps" => 1,
                "video_scale_percent" => 25,
                "pre_window_sec" => 5,
                "max_db_mb" => 32,
                "hold_preview_ms" => 0,
                _ => 0,
            };
            (Some(min.to_string()), Some(crate::int_max(key).to_string()))
        }
        toml::Value::Float(_) => {
            let min = if key == "drag_opacity" {
                Some("0.2".to_string())
            } else {
                Some("0.01".to_string())
            };
            let max = if key == "default_tile_share" || key == "drag_opacity" {
                Some("1.0".to_string())
            } else {
                None
            };
            (min, max)
        }
        _ => (None, None),
    }
}

/// Install a panic hook that persists panics + backtraces directly into SQLite `exceptions`.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "panic".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        let thread_name = thread::current().name().unwrap_or("unnamed").to_string();
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let row = ExceptionRow {
            qpc_us: crate::perf::qpc_us(),
            created_at_ms: now_unix_ms(),
            kind: "panic".to_string(),
            thread_name,
            location,
            error_code: None,
            hwnd: None,
            exe_path: std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string()),
            message: msg,
            backtrace: bt,
        };
        // Write directly so a panic on any thread persists even if the writer thread dies.
        if let Ok(path) = resolve_db_path()
            && let Ok(conn) = Connection::open(&path)
        {
            let _ = insert_exception_row(&conn, current_session_id(), &row);
        }
        prev(info);
    }));
}

const EXCEPTION_INSERT_SQL: &str = "INSERT INTO exceptions
     (session_id, qpc_us, created_at_ms, kind, thread_name, location, error_code, hwnd, exe_path, message, backtrace, pinned)
     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1)";

/// Insert one `exceptions` row for `session_id`. Shared by the panic hook, the offline path of
/// `record_exception`, and the live `db-writer` batch.
fn insert_exception_row(
    conn: &Connection,
    session_id: Option<i64>,
    row: &ExceptionRow,
) -> rusqlite::Result<usize> {
    conn.execute(
        EXCEPTION_INSERT_SQL,
        params![
            session_id,
            row.qpc_us,
            row.created_at_ms,
            &row.kind,
            &row.thread_name,
            &row.location,
            row.error_code,
            row.hwnd.map(|h| h as i64),
            row.exe_path.as_deref(),
            &row.message,
            &row.backtrace
        ],
    )
}

/// Record a panic, Win32/D3D error, or UIPI denial into `exceptions` (live writer when running, else a direct
/// write). Panics go straight to SQLite from `install_panic_hook`; runtime error sites use `record_error`, which
/// adds rate limiting.
pub fn record_exception(row: ExceptionRow) {
    #[cfg(test)]
    if let Some(path) = test_exception_db() {
        record_exception_at(&path, &row);
        return;
    }
    if WRITER_ACTIVE.load(Ordering::Relaxed) {
        emit(DbEvent::Exception(row));
        return;
    }
    if let Ok(path) = resolve_db_path() {
        record_exception_at(&path, &row);
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only: where `record_exception` writes for this thread instead of the resolved DB path.
    static TEST_EXCEPTION_DB: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_exception_db() -> Option<PathBuf> {
    TEST_EXCEPTION_DB.with(|c| c.borrow().clone())
}

/// Test-only: route this thread's `record_error` / `record_exception` rows into `path` (None restores the normal
/// path). Used by the simulation harness so a placement test can assert the rows it wrote.
#[cfg(test)]
pub fn set_test_exception_db(path: Option<PathBuf>) {
    TEST_EXCEPTION_DB.with(|c| *c.borrow_mut() = path);
}

/// Offline path of `record_exception`: open `path` and insert one row. Offline rows carry no session id: while the
/// live writer runs, `record_exception` queues the row to it instead, and a stale process-global session id must
/// never be attached to a row in another database.
fn record_exception_at(path: &Path, row: &ExceptionRow) {
    if let Ok(conn) = open_or_create(path) {
        let _ = insert_exception_row(&conn, None, row);
    }
}

/// How often the same non-panic error may be stored again (same kind, location, hwnd, error code and message).
/// Five minutes: an elevated window that refuses every raise is retried on each settle and must not flood `exceptions`.
pub const EXCEPTION_REPEAT_WINDOW: Duration = Duration::from_secs(300);

/// Identity of one non-panic error for rate limiting: kind, location, hwnd, error code and message.
type ExceptionKey = (String, String, Option<isize>, Option<i64>, String);

/// Rate limiter for non-panic `exceptions` rows: the same error is stored at most once per repeat window, so a
/// placement retried every frame or a window that refuses every move cannot flood the table.
struct ExceptionGate {
    last: HashMap<ExceptionKey, Instant>,
}

impl ExceptionGate {
    /// Record `at` for this error. Returns true when the error is new or its last row is older than `window`.
    fn admit(&mut self, key: ExceptionKey, at: Instant, window: Duration) -> bool {
        if let Some(&prev) = self.last.get(&key)
            && at.saturating_duration_since(prev) < window
        {
            return false;
        }
        if self.last.len() >= 64 {
            self.last
                .retain(|_, &mut t| at.saturating_duration_since(t) < window);
        }
        self.last.insert(key, at);
        true
    }
}

fn exception_gate() -> &'static Mutex<ExceptionGate> {
    static GATE: OnceLock<Mutex<ExceptionGate>> = OnceLock::new();
    GATE.get_or_init(|| {
        Mutex::new(ExceptionGate {
            last: HashMap::new(),
        })
    })
}

/// Classify a failed Win32 call by its OS error code: an access-denied refusal of a higher-integrity (elevated)
/// window is a UIPI denial (`uipi_denied`); any other code, or none, is a `win32_error`.
pub fn win32_error_kind(code: Option<i64>) -> &'static str {
    match code {
        Some(c) if c == windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i64 => "uipi_denied",
        _ => "win32_error",
    }
}

/// Record a Win32, D3D/DXGI, IPC or UIPI error into `exceptions`, rate-limited: the same error (kind, location,
/// hwnd, error code and message) is stored at most once per `EXCEPTION_REPEAT_WINDOW`; a different error is stored
/// immediately. `kind` must be one of the `exceptions.kind` values other than `panic` (`win32_error`, `d3d_error`,
/// `ipc_error`, `uipi_denied`, `db_error`, `other`). `error_code` is the Win32 error code or the HRESULT. Returns
/// true when this call stored (or queued) a row.
pub fn record_error(
    kind: &str,
    location: &str,
    error_code: Option<i64>,
    hwnd: Option<isize>,
    exe_path: Option<&str>,
    message: impl Into<String>,
) -> bool {
    let message = message.into();
    let key: ExceptionKey = (
        kind.to_string(),
        location.to_string(),
        hwnd,
        error_code,
        message.clone(),
    );
    {
        let mut gate = exception_gate().lock().unwrap_or_else(|e| e.into_inner());
        if !gate.admit(key, Instant::now(), EXCEPTION_REPEAT_WINDOW) {
            return false;
        }
    }
    record_exception(ExceptionRow {
        qpc_us: crate::perf::qpc_us(),
        created_at_ms: now_unix_ms(),
        kind: kind.to_string(),
        thread_name: thread::current().name().unwrap_or("unnamed").to_string(),
        location: location.to_string(),
        error_code,
        hwnd,
        exe_path: exe_path.map(str::to_string),
        message,
        backtrace: String::new(),
    });
    true
}

/// Learned minimum window sizes per app: `(process_name, window_class, min_w, min_h)` from `app_min_sizes`.
/// Empty when the database cannot be opened or has no rows yet.
pub fn load_app_min_sizes(path: &Path) -> Vec<(String, String, i32, i32)> {
    let Ok(conn) = open_or_create(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT process_name, window_class, min_w, min_h FROM app_min_sizes ORDER BY process_name, window_class",
    ) && let Ok(rows) = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i32>(2)?,
            r.get::<_, i32>(3)?,
        ))
    }) {
        out.extend(rows.flatten());
    }
    out
}

/// Remember an app's minimum window size (`process_name` lowercase exe file name, `window_class`) in `app_min_sizes`,
/// creating or updating its row. Called only when an app reports a value it has not reported before.
pub fn save_app_min_size(
    path: &Path,
    process_name: &str,
    window_class: &str,
    min_w: i32,
    min_h: i32,
) {
    let Ok(conn) = open_or_create(path) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    let now = now_unix_ms();
    let _ = conn.execute(
        "INSERT INTO app_min_sizes
         (process_name, window_class, min_w, min_h, first_learned_ms, updated_at_ms, samples)
         VALUES(?1, ?2, ?3, ?4, ?5, ?5, 1)
         ON CONFLICT(process_name, window_class) DO UPDATE SET
           min_w = excluded.min_w, min_h = excluded.min_h,
           updated_at_ms = excluded.updated_at_ms, samples = app_min_sizes.samples + 1",
        params![process_name, window_class, min_w, min_h, now],
    );
}

/// Serialized recovery row for `recovery_windows`:
/// (hwnd, left, top, right, bottom, show_cmd, was_maximized, desktop_id, raw_json).
pub type RecoveryRow = (isize, i32, i32, i32, i32, i32, bool, Option<String>, String);
enum ControlMsg {
    UpdateDiag(DiagnosticsConfig),
    RecordIncident {
        req: IncidentRequest,
        reply: Sender<std::result::Result<i64, String>>,
    },
    Export {
        dest: PathBuf,
        reply: Sender<std::result::Result<(), String>>,
    },
    Import {
        src: PathBuf,
        reply: Sender<std::result::Result<(), String>>,
    },
    Prune {
        reply: Sender<std::result::Result<PruneStats, String>>,
    },
    DeleteNote {
        note_id: i64,
        reply: Sender<std::result::Result<DeleteNotesStats, String>>,
    },
    DeleteAllNotes {
        reply: Sender<std::result::Result<DeleteNotesStats, String>>,
    },
    ReplaceRecovery {
        entries: Vec<RecoveryRow>,
        reply: Sender<std::result::Result<(), String>>,
    },
    #[cfg(test)]
    Flush {
        reply: Sender<()>,
    },
    Shutdown {
        exit_reason: String,
        reply: Sender<()>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PruneStats {
    pub traces_deleted: usize,
    pub spans_deleted: usize,
    pub marks_deleted: usize,
    pub counters_deleted: usize,
    pub telemetry_deleted: usize,
    pub render_frames_deleted: usize,
    pub video_frames_deleted: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeleteNotesStats {
    pub notes_deleted: usize,
    pub incidents_deleted: usize,
    pub unpinned_rows: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoteRow {
    pub id: i64,
    pub session_id: i64,
    pub incident_id: Option<i64>,
    pub created_at_ms: i64,
    pub created_local: String,
    pub slug: String,
    pub text: String,
    pub status: String,
    pub has_screenshot: bool,
    pub trace_count: i64,
    pub mark_count: i64,
    pub video_frame_count: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NotesPage {
    pub total: usize,
    pub notes: Vec<NoteRow>,
}

// -----------------------------------------------------------------------------
// Open / Initialize / Seed
// -----------------------------------------------------------------------------

fn encode_toml_value(v: &toml::Value) -> Option<(&'static str, String)> {
    match v {
        toml::Value::Boolean(b) => Some(("bool", if *b { "true" } else { "false" }.to_string())),
        toml::Value::Integer(i) => Some(("int", i.to_string())),
        toml::Value::Float(f) => Some(("float", format!("{f}"))),
        toml::Value::String(s) => Some(("string", s.clone())),
        _ => None,
    }
}

fn decode_toml_value(ty: &str, raw: &str) -> Option<toml::Value> {
    match ty {
        "bool" => raw.parse::<bool>().ok().map(toml::Value::Boolean),
        "int" => raw.parse::<i64>().ok().map(toml::Value::Integer),
        "float" => raw.parse::<f64>().ok().map(toml::Value::Float),
        "string" => Some(toml::Value::String(raw.to_string())),
        _ => None,
    }
}

/// Open `path`, creating it and seeding default settings & rules if it does not exist yet.
/// Also idempotently ensures schema tables/indexes and backfills any newly added default keys.
pub fn open_or_create(path: &Path) -> Result<Connection> {
    let is_new = !path.exists();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut conn = Connection::open(path)?;
    if !is_new {
        migrate_v1_to_v2(&mut conn)?;
        migrate_v2_to_v3(&mut conn)?;
        migrate_v3_to_v4(&mut conn)?;
    }
    conn.execute_batch(SCHEMA_SQL)?;
    ensure_seeded(&mut conn, is_new)?;

    // In isolated test mode (`PLANOR_INSTANCE` set), if the test harness wrote a legacy
    // `APPDATA\planor\planor.toml`, import its overrides on first DB creation so existing
    // integration tests keep working seamlessly.
    if is_new
        && !crate::instance().is_empty()
        && let Ok(app_dir) = crate::folder("APPDATA")
    {
        let legacy = app_dir.join("planor.toml");
        if legacy.is_file()
            && let Ok(text) = fs::read_to_string(&legacy)
        {
            let _ = import_toml_str(&mut conn, &text);
        }
    }
    Ok(conn)
}

fn migrate_v1_to_v2(conn: &mut Connection) -> Result<()> {
    let has_findings: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='verification_findings')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;
    if has_findings {
        let mut stmt = conn.prepare("PRAGMA table_info(verification_findings)")?;
        let existing: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .flatten()
            .collect();
        drop(stmt);
        let add_cols: &[(&str, &str)] = &[
            ("severity", "TEXT NOT NULL DEFAULT 'warning'"),
            ("layer", "TEXT NOT NULL DEFAULT 'geometry'"),
            ("effort_level", "TEXT NOT NULL DEFAULT 'standard'"),
            ("rule_code", "TEXT NOT NULL DEFAULT ''"),
            ("process_name", "TEXT"),
            ("expected_rect_json", "TEXT"),
            ("actual_rect_json", "TEXT"),
            ("incident_id", "INTEGER"),
            ("occurrences", "INTEGER NOT NULL DEFAULT 1"),
            ("first_qpc_us", "INTEGER NOT NULL DEFAULT 0"),
            ("last_qpc_us", "INTEGER NOT NULL DEFAULT 0"),
            ("status", "TEXT NOT NULL DEFAULT 'open'"),
        ];
        for (col, decl) in add_cols {
            if !existing.contains(*col) {
                conn.execute(
                    &format!("ALTER TABLE verification_findings ADD COLUMN {col} {decl}"),
                    [],
                )?;
            }
        }
        let _ = conn.execute(
            "UPDATE verification_findings
             SET rule_code = CASE WHEN rule_code = '' THEN kind ELSE rule_code END,
                 first_qpc_us = CASE WHEN first_qpc_us = 0 THEN present_qpc_us ELSE first_qpc_us END,
                 last_qpc_us = CASE WHEN last_qpc_us = 0 THEN present_qpc_us ELSE last_qpc_us END",
            [],
        );
    }

    let inc_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='incidents'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(sql) = inc_sql
        && !sql.contains("'flag'")
    {
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             BEGIN IMMEDIATE;
             CREATE TABLE incidents_v2 (
                 id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id          INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 kind                TEXT NOT NULL CHECK (kind IN ('note', 'stall', 'manual', 'crash', 'flag')),
                 slug                TEXT NOT NULL,
                 created_at_ms       INTEGER NOT NULL,
                 trigger_qpc_us      INTEGER NOT NULL,
                 window_start_qpc_us INTEGER NOT NULL,
                 window_end_qpc_us   INTEGER NOT NULL,
                 status              TEXT NOT NULL DEFAULT 'capturing_post'
                                     CHECK (status IN ('capturing_post', 'complete', 'interrupted')),
                 state_json          TEXT,
                 perf_json           TEXT,
                 screenshot_png      BLOB,
                 screenshot_w        INTEGER,
                 screenshot_h        INTEGER,
                 thread_name         TEXT,
                 stall_ms            INTEGER,
                 stall_span          TEXT
             );
             INSERT INTO incidents_v2
             SELECT id, session_id, kind, slug, created_at_ms, trigger_qpc_us, window_start_qpc_us,
                    window_end_qpc_us, status, state_json, perf_json, screenshot_png, screenshot_w,
                    screenshot_h, thread_name, stall_ms, stall_span
             FROM incidents;
             DROP VIEW IF EXISTS v_incident_summary;
             DROP TABLE incidents;
             ALTER TABLE incidents_v2 RENAME TO incidents;
             COMMIT;
             PRAGMA foreign_keys = ON;",
        )?;
    }
    Ok(())
}

/// v2 -> v3: add `app_version`, `build_commit` and `exe_path` to `incidents` and `notes`, backfill
/// them from `sessions` where known, and drop `v_incident_summary` so `DB_SCHEMA.sql` recreates it
/// with the new columns. Additive and idempotent: existing values are never overwritten, and a
/// missing table or session leaves the column NULL.
fn migrate_v2_to_v3(conn: &mut Connection) -> Result<()> {
    let table_exists = |conn: &Connection, table: &str| -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            params![table],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            != 0
    };
    let columns_of =
        |conn: &Connection, table: &str| -> Result<std::collections::HashSet<String>> {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .flatten()
                .collect();
            Ok(cols)
        };
    for table in ["incidents", "notes"] {
        if !table_exists(conn, table) {
            continue;
        }
        let existing = columns_of(conn, table)?;
        for (col, decl) in [
            ("app_version", "TEXT"),
            ("build_commit", "TEXT"),
            ("exe_path", "TEXT"),
        ] {
            if !existing.contains(col) {
                conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
            }
        }
    }
    if table_exists(conn, "sessions") {
        let session_cols = columns_of(conn, "sessions")?;
        if session_cols.contains("app_version") && session_cols.contains("exe_path") {
            for table in ["incidents", "notes"] {
                if !table_exists(conn, table) {
                    continue;
                }
                conn.execute(
                    &format!(
                        "UPDATE {table} SET
                           app_version = CASE WHEN app_version IS NULL THEN
                               (SELECT NULLIF(s.app_version, '') FROM sessions s WHERE s.id = {table}.session_id)
                             ELSE app_version END,
                           exe_path = CASE WHEN exe_path IS NULL THEN
                               (SELECT NULLIF(s.exe_path, '') FROM sessions s WHERE s.id = {table}.session_id)
                             ELSE exe_path END
                         WHERE app_version IS NULL OR exe_path IS NULL"
                    ),
                    [],
                )?;
            }
        }
    }
    // A changed view definition needs DROP VIEW, then DB_SCHEMA.sql's CREATE VIEW IF NOT EXISTS.
    conn.execute_batch("DROP VIEW IF EXISTS v_incident_summary;")?;
    Ok(())
}

/// v3 -> v4: add `region_ownership` (persistent proof of every hiding region Planor installs on a
/// foreign window, written before `SetWindowRgn`). Additive and idempotent.
fn migrate_v3_to_v4(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(REGION_OWNERSHIP_DDL)?;
    Ok(())
}

fn ensure_seeded(conn: &mut Connection, is_new: bool) -> Result<()> {
    let now = now_unix_ms();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('schema_version', ?1)",
        params![SCHEMA_VERSION.to_string()],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES('config_version', '1')",
        [],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES('created_at_ms', ?1)",
        params![now.to_string()],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('app_version', ?1)",
        params![env!("CARGO_PKG_VERSION")],
    )?;

    let example: toml::Table = toml::from_str(crate::EXAMPLE)?;
    {
        let mut ins = tx.prepare(
            "INSERT OR IGNORE INTO settings
             (section, key, value_type, value, default_value, min_value, max_value, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7)",
        )?;
        for (section, val) in &example {
            if section == "rules" {
                continue;
            }
            let Some(tbl) = val.as_table() else {
                continue;
            };
            for (k, v) in tbl {
                if let Some((ty, s)) = encode_toml_value(v) {
                    let (min_v, max_v) = setting_bounds(k, v);
                    ins.execute(params![section, k, ty, s, min_v, max_v, now])?;
                }
            }
        }
    }

    // Refresh stored defaults when the embedded example changes a default (e.g. max_db_mb 512 -> 2048): a setting
    // still holding the old default follows the new default; a setting the user changed keeps its value.
    {
        let mut refresh = tx.prepare(
            "UPDATE settings
             SET value = CASE WHEN value = default_value THEN ?3 ELSE value END,
                 default_value = ?3,
                 min_value = ?4,
                 max_value = ?5,
                 updated_at_ms = ?6
             WHERE section = ?1 AND key = ?2
               AND (default_value != ?3
                    OR COALESCE(min_value, '') != COALESCE(?4, '')
                    OR COALESCE(max_value, '') != COALESCE(?5, ''))",
        )?;
        for (section, val) in &example {
            if section == "rules" {
                continue;
            }
            let Some(tbl) = val.as_table() else {
                continue;
            };
            for (k, v) in tbl {
                if encode_toml_value(v).is_some() {
                    let (min_v, max_v) = setting_bounds(k, v);
                    let Some((_ty, text)) = encode_toml_value(v) else {
                        continue;
                    };
                    refresh.execute(params![section, k, text, min_v, max_v, now])?;
                }
            }
        }
    }

    let rules_count: i64 = tx.query_row("SELECT COUNT(*) FROM window_rules", [], |r| r.get(0))?;
    if is_new
        && rules_count == 0
        && let Some(rows) = example.get("rules").and_then(|v| v.as_array())
    {
        let mut ins = tx.prepare(
            "INSERT INTO window_rules(priority, process_pattern, class_pattern, action, enabled, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, 1, ?5, ?5)",
        )?;
        for (idx, r) in rows.iter().enumerate() {
            let process = r.get("process").and_then(|v| v.as_str());
            let class = r.get("class").and_then(|v| v.as_str());
            let action = r.get("action").and_then(|v| v.as_str()).unwrap_or("ignore");
            if (process.is_some() || class.is_some())
                && matches!(action, "ignore" | "float" | "tile")
            {
                ins.execute(params![idx as i64, process, class, action, now])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Import settings and `[[rules]]` from a TOML string into `conn`, validating every value.
pub fn import_toml_str(conn: &mut Connection, text: &str) -> Result<()> {
    let example: toml::Value = toml::from_str(crate::EXAMPLE)?;
    let incoming: toml::Table = toml::from_str(text)?;
    let now = now_unix_ms();
    let tx = conn.transaction()?;

    {
        let mut up = tx.prepare(
            "INSERT INTO settings(section, key, value_type, value, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(section, key) DO UPDATE SET
               value_type = excluded.value_type,
               value = excluded.value,
               updated_at_ms = excluded.updated_at_ms",
        )?;
        for (section, val) in &incoming {
            if section == "rules" {
                continue;
            }
            let Some(tbl) = val.as_table() else {
                continue;
            };
            let Some(def_tbl) = example.get(section).and_then(|v| v.as_table()) else {
                continue;
            };
            for (k, v) in tbl {
                if let Some(def) = def_tbl.get(k)
                    && valid_value(k, def, v)
                    && let Some((ty, s)) = encode_toml_value(v)
                {
                    up.execute(params![section, k, ty, s, now])?;
                }
            }
        }
    }

    if let Some(rows) = incoming.get("rules").and_then(|v| v.as_array()) {
        tx.execute("DELETE FROM window_rules", [])?;
        let mut ins = tx.prepare(
            "INSERT INTO window_rules(priority, process_pattern, class_pattern, action, enabled, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, 1, ?5, ?5)",
        )?;
        for (idx, r) in rows.iter().enumerate() {
            let process = r.get("process").and_then(|v| v.as_str());
            let class = r.get("class").and_then(|v| v.as_str());
            let action = r.get("action").and_then(|v| v.as_str()).unwrap_or("");
            if (process.is_some() || class.is_some())
                && matches!(action, "ignore" | "float" | "tile")
            {
                ins.execute(params![idx as i64, process, class, action, now])?;
            }
        }
    }
    bump_config_version_tx(&tx)?;
    tx.commit()?;
    Ok(())
}

fn bump_config_version_tx(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<u64> {
    let cur: u64 = tx
        .query_row(
            "SELECT value FROM meta WHERE key = 'config_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);
    let next = cur + 1;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('config_version', ?1)",
        params![next.to_string()],
    )?;
    Ok(next)
}

/// Load the complete daemon config as a validated `toml::Value` merged over `EXAMPLE` defaults.
pub fn load_config_toml(conn: &Connection) -> Result<toml::Value> {
    let mut cfg: toml::Value = toml::from_str(crate::EXAMPLE)?;
    let mut stmt = conn.prepare("SELECT section, key, value_type, value FROM settings")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows.flatten() {
        let (section, key, ty, raw) = row;
        if let Some(val) = decode_toml_value(&ty, &raw)
            && let Some(tbl) = cfg.get_mut(&section).and_then(|v| v.as_table_mut())
            && let Some(old) = tbl.get(&key)
            && valid_value(&key, old, &val)
        {
            tbl.insert(key, val);
        }
    }

    let rules = load_rules(conn)?;
    let mut arr = Vec::with_capacity(rules.len());
    for r in rules {
        if !r.enabled {
            continue;
        }
        let mut t = toml::Table::new();
        if let Some(p) = r.process_pattern {
            t.insert("process".into(), toml::Value::String(p));
        }
        if let Some(c) = r.class_pattern {
            t.insert("class".into(), toml::Value::String(c));
        }
        t.insert("action".into(), toml::Value::String(r.action));
        arr.push(toml::Value::Table(t));
    }
    cfg["rules"] = toml::Value::Array(arr);
    Ok(cfg)
}

/// Convenience: resolve `planor.db`, auto-create if absent, and load config.
pub fn load_active_config() -> Result<toml::Value> {
    let path = resolve_db_path()?;
    let conn = open_or_create(&path)?;
    load_config_toml(&conn)
}

/// Update one setting in `planor.db` and bump `config_version`.
pub fn set_setting(path: &Path, section: &str, key: &str, v: &toml::Value) -> Result<u64> {
    let (ty, raw) = encode_toml_value(v).ok_or("unsupported setting value type")?;
    let mut conn = open_or_create(path)?;
    let now = now_unix_ms();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO settings(section, key, value_type, value, updated_at_ms)
         VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(section, key) DO UPDATE SET
           value_type = excluded.value_type,
           value = excluded.value,
           updated_at_ms = excluded.updated_at_ms",
        params![section, key, ty, raw, now],
    )?;
    let ver = bump_config_version_tx(&tx)?;
    tx.commit()?;
    Ok(ver)
}

/// Replace all scalar settings & window rules from a `toml::Value` (used by `settings_model`).
pub fn save_config_toml(path: &Path, cfg: &toml::Value) -> Result<u64> {
    let mut conn = open_or_create(path)?;
    let now = now_unix_ms();
    let tx = conn.transaction()?;
    if let Some(root) = cfg.as_table() {
        {
            let mut up = tx.prepare(
                "INSERT INTO settings(section, key, value_type, value, updated_at_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(section, key) DO UPDATE SET
                   value_type = excluded.value_type,
                   value = excluded.value,
                   updated_at_ms = excluded.updated_at_ms",
            )?;
            for (section, val) in root {
                if section == "rules" {
                    continue;
                }
                let Some(tbl) = val.as_table() else {
                    continue;
                };
                for (k, v) in tbl {
                    if let Some((ty, s)) = encode_toml_value(v) {
                        up.execute(params![section, k, ty, s, now])?;
                    }
                }
            }
        }
        if let Some(rows) = root.get("rules").and_then(|v| v.as_array()) {
            tx.execute("DELETE FROM window_rules", [])?;
            let mut ins = tx.prepare(
                "INSERT INTO window_rules(priority, process_pattern, class_pattern, action, enabled, created_at_ms, updated_at_ms)
                 VALUES(?1, ?2, ?3, ?4, 1, ?5, ?5)",
            )?;
            for (idx, r) in rows.iter().enumerate() {
                let process = r.get("process").and_then(|v| v.as_str());
                let class = r.get("class").and_then(|v| v.as_str());
                let action = r.get("action").and_then(|v| v.as_str()).unwrap_or("");
                if (process.is_some() || class.is_some())
                    && matches!(action, "ignore" | "float" | "tile")
                {
                    ins.execute(params![idx as i64, process, class, action, now])?;
                }
            }
        }
    }
    let ver = bump_config_version_tx(&tx)?;
    tx.commit()?;
    Ok(ver)
}

pub fn load_rules(conn: &Connection) -> Result<Vec<DbRule>> {
    let mut stmt = conn.prepare(
        "SELECT id, priority, process_pattern, class_pattern, action, enabled
         FROM window_rules ORDER BY priority ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(DbRule {
            id: r.get(0)?,
            priority: r.get(1)?,
            process_pattern: r.get(2)?,
            class_pattern: r.get(3)?,
            action: r.get(4)?,
            enabled: r.get::<_, i64>(5)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

// -----------------------------------------------------------------------------
// Crash Recovery & OS System Backup (replaces recovery.json & system-settings.json)
// -----------------------------------------------------------------------------

pub const REGION_STATE_INSTALLING: &str = "installing";
pub const REGION_STATE_INSTALLED: &str = "installed";
pub const REGION_STATE_CLEARING: &str = "clearing";
pub const REGION_STATE_CLEARED: &str = "cleared";

/// Persistent ownership record for one hiding region Planor installed on a foreign window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionOwnershipRow {
    pub hwnd: isize,
    pub pid: u32,
    pub process_created: u64,
    pub rects: Vec<(i32, i32, i32, i32)>,
    pub window_rect: Option<(i32, i32, i32, i32)>,
    pub dpi: Option<u32>,
    pub app_version: String,
    pub build_commit: String,
    pub state: String,
}

/// Database path used by region-ownership rows. Unit tests use one shared in-memory database,
/// never the owner's planor.db and never a file on disk.
pub(crate) fn region_ownership_db_path() -> Result<PathBuf> {
    #[cfg(test)]
    {
        Ok(PathBuf::from(":memory:"))
    }
    #[cfg(not(test))]
    {
        resolve_db_path()
    }
}

static REGION_CONN: OnceLock<Mutex<Option<(PathBuf, Connection)>>> = OnceLock::new();

fn open_region_db_file(path: &Path) -> Result<Connection> {
    #[cfg(test)]
    if path == Path::new(":memory:") {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(REGION_OWNERSHIP_DDL)?;
        return Ok(conn);
    }
    if path.exists() {
        let conn = Connection::open(path)?;
        let _ = conn.busy_timeout(Duration::from_millis(5000));
        conn.execute_batch(REGION_OWNERSHIP_DDL)?;
        return Ok(conn);
    }
    #[cfg(test)]
    {
        let conn = open_or_create(path)?;
        let _ = conn.busy_timeout(Duration::from_millis(5000));
        return Ok(conn);
    }
    #[cfg(not(test))]
    {
        Err(format!("planor database does not exist: {}", path.display()).into())
    }
}

fn with_region_conn<T>(f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let path = region_ownership_db_path()?;
    let cell = REGION_CONN.get_or_init(|| Mutex::new(None));
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    let reopen = !matches!(g.as_ref(), Some((p, _)) if p == &path);
    if reopen {
        let conn = open_region_db_file(&path)?;
        *g = Some((path, conn));
    }
    f(&g.as_ref().expect("region connection opened").1)
}

fn region_row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<RegionOwnershipRow> {
    let rects_json: String = r.get(3)?;
    let rects = serde_json::from_str(&rects_json).unwrap_or_default();
    let wl: Option<i32> = r.get(4)?;
    let wt: Option<i32> = r.get(5)?;
    let wr: Option<i32> = r.get(6)?;
    let wb: Option<i32> = r.get(7)?;
    Ok(RegionOwnershipRow {
        hwnd: r.get::<_, i64>(0)? as isize,
        pid: r.get::<_, i64>(1)? as u32,
        process_created: r.get::<_, i64>(2)? as u64,
        rects,
        window_rect: match (wl, wt, wr, wb) {
            (Some(l), Some(t), Some(r_), Some(b)) => Some((l, t, r_, b)),
            _ => None,
        },
        dpi: r.get::<_, Option<i64>>(8)?.map(|v| v as u32),
        app_version: r.get(9)?,
        build_commit: r.get(10)?,
        state: r.get(11)?,
    })
}

/// Insert or replace the ownership row for `hwnd`.
pub(crate) fn region_ownership_upsert(row: &RegionOwnershipRow) -> Result<()> {
    let now = now_unix_ms();
    let rects_json = serde_json::to_string(&row.rects)?;
    let (wl, wt, wr, wb) = match row.window_rect {
        Some((l, t, r, b)) => (Some(l), Some(t), Some(r), Some(b)),
        None => (None, None, None, None),
    };
    with_region_conn(|conn| {
        conn.execute(
            "INSERT INTO region_ownership
             (hwnd, pid, process_created, rects_json, window_left, window_top, window_right, window_bottom,
              dpi, app_version, build_commit, state, recorded_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
             ON CONFLICT(hwnd) DO UPDATE SET
               pid = excluded.pid,
               process_created = excluded.process_created,
               rects_json = excluded.rects_json,
               window_left = excluded.window_left,
               window_top = excluded.window_top,
               window_right = excluded.window_right,
               window_bottom = excluded.window_bottom,
               dpi = excluded.dpi,
               app_version = excluded.app_version,
               build_commit = excluded.build_commit,
               state = excluded.state,
               updated_at_ms = excluded.updated_at_ms",
            params![
                row.hwnd as i64,
                row.pid as i64,
                row.process_created as i64,
                rects_json,
                wl,
                wt,
                wr,
                wb,
                row.dpi.map(|d| d as i64),
                row.app_version,
                row.build_commit,
                row.state,
                now
            ],
        )?;
        Ok(())
    })
}

/// Update the applied rect list / window state after `SetWindowRgn` (state -> installed).
pub(crate) fn region_ownership_update_applied(
    hwnd: isize,
    rects: &[(i32, i32, i32, i32)],
    window_rect: Option<(i32, i32, i32, i32)>,
    dpi: Option<u32>,
    state: &str,
) -> Result<bool> {
    let rects_json = serde_json::to_string(rects)?;
    let (wl, wt, wr, wb) = match window_rect {
        Some((l, t, r, b)) => (Some(l), Some(t), Some(r), Some(b)),
        None => (None, None, None, None),
    };
    with_region_conn(|conn| {
        let n = conn.execute(
            "UPDATE region_ownership SET
               rects_json = ?2, window_left = ?3, window_top = ?4, window_right = ?5, window_bottom = ?6,
               dpi = ?7, state = ?8, updated_at_ms = ?9
             WHERE hwnd = ?1",
            params![
                hwnd as i64,
                rects_json,
                wl,
                wt,
                wr,
                wb,
                dpi.map(|d| d as i64),
                state,
                now_unix_ms()
            ],
        )?;
        Ok(n > 0)
    })
}

pub(crate) fn region_ownership_set_state(hwnd: isize, state: &str) -> Result<()> {
    with_region_conn(|conn| {
        conn.execute(
            "UPDATE region_ownership SET state = ?2, updated_at_ms = ?3 WHERE hwnd = ?1",
            params![hwnd as i64, state, now_unix_ms()],
        )?;
        Ok(())
    })
}

pub(crate) fn region_ownership_delete(hwnd: isize) -> Result<()> {
    with_region_conn(|conn| {
        conn.execute(
            "DELETE FROM region_ownership WHERE hwnd = ?1",
            params![hwnd as i64],
        )?;
        Ok(())
    })
}

pub(crate) fn region_ownership_get(hwnd: isize) -> Result<Option<RegionOwnershipRow>> {
    with_region_conn(|conn| {
        let row = conn
            .query_row(
                "SELECT hwnd, pid, process_created, rects_json, window_left, window_top, window_right,
                        window_bottom, dpi, app_version, build_commit, state
                 FROM region_ownership WHERE hwnd = ?1",
                params![hwnd as i64],
                region_row_from_sql,
            )
            .optional()?;
        Ok(row)
    })
}

/// Active (installing / installed / clearing) ownership rows.
pub(crate) fn region_ownership_list() -> Result<Vec<RegionOwnershipRow>> {
    with_region_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT hwnd, pid, process_created, rects_json, window_left, window_top, window_right,
                    window_bottom, dpi, app_version, build_commit, state
             FROM region_ownership WHERE state != 'cleared' ORDER BY hwnd",
        )?;
        let rows = stmt.query_map([], region_row_from_sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
}

pub fn recovery_load_all(path: &Path) -> Result<Vec<(isize, String)>> {
    let conn = open_or_create(path)?;
    let mut stmt = conn.prepare("SELECT hwnd, raw_json FROM recovery_windows")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)? as isize, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn recovery_replace_all_conn(conn: &mut Connection, entries: &[RecoveryRow]) -> Result<()> {
    let now = now_unix_ms();
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM recovery_windows", [])?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO recovery_windows
             (hwnd, rect_left, rect_top, rect_right, rect_bottom, show_cmd, was_maximized, desktop_id, raw_json, captured_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for (hwnd, l, t, r, b, show_cmd, max, desk, raw) in entries {
            ins.execute(params![
                *hwnd as i64,
                l,
                t,
                r,
                b,
                show_cmd,
                if *max { 1 } else { 0 },
                desk.as_deref(),
                raw,
                now
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Result of submitting a durable recovery snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryWrite {
    /// The snapshot is durably committed (offline synchronous write, or the pending live commit
    /// with exactly these rows was acknowledged by the DB writer).
    Committed,
    /// The snapshot is queued (or an earlier snapshot is still outstanding) and the writer has not
    /// acknowledged it yet. The caller must not manage/park the window yet; retry the snapshot on
    /// a later tick.
    Pending,
}

struct PendingRecovery {
    path: PathBuf,
    entries: Vec<RecoveryRow>,
    reply: Receiver<std::result::Result<(), String>>,
}

/// At most one recovery commit is outstanding on the writer at a time.
static PENDING_RECOVERY: Mutex<Option<PendingRecovery>> = Mutex::new(None);

fn clear_pending_recovery() {
    *PENDING_RECOVERY.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Test-only: whether a recovery commit is still outstanding.
#[cfg(test)]
pub fn recovery_commit_pending_for_test() -> bool {
    PENDING_RECOVERY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

#[cfg(test)]
#[derive(Default)]
struct RecoveryTestGateState {
    blocked: bool,
    entered: bool,
    timed_out: bool,
}

#[cfg(test)]
static RECOVERY_TEST_GATE: (Mutex<RecoveryTestGateState>, std::sync::Condvar) = (
    Mutex::new(RecoveryTestGateState {
        blocked: false,
        entered: false,
        timed_out: false,
    }),
    std::sync::Condvar::new(),
);

/// Test-only: hold the writer inside ReplaceRecovery until released (or the bounded gate timeout).
#[cfg(test)]
pub fn block_recovery_writer_for_test() {
    let (lock, cv) = &RECOVERY_TEST_GATE;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    g.blocked = true;
    g.entered = false;
    g.timed_out = false;
    cv.notify_all();
}

/// Test-only: wait (bounded) until the writer entered the blocked ReplaceRecovery gate.
#[cfg(test)]
pub fn wait_recovery_writer_entered_for_test(timeout: Duration) -> bool {
    let (lock, cv) = &RECOVERY_TEST_GATE;
    let deadline = Instant::now() + timeout;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if g.entered || g.timed_out {
            return g.entered;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return g.entered;
        };
        let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
        g = next;
    }
}

/// Test-only: release the blocked ReplaceRecovery gate.
#[cfg(test)]
pub fn release_recovery_writer_for_test() {
    let (lock, cv) = &RECOVERY_TEST_GATE;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    g.blocked = false;
    cv.notify_all();
}

/// Test-only: whether the gate timed out while still blocked.
#[cfg(test)]
pub fn recovery_writer_gate_timed_out_for_test() -> bool {
    RECOVERY_TEST_GATE
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .timed_out
}

#[cfg(test)]
fn reset_recovery_test_gate() {
    let (lock, cv) = &RECOVERY_TEST_GATE;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    g.blocked = false;
    g.entered = false;
    g.timed_out = false;
    cv.notify_all();
}

#[cfg(test)]
fn recovery_test_gate_wait() {
    let (lock, cv) = &RECOVERY_TEST_GATE;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !g.blocked {
        return;
    }
    g.entered = true;
    cv.notify_all();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !g.blocked {
            return;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            g.timed_out = true;
            g.blocked = false;
            cv.notify_all();
            return;
        };
        let (next, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
        g = next;
    }
}

#[cfg(test)]
static RECOVERY_WRITES_STARTED: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static RECOVERY_SUBMITS: AtomicU64 = AtomicU64::new(0);

/// Test-only lock shared by every test that starts the process-wide live DB writer.
#[cfg(test)]
static LIVE_WRITER_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_live_writer_for_test() -> std::sync::MutexGuard<'static, ()> {
    LIVE_WRITER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Non-blocking durable recovery persistence. With the live DB writer active, at most one commit
/// snapshot is outstanding: a new/different snapshot is queued with `try_send` and returns
/// `Pending`; it is never blocking on the writer or its 64-slot control channel. When the writer
/// acknowledges the outstanding snapshot with exactly the same rows, returns `Committed`. Falls
/// back to a synchronous write when no writer is active for this path.
pub fn recovery_replace_all_async(path: &Path, entries: Vec<RecoveryRow>) -> Result<RecoveryWrite> {
    let tx = LIVE_HANDLE.lock().ok().and_then(|g| {
        g.as_ref()
            .filter(|h| h.path == path)
            .map(|h| h.ctrl_tx.clone())
    });
    if let Some(tx) = tx {
        let mut pending = PENDING_RECOVERY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(out) = pending.as_ref() {
            match out.reply.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(RecoveryWrite::Pending),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    *pending = None;
                    return Err("recovery writer disconnected".into());
                }
                Ok(Err(e)) => {
                    *pending = None;
                    return Err(format!("recovery journal write failed: {e}").into());
                }
                Ok(Ok(())) => {
                    let same = out.path == path && out.entries == entries;
                    *pending = None;
                    if same {
                        return Ok(RecoveryWrite::Committed);
                    }
                    // Different snapshot: fall through and queue it now that the writer is free.
                }
            }
        }
        let (reply_tx, reply_rx) = bounded(1);
        match tx.try_send(ControlMsg::ReplaceRecovery {
            entries: entries.clone(),
            reply: reply_tx,
        }) {
            Ok(()) => {
                #[cfg(test)]
                RECOVERY_SUBMITS.fetch_add(1, Ordering::Relaxed);
                *pending = Some(PendingRecovery {
                    path: path.to_path_buf(),
                    entries,
                    reply: reply_rx,
                });
                Ok(RecoveryWrite::Pending)
            }
            Err(TrySendError::Full(_)) => Ok(RecoveryWrite::Pending),
            Err(TrySendError::Disconnected(_)) => {
                Err("recovery writer channel disconnected".into())
            }
        }
    } else {
        let mut conn = open_or_create(path)?;
        recovery_replace_all_conn(&mut conn, &entries)?;
        Ok(RecoveryWrite::Committed)
    }
}

pub fn system_backup_get(path: &Path, key: &str) -> Result<Option<String>> {
    let conn = open_or_create(path)?;
    let val = conn
        .query_row(
            "SELECT original_json FROM system_backup WHERE key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    Ok(val)
}

pub fn system_backup_set(path: &Path, key: &str, original_json: &str) -> Result<()> {
    let conn = open_or_create(path)?;
    conn.execute(
        "INSERT OR REPLACE INTO system_backup(key, original_json, modified_at_ms) VALUES(?1, ?2, ?3)",
        params![key, original_json, now_unix_ms()],
    )?;
    Ok(())
}

pub fn system_backup_delete(path: &Path, key: &str) -> Result<()> {
    let conn = open_or_create(path)?;
    conn.execute("DELETE FROM system_backup WHERE key = ?1", params![key])?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Export & Import (Standalone + Live Daemon)
// -----------------------------------------------------------------------------

/// Validate a candidate SQLite database file before importing.
pub fn validate_import_db(src: &Path) -> std::result::Result<(), String> {
    if !src.is_file() {
        return Err(format!("import file does not exist: {}", src.display()));
    }
    let conn = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("cannot open SQLite database: {e}"))?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("integrity_check failed: {e}"))?;
    if integrity != "ok" {
        return Err(format!("database integrity_check failed: {integrity}"));
    }
    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("missing or invalid meta table: {e}"))?;
    let v = version
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| "database is missing meta.schema_version".to_string())?;
    if v > SCHEMA_VERSION {
        return Err(format!(
            "database schema_version {v} is newer than supported version {SCHEMA_VERSION}"
        ));
    }
    let _: i64 = conn
        .query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))
        .map_err(|e| format!("missing settings table: {e}"))?;
    Ok(())
}

/// True when both paths resolve to the same existing file (or the same path text if neither exists).
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Reject export destinations that would clobber the live database or its sidecars.
fn guard_export_dest(src_conn: &Connection, dest: &Path) -> std::result::Result<(), String> {
    if dest.as_os_str().is_empty() {
        return Err("export destination is empty".into());
    }
    if dest.is_dir() {
        return Err(format!(
            "export destination is a directory: {}",
            dest.display()
        ));
    }
    if let Some(active) = src_conn.path().map(PathBuf::from) {
        let s = active.to_string_lossy().to_string();
        for cand in [
            active.clone(),
            PathBuf::from(format!("{s}-wal")),
            PathBuf::from(format!("{s}-shm")),
        ] {
            if same_file(&cand, dest) {
                return Err("export destination is the active database".into());
            }
        }
    }
    Ok(())
}

/// Safe online export of src_conn into a standalone defragmented .db file (dest).
pub fn export_connection(src_conn: &Connection, dest: &Path) -> std::result::Result<(), String> {
    guard_export_dest(src_conn, dest)?;
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create export dir failed: {e}"))?;
    }
    let tmp = dest.with_extension("db.export.tmp");
    let _ = fs::remove_file(&tmp);
    let tmp_str = tmp.to_string_lossy().to_string();
    src_conn
        .execute("VACUUM INTO ?1", params![tmp_str])
        .map_err(|e| format!("SQLite VACUUM INTO failed: {e}"))?;
    // rename replaces an existing destination atomically; no delete-then-move gap.
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot move exported db into place: {e}")
    })?;
    Ok(())
}

/// Standalone export when daemon is not running (or directly from a DB path).
pub fn export_db_file(active_path: &Path, dest: &Path) -> std::result::Result<(), String> {
    let conn = open_or_create(active_path).map_err(|e| e.to_string())?;
    export_connection(&conn, dest)
}

/// Replace `active_path` with validated `src` while no open handles exist on `active_path`.
fn replace_db_file_offline(active_path: &Path, src: &Path) -> std::result::Result<(), String> {
    validate_import_db(src)?;
    if same_file(active_path, src) {
        return Err("import file is the active database".into());
    }
    if let Some(parent) = active_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create db dir failed: {e}"))?;
    }
    let bak = active_path.with_extension("db.import.bak");
    let _ = fs::remove_file(&bak);
    let had_existing = active_path.exists();
    if had_existing {
        fs::rename(active_path, &bak).map_err(|e| format!("backup active db failed: {e}"))?;
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", active_path.to_string_lossy()));
        let _ = fs::remove_file(sidecar);
    }
    if let Err(e) = fs::copy(src, active_path) {
        if had_existing {
            let _ = fs::rename(&bak, active_path);
        }
        return Err(format!("copy imported db failed: {e}"));
    }
    match open_or_create(active_path) {
        Ok(conn) => {
            drop(conn);
            let _ = fs::remove_file(&bak);
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(active_path);
            if had_existing {
                let _ = fs::rename(&bak, active_path);
            }
            Err(format!("reopening imported db failed: {e}"))
        }
    }
}

/// Standalone import when daemon is not running.
pub fn import_db_file_offline(active_path: &Path, src: &Path) -> std::result::Result<(), String> {
    replace_db_file_offline(active_path, src)
}

// -----------------------------------------------------------------------------
// Live Daemon Global DB Writer Thread
// -----------------------------------------------------------------------------

static WRITER_ACTIVE: AtomicBool = AtomicBool::new(false);
static SESSION_ID: AtomicI64 = AtomicI64::new(0);
static EVENTS_EMITTED: AtomicU64 = AtomicU64::new(0);
static EVENTS_WRITTEN: AtomicU64 = AtomicU64::new(0);
static EVENTS_DROPPED: AtomicU64 = AtomicU64::new(0);

static EVENT_QUEUE: OnceLock<ArrayQueue<DbEvent>> = OnceLock::new();
static LIVE_DIAG: OnceLock<Mutex<DiagnosticsConfig>> = OnceLock::new();
static LIVE_HANDLE: Mutex<Option<LiveDbHandle>> = Mutex::new(None);

struct LiveDbHandle {
    path: PathBuf,
    ctrl_tx: Sender<ControlMsg>,
    thread: Option<JoinHandle<()>>,
}

fn event_queue() -> &'static ArrayQueue<DbEvent> {
    EVENT_QUEUE.get_or_init(|| ArrayQueue::new(EVENT_QUEUE_CAP))
}

fn live_diag_lock() -> &'static Mutex<DiagnosticsConfig> {
    LIVE_DIAG.get_or_init(|| Mutex::new(DiagnosticsConfig::default()))
}

pub fn current_diag() -> DiagnosticsConfig {
    live_diag_lock()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn current_session_id() -> Option<i64> {
    let id = SESSION_ID.load(Ordering::Relaxed);
    if id > 0 { Some(id) } else { None }
}

pub fn writer_is_active() -> bool {
    WRITER_ACTIVE.load(Ordering::Relaxed)
}

/// Non-blocking enqueue of a telemetry/video event from any daemon/render/recorder thread.
#[inline]
pub fn emit(ev: DbEvent) {
    if !WRITER_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    EVENTS_EMITTED.fetch_add(1, Ordering::Relaxed);
    if event_queue().push(ev).is_err() {
        EVENTS_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Start the background SQLite writer thread for the running daemon session.
pub fn start_live_writer(path: PathBuf, diag: DiagnosticsConfig) -> Result<i64> {
    let mut guard = LIVE_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return Ok(SESSION_ID.load(Ordering::Relaxed));
    }
    if let Ok(mut d) = live_diag_lock().lock() {
        *d = diag.clone();
    }
    let conn = open_or_create(&path)?;
    let session_id = insert_session(&conn)?;
    SESSION_ID.store(session_id, Ordering::Release);
    EVENTS_EMITTED.store(0, Ordering::Relaxed);
    EVENTS_WRITTEN.store(0, Ordering::Relaxed);
    EVENTS_DROPPED.store(0, Ordering::Relaxed);

    clear_pending_recovery();
    #[cfg(test)]
    reset_recovery_test_gate();
    let (ctrl_tx, ctrl_rx) = bounded::<ControlMsg>(64);
    let writer_path = path.clone();
    WRITER_ACTIVE.store(true, Ordering::Release);
    let thread = thread::Builder::new()
        .name("db-writer".into())
        .spawn(move || {
            crate::perf::register_thread("db-writer");
            writer_loop(writer_path, conn, session_id, diag, ctrl_rx);
        })?;
    *guard = Some(LiveDbHandle {
        path,
        ctrl_tx,
        thread: Some(thread),
    });
    Ok(session_id)
}

/// Update the live diagnostics config (hot reload / tray toggle).
pub fn update_live_diag(diag: DiagnosticsConfig) {
    if let Ok(mut d) = live_diag_lock().lock() {
        *d = diag.clone();
    }
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let _ = tx.send(ControlMsg::UpdateDiag(diag));
    }
}

/// Record a Win+W note or watchdog stall incident, pinning `[T - pre_window, T + post_window]`.
pub fn record_incident(req: IncidentRequest) -> std::result::Result<i64, String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::RecordIncident {
            req,
            reply: reply_tx,
        })
        .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| format!("db-writer timeout recording incident: {e}"))?;
    }
    // Fallback if called outside daemon writer (e.g. unit test or standalone CLI).
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    let mut conn = open_or_create(&path).map_err(|e| e.to_string())?;
    let session_id = insert_session(&conn).map_err(|e| e.to_string())?;
    let diag = current_diag();
    let (id, _) = insert_incident_and_pin(&mut conn, session_id, &diag, &req)?;
    Ok(id)
}

/// Export the live daemon's SQLite database online (`VACUUM INTO`), or fallback offline.
pub fn export_live(dest: PathBuf) -> std::result::Result<(), String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::Export {
            dest,
            reply: reply_tx,
        })
        .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|e| format!("db export timed out: {e}"))?;
    }
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    export_db_file(&path, &dest)
}

/// Import and replace the active database safely (closes live connection, swaps, reopens).
pub fn import_live(src: PathBuf) -> std::result::Result<(), String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::Import {
            src,
            reply: reply_tx,
        })
        .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|e| format!("db import timed out: {e}"))?;
    }
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    import_db_file_offline(&path, &src)
}

pub fn prune_live() -> std::result::Result<PruneStats, String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::Prune { reply: reply_tx })
            .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|e| format!("db prune timed out: {e}"))?;
    }
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    let mut conn = open_or_create(&path).map_err(|e| e.to_string())?;
    let diag = current_diag();
    prune_unpinned(&mut conn, &path, crate::perf::qpc_us(), &diag, true)
}

pub fn delete_note_offline(
    path: &Path,
    note_id: i64,
) -> std::result::Result<DeleteNotesStats, String> {
    let mut conn = open_or_create(path).map_err(|e| e.to_string())?;
    let (stats, _) = delete_note_conn(&mut conn, note_id)?;
    Ok(stats)
}

pub fn delete_all_notes_offline(path: &Path) -> std::result::Result<DeleteNotesStats, String> {
    let mut conn = open_or_create(path).map_err(|e| e.to_string())?;
    let (stats, _) = delete_all_notes_conn(&mut conn)?;
    Ok(stats)
}

pub fn delete_note_live(note_id: i64) -> std::result::Result<DeleteNotesStats, String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::DeleteNote {
            note_id,
            reply: reply_tx,
        })
        .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|e| format!("db delete-note timed out: {e}"))?;
    }
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    delete_note_offline(&path, note_id)
}

pub fn delete_all_notes_live() -> std::result::Result<DeleteNotesStats, String> {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        tx.send(ControlMsg::DeleteAllNotes { reply: reply_tx })
            .map_err(|e| format!("db-writer channel closed: {e}"))?;
        return reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|e| format!("db clear-notes timed out: {e}"))?;
    }
    let path = resolve_db_path().map_err(|e| e.to_string())?;
    delete_all_notes_offline(&path)
}

#[cfg(test)]
pub fn flush_live() {
    let tx = LIVE_HANDLE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.ctrl_tx.clone()));
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = bounded(1);
        if tx.send(ControlMsg::Flush { reply: reply_tx }).is_ok() {
            let _ = reply_rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

pub fn stop_live_writer(exit_reason: &str) {
    let handle = LIVE_HANDLE.lock().ok().and_then(|mut g| g.take());
    WRITER_ACTIVE.store(false, Ordering::Release);
    clear_pending_recovery();
    #[cfg(test)]
    reset_recovery_test_gate();
    if let Some(mut h) = handle {
        let (reply_tx, reply_rx) = bounded(1);
        let _ = h.ctrl_tx.send(ControlMsg::Shutdown {
            exit_reason: exit_reason.to_string(),
            reply: reply_tx,
        });
        let _ = reply_rx.recv_timeout(Duration::from_secs(5));
        if let Some(jh) = h.thread.take() {
            let _ = jh.join();
        }
    }
    SESSION_ID.store(0, Ordering::Release);
}

fn insert_session(conn: &Connection) -> Result<i64> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let elevated = is_process_elevated(0).unwrap_or(false);
    let os_build = os_build_string();
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .ok();
    let monitor_count =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(80) as i64 };
    let dark_mode = if crate::theme::system_is_dark() {
        1i64
    } else {
        0i64
    };
    let reduced_motion = if crate::win32::os_animations_enabled() {
        0i64
    } else {
        1i64
    };
    conn.execute(
        "INSERT INTO sessions
         (pid, instance, exe_path, working_dir, app_version, is_installed, is_elevated,
          os_build, cpu_cores, monitor_count, dark_mode, reduced_motion,
          qpc_frequency, started_at_ms, started_qpc_us)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            std::process::id() as i64,
            crate::instance(),
            exe,
            cwd,
            APP_VERSION,
            if crate::install::running_is_installed() {
                1
            } else {
                0
            },
            if elevated { 1 } else { 0 },
            os_build,
            cpu_cores,
            monitor_count,
            dark_mode,
            reduced_motion,
            crate::perf::qpc_frequency(),
            now_unix_ms(),
            crate::perf::qpc_us(),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn finalize_session(conn: &Connection, session_id: i64, exit_reason: &str) {
    let _ = conn.execute(
        "UPDATE sessions
         SET ended_at_ms = ?1, ended_qpc_us = ?2, exit_reason = ?3,
             obs_emitted = ?4, obs_written = ?5, obs_dropped = ?6
         WHERE id = ?7",
        params![
            now_unix_ms(),
            crate::perf::qpc_us(),
            exit_reason,
            EVENTS_EMITTED.load(Ordering::Relaxed) as i64,
            EVENTS_WRITTEN.load(Ordering::Relaxed) as i64,
            EVENTS_DROPPED.load(Ordering::Relaxed) as i64,
            session_id
        ],
    );
    let _ = conn.execute(
        "UPDATE incidents SET status = 'interrupted'
         WHERE session_id = ?1 AND status = 'capturing_post'",
        params![session_id],
    );
}

struct ActiveWindow {
    incident_id: i64,
    start_qpc_us: i64,
    end_qpc_us: i64,
}

fn writer_loop(
    path: PathBuf,
    mut conn: Connection,
    mut session_id: i64,
    mut diag: DiagnosticsConfig,
    ctrl_rx: Receiver<ControlMsg>,
) {
    let mut active_windows: Vec<ActiveWindow> = Vec::new();
    let mut keyframe_row_ids: std::collections::HashMap<(i64, i64), i64> =
        std::collections::HashMap::new();
    let mut last_prune = Instant::now();
    let mut batch: Vec<DbEvent> = Vec::with_capacity(512);

    loop {
        match ctrl_rx.recv_timeout(Duration::from_millis(BATCH_INTERVAL_MS)) {
            Ok(ControlMsg::UpdateDiag(new_diag)) => {
                diag = new_diag;
            }
            Ok(ControlMsg::RecordIncident { req, reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let res = insert_incident_and_pin(&mut conn, session_id, &diag, &req);
                match res {
                    Ok((id, maybe_win)) => {
                        if let Some(w) = maybe_win {
                            active_windows.push(w);
                        }
                        let _ = reply.send(Ok(id));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Ok(ControlMsg::Export { dest, reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let res = export_connection(&conn, &dest);
                let _ = reply.send(res);
            }
            Ok(ControlMsg::Import { src, reply }) => {
                drain_batch(&mut batch);
                batch.clear();
                if let Err(e) = validate_import_db(&src) {
                    let _ = reply.send(Err(e));
                    continue;
                }
                finalize_session(&conn, session_id, "db_import");
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                drop(conn);
                let swap_res = replace_db_file_offline(&path, &src);
                match open_or_create(&path) {
                    Ok(new_conn) => {
                        conn = new_conn;
                        keyframe_row_ids.clear();
                        active_windows.clear();
                        if let Ok(new_sid) = insert_session(&conn) {
                            session_id = new_sid;
                            SESSION_ID.store(session_id, Ordering::Release);
                        }
                        if let Ok(cfg) = load_config_toml(&conn) {
                            diag = DiagnosticsConfig::from_toml(&cfg);
                            if let Ok(mut d) = live_diag_lock().lock() {
                                *d = diag.clone();
                            }
                        }
                        let _ = reply.send(swap_res);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(format!("reopen after import failed: {e}")));
                        return;
                    }
                }
            }
            Ok(ControlMsg::Prune { reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let res = prune_unpinned(&mut conn, &path, crate::perf::qpc_us(), &diag, true);
                let _ = reply.send(res);
            }
            Ok(ControlMsg::DeleteNote { note_id, reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let res = delete_note_conn(&mut conn, note_id).map(|(stats, del_inc)| {
                    if let Some(inc_id) = del_inc {
                        active_windows.retain(|w| w.incident_id != inc_id);
                    }
                    if stats.unpinned_rows > 0 {
                        let _ =
                            prune_unpinned(&mut conn, &path, crate::perf::qpc_us(), &diag, false);
                    }
                    stats
                });
                let _ = reply.send(res);
            }
            Ok(ControlMsg::DeleteAllNotes { reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let res = delete_all_notes_conn(&mut conn).map(|(stats, del_incs)| {
                    if !del_incs.is_empty() {
                        active_windows.retain(|w| !del_incs.contains(&w.incident_id));
                    }
                    if stats.unpinned_rows > 0 {
                        let _ =
                            prune_unpinned(&mut conn, &path, crate::perf::qpc_us(), &diag, false);
                    }
                    stats
                });
                let _ = reply.send(res);
            }
            Ok(ControlMsg::ReplaceRecovery { entries, reply }) => {
                #[cfg(test)]
                {
                    RECOVERY_WRITES_STARTED.fetch_add(1, Ordering::Relaxed);
                    recovery_test_gate_wait();
                }
                let res = recovery_replace_all_conn(&mut conn, &entries).map_err(|e| e.to_string());
                let _ = reply.send(res);
            }
            #[cfg(test)]
            Ok(ControlMsg::Flush { reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                let _ = reply.send(());
            }
            Ok(ControlMsg::Shutdown { exit_reason, reply }) => {
                drain_batch(&mut batch);
                if !batch.is_empty() {
                    let _ = flush_batch(
                        &mut conn,
                        session_id,
                        &active_windows,
                        &mut keyframe_row_ids,
                        &mut batch,
                    );
                }
                finalize_session(&conn, session_id, &exit_reason);
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                let _ = reply.send(());
                return;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                finalize_session(&conn, session_id, "disconnected");
                return;
            }
        }

        drain_batch(&mut batch);
        if !batch.is_empty() {
            let _ = flush_batch(
                &mut conn,
                session_id,
                &active_windows,
                &mut keyframe_row_ids,
                &mut batch,
            );
        }

        // Complete any post-trigger capture windows whose end timestamp has passed.
        let now_qpc = crate::perf::qpc_us();
        if !active_windows.is_empty() {
            let mut completed = Vec::new();
            active_windows.retain(|w| {
                if now_qpc >= w.end_qpc_us {
                    completed.push(w.incident_id);
                    false
                } else {
                    true
                }
            });
            for id in completed {
                let _ = conn.execute(
                    "UPDATE incidents SET status = 'complete' WHERE id = ?1",
                    params![id],
                );
                let _ = pin_referenced_keyframes(&conn);
            }
        }

        // Periodic rolling retention prune.
        if last_prune.elapsed() >= Duration::from_secs(PRUNE_INTERVAL_SECS) {
            last_prune = Instant::now();
            let _ = prune_unpinned(&mut conn, &path, now_qpc, &diag, false);
            // Keep keyframe lookup map bounded.
            if keyframe_row_ids.len() > 2048 {
                keyframe_row_ids.clear();
            }
        }
    }
}

fn drain_batch(batch: &mut Vec<DbEvent>) {
    while batch.len() < 4096 {
        match event_queue().pop() {
            Some(ev) => batch.push(ev),
            None => break,
        }
    }
}

fn is_pinned(qpc_us: i64, windows: &[ActiveWindow]) -> i64 {
    if windows
        .iter()
        .any(|w| qpc_us >= w.start_qpc_us && qpc_us <= w.end_qpc_us)
    {
        1
    } else {
        0
    }
}

fn flush_batch(
    conn: &mut Connection,
    session_id: i64,
    windows: &[ActiveWindow],
    keyframe_row_ids: &mut std::collections::HashMap<(i64, i64), i64>,
    batch: &mut Vec<DbEvent>,
) -> rusqlite::Result<()> {
    let count = batch.len() as u64;
    let tx = conn.transaction()?;
    {
        let mut st_trace = tx.prepare_cached(
            "INSERT INTO traces(session_id, qpc_us, tid, level, category, message, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut st_span = tx.prepare_cached(
            "INSERT INTO spans(session_id, qpc_us, dur_us, name, cat, tid, arg, render_frame_id, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut st_mark = tx.prepare_cached(
            "INSERT INTO marks(session_id, qpc_us, name, cat, tid, detail, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut st_counters = tx.prepare_cached(
            "INSERT INTO counters(session_id, qpc_us, cpu_pct, ram_bytes, gdi_objs, user_objs, handles,
               gpu_draw_us, gpu_engine_pct, vram_bytes, dwm_fps, refresh_hz, sample_json, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        let mut st_ft = tx.prepare_cached(
            "INSERT INTO frame_telemetry(session_id, qpc_us, input_to_present_us, render_us, interval_us,
               placement_us, thumbnail_us, retries, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut st_rf = tx.prepare_cached(
            "INSERT OR REPLACE INTO render_frames(session_id, frame_id, qpc_us, start_qpc_us, flushed_qpc_us,
               scene_epoch, dwm_frame, dwm_refresh, dwm_compose_qpc_us, dwm_missed, dwm_dropped,
               holes_age_us, retries, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        let mut st_placed = tx.prepare_cached(
            "INSERT INTO render_placed(session_id, frame_id, hwnd, x, y, w, h)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut st_proxy = tx.prepare_cached(
            "INSERT INTO render_proxies(session_id, frame_id, hwnd, x, y, w, h, sx, sy, kind)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut st_hole = tx.prepare_cached(
            "INSERT INTO render_holes(session_id, frame_id, x, y, w, h)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut st_border = tx.prepare_cached(
            "INSERT INTO render_borders(session_id, frame_id, x, y, w, h, clip_x, clip_y, clip_w, clip_h,
               color_rgb, solid_w_px, radius_px)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        let mut st_vmon = tx.prepare_cached(
            "INSERT OR REPLACE INTO video_monitors(session_id, monitor_index, device_name, x, y, w, h,
               rotation, refresh_hz, dpi, is_primary)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut st_vframe = tx.prepare_cached(
            "INSERT OR REPLACE INTO video_frames(session_id, monitor_index, seq, qpc_us, present_qpc_us,
               accumulated_frames, width, height, stride, pixel_format, codec, is_keyframe, keyframe_id,
               dirty_rects_json, raw_size, payload, pinned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        )?;

        for ev in batch.drain(..) {
            match ev {
                DbEvent::Trace {
                    qpc_us,
                    tid,
                    level,
                    category,
                    message,
                } => {
                    st_trace.execute(params![
                        session_id,
                        qpc_us,
                        tid as i64,
                        level,
                        category,
                        message,
                        is_pinned(qpc_us, windows)
                    ])?;
                }
                DbEvent::Span {
                    qpc_us,
                    dur_us,
                    name,
                    cat,
                    tid,
                    arg,
                    render_frame_id,
                } => {
                    st_span.execute(params![
                        session_id,
                        qpc_us,
                        dur_us as i64,
                        name,
                        cat,
                        tid as i64,
                        arg as i64,
                        render_frame_id as i64,
                        is_pinned(qpc_us, windows)
                    ])?;
                }
                DbEvent::Mark {
                    qpc_us,
                    name,
                    cat,
                    tid,
                    detail,
                } => {
                    st_mark.execute(params![
                        session_id,
                        qpc_us,
                        name,
                        cat,
                        tid as i64,
                        detail,
                        is_pinned(qpc_us, windows)
                    ])?;
                }
                DbEvent::Counters {
                    qpc_us,
                    cpu_pct,
                    ram_bytes,
                    gdi_objs,
                    user_objs,
                    handles,
                    gpu_draw_us,
                    gpu_engine_pct,
                    vram_bytes,
                    dwm_fps,
                    refresh_hz,
                    sample_json,
                } => {
                    st_counters.execute(params![
                        session_id,
                        qpc_us,
                        cpu_pct,
                        ram_bytes,
                        gdi_objs,
                        user_objs,
                        handles,
                        gpu_draw_us,
                        gpu_engine_pct,
                        vram_bytes,
                        dwm_fps,
                        refresh_hz,
                        sample_json,
                        is_pinned(qpc_us, windows)
                    ])?;
                }
                DbEvent::FrameTelemetry {
                    qpc_us,
                    input_to_present_us,
                    render_us,
                    interval_us,
                    placement_us,
                    thumbnail_us,
                    retries,
                } => {
                    st_ft.execute(params![
                        session_id,
                        qpc_us,
                        input_to_present_us.map(|v| v as i64),
                        render_us as i64,
                        interval_us as i64,
                        placement_us as i64,
                        thumbnail_us as i64,
                        retries as i64,
                        is_pinned(qpc_us, windows)
                    ])?;
                }
                DbEvent::RenderFrame(f) => {
                    let fid = f.frame as i64;
                    st_rf.execute(params![
                        session_id,
                        fid,
                        f.t,
                        f.start,
                        f.flushed,
                        f.scene_epoch as i64,
                        f.dwm_frame as i64,
                        f.dwm_refresh as i64,
                        f.dwm_compose_qpc_us,
                        f.dwm_missed as i64,
                        f.dwm_dropped as i64,
                        f.holes_age_us,
                        f.retries as i64,
                        is_pinned(f.t, windows)
                    ])?;
                    for (hwnd, x, y, w, h) in f.placed {
                        st_placed.execute(params![session_id, fid, hwnd as i64, x, y, w, h])?;
                    }
                    for (hwnd, x, y, w, h, sx, sy, kind) in f.proxies {
                        st_proxy.execute(params![
                            session_id,
                            fid,
                            hwnd as i64,
                            x,
                            y,
                            w,
                            h,
                            sx,
                            sy,
                            kind as i64
                        ])?;
                    }
                    for (x, y, w, h) in f.holes {
                        st_hole.execute(params![session_id, fid, x, y, w, h])?;
                    }
                    for (x, y, w, h, cx, cy, cw, ch, col, sw, rad) in f.borders {
                        st_border.execute(params![
                            session_id, fid, x, y, w, h, cx, cy, cw, ch, col as i64, sw as i64,
                            rad as i64
                        ])?;
                    }
                }
                DbEvent::VideoMonitor(m) => {
                    st_vmon.execute(params![
                        session_id,
                        m.monitor_index,
                        m.device_name,
                        m.x,
                        m.y,
                        m.w,
                        m.h,
                        m.rotation,
                        m.refresh_hz,
                        m.dpi,
                        if m.is_primary { 1 } else { 0 }
                    ])?;
                }
                DbEvent::VideoFrame(vf) => {
                    let kf_id = vf
                        .keyframe_seq
                        .and_then(|seq| keyframe_row_ids.get(&(vf.monitor_index, seq)).copied());
                    st_vframe.execute(params![
                        session_id,
                        vf.monitor_index,
                        vf.seq,
                        vf.qpc_us,
                        vf.present_qpc_us,
                        vf.accumulated_frames,
                        vf.width as i64,
                        vf.height as i64,
                        vf.stride as i64,
                        vf.pixel_format,
                        vf.codec,
                        if vf.is_keyframe { 1 } else { 0 },
                        kf_id,
                        vf.dirty_rects_json,
                        vf.raw_size,
                        vf.payload,
                        is_pinned(vf.qpc_us, windows)
                    ])?;
                    if vf.is_keyframe {
                        let row_id = tx.last_insert_rowid();
                        keyframe_row_ids.insert((vf.monitor_index, vf.seq), row_id);
                    }
                }
                DbEvent::WindowSeen(w) => {
                    let mut st_win = tx.prepare_cached(
                        "INSERT INTO windows_seen
                         (session_id, hwnd, pid, process_name, exe_path, window_class, title, is_elevated,
                          is_cloaked, dpi, style, ex_style, min_w, min_h, max_w, max_h, rule_action,
                          first_seen_qpc, last_seen_qpc)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)
                         ON CONFLICT(session_id, hwnd) DO UPDATE SET
                           pid = excluded.pid,
                           process_name = COALESCE(NULLIF(excluded.process_name, ''), windows_seen.process_name),
                           exe_path = COALESCE(NULLIF(excluded.exe_path, ''), windows_seen.exe_path),
                           window_class = COALESCE(NULLIF(excluded.window_class, ''), windows_seen.window_class),
                           title = COALESCE(NULLIF(excluded.title, ''), windows_seen.title),
                           is_elevated = COALESCE(excluded.is_elevated, windows_seen.is_elevated),
                           is_cloaked = excluded.is_cloaked,
                           dpi = COALESCE(excluded.dpi, windows_seen.dpi),
                           style = COALESCE(excluded.style, windows_seen.style),
                           ex_style = COALESCE(excluded.ex_style, windows_seen.ex_style),
                           min_w = COALESCE(excluded.min_w, windows_seen.min_w),
                           min_h = COALESCE(excluded.min_h, windows_seen.min_h),
                           max_w = COALESCE(excluded.max_w, windows_seen.max_w),
                           max_h = COALESCE(excluded.max_h, windows_seen.max_h),
                           rule_action = COALESCE(excluded.rule_action, windows_seen.rule_action),
                           last_seen_qpc = excluded.last_seen_qpc",
                    )?;
                    st_win.execute(params![
                        session_id,
                        w.hwnd as i64,
                        w.pid as i64,
                        w.process_name,
                        w.exe_path,
                        w.window_class,
                        w.title,
                        w.is_elevated.map(|b| if b { 1 } else { 0 }),
                        if w.is_cloaked { 1 } else { 0 },
                        w.dpi.map(|v| v as i64),
                        w.style.map(|v| v as i64),
                        w.ex_style.map(|v| v as i64),
                        w.min_w,
                        w.min_h,
                        w.max_w,
                        w.max_h,
                        w.rule_action,
                        w.qpc_us,
                    ])?;
                }
                DbEvent::Screen(sc) => {
                    let mut st_sc = tx.prepare_cached(
                        "INSERT OR REPLACE INTO screens
                         (session_id, monitor_index, qpc_us, device_name, x, y, w, h,
                          work_x, work_y, work_w, work_h, dpi, scale_pct, refresh_hz,
                          orientation, is_primary, taskbar_edge, taskbar_px, park_edge)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                    )?;
                    st_sc.execute(params![
                        session_id,
                        sc.monitor_index,
                        sc.qpc_us,
                        sc.device_name,
                        sc.x,
                        sc.y,
                        sc.w,
                        sc.h,
                        sc.work_x,
                        sc.work_y,
                        sc.work_w,
                        sc.work_h,
                        sc.dpi as i64,
                        sc.scale_pct as i64,
                        sc.refresh_hz,
                        sc.orientation,
                        if sc.is_primary { 1 } else { 0 },
                        sc.taskbar_edge,
                        sc.taskbar_px,
                        sc.park_edge,
                    ])?;
                }
                DbEvent::Exception(ex) => {
                    insert_exception_row(&tx, Some(session_id), &ex)?;
                }
                DbEvent::Finding(f) => {
                    let hwnd_i64 = f.window_hwnd.map(|h| h as i64);
                    let coalesce_after = f.qpc_us.saturating_sub(5_000_000);
                    let existing_id: Option<i64> = {
                        let mut st_find = tx.prepare_cached(
                            "SELECT id FROM verification_findings
                             WHERE session_id = ?1 AND rule_code = ?2
                               AND ((?3 IS NULL AND window_hwnd IS NULL) OR window_hwnd = ?3)
                               AND status = 'open'
                               AND last_qpc_us >= ?4
                             ORDER BY id DESC LIMIT 1",
                        )?;
                        st_find
                            .query_row(
                                params![session_id, f.rule_code, hwnd_i64, coalesce_after],
                                |r| r.get(0),
                            )
                            .optional()?
                    };
                    if let Some(fid) = existing_id {
                        let mut st_up = tx.prepare_cached(
                            "UPDATE verification_findings
                             SET occurrences = occurrences + 1,
                                 last_qpc_us = ?1,
                                 detail = ?2,
                                 actual_rect_json = COALESCE(?3, actual_rect_json),
                                 incident_id = COALESCE(incident_id, ?4)
                             WHERE id = ?5",
                        )?;
                        st_up.execute(params![
                            f.qpc_us,
                            f.detail,
                            f.actual_rect_json,
                            f.incident_id,
                            fid
                        ])?;
                    } else {
                        let mut st_ins = tx.prepare_cached(
                            "INSERT INTO verification_findings
                             (session_id, monitor_index, seq, present_qpc_us, kind, severity, layer,
                              effort_level, rule_code, window_hwnd, process_name, expected_rect_json,
                              actual_rect_json, detail, incident_id, occurrences, first_qpc_us,
                              last_qpc_us, status)
                             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 1, ?4, ?4, 'open')",
                        )?;
                        st_ins.execute(params![
                            session_id,
                            f.monitor_index,
                            f.seq,
                            f.qpc_us,
                            f.rule_code,
                            f.severity,
                            f.layer,
                            f.effort_level,
                            f.rule_code,
                            hwnd_i64,
                            f.process_name,
                            f.expected_rect_json,
                            f.actual_rect_json,
                            f.detail,
                            f.incident_id,
                        ])?;
                    }
                }
            }
        }
    }
    tx.commit()?;
    EVENTS_WRITTEN.fetch_add(count, Ordering::Relaxed);
    Ok(())
}

fn insert_incident_and_pin(
    conn: &mut Connection,
    session_id: i64,
    diag: &DiagnosticsConfig,
    req: &IncidentRequest,
) -> std::result::Result<(i64, Option<ActiveWindow>), String> {
    let pre_us = (diag.pre_window_sec as i64) * 1_000_000;
    let post_us = if diag.eff_continuous() {
        (diag.post_window_sec as i64) * 1_000_000
    } else {
        0
    };
    let start_us = req.trigger_qpc_us.saturating_sub(pre_us);
    let end_us = req.trigger_qpc_us.saturating_add(post_us);
    let status = if post_us > 0 {
        "capturing_post"
    } else {
        "complete"
    };
    let now = now_unix_ms();
    let exe_path = current_exe_path();

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO incidents
         (session_id, kind, slug, app_version, build_commit, exe_path,
          created_at_ms, trigger_qpc_us, window_start_qpc_us, window_end_qpc_us,
          status, state_json, perf_json, screenshot_png, screenshot_w, screenshot_h,
          thread_name, stall_ms, stall_span)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            session_id,
            req.kind,
            req.slug,
            APP_VERSION,
            BUILD_COMMIT,
            exe_path.as_deref(),
            now,
            req.trigger_qpc_us,
            start_us,
            end_us,
            status,
            req.state_json,
            req.perf_json,
            req.screenshot_png,
            req.screenshot_w.map(|v| v as i64),
            req.screenshot_h.map(|v| v as i64),
            req.thread_name,
            req.stall_ms,
            req.stall_span
        ],
    )
    .map_err(|e| e.to_string())?;
    let incident_id = tx.last_insert_rowid();

    if let Some(note_text) = &req.note_text {
        tx.execute(
            "INSERT INTO notes(session_id, incident_id, created_at_ms, trigger_qpc_us, slug, text,
                              app_version, build_commit, exe_path)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                session_id,
                incident_id,
                now,
                req.trigger_qpc_us,
                req.slug,
                note_text,
                APP_VERSION,
                BUILD_COMMIT,
                exe_path.as_deref()
            ],
        )
        .map_err(|e| e.to_string())?;
    }

    // Immediately pin all pre-window evidence in `[start_us, trigger_qpc_us]`.
    for table in [
        "traces",
        "spans",
        "marks",
        "counters",
        "frame_telemetry",
        "render_frames",
        "video_frames",
    ] {
        let sql = format!(
            "UPDATE {table} SET pinned = 1
             WHERE session_id = ?1 AND pinned = 0 AND qpc_us BETWEEN ?2 AND ?3"
        );
        tx.execute(&sql, params![session_id, start_us, end_us])
            .map_err(|e| e.to_string())?;
    }

    // Pin any keyframes referenced by pinned delta frames so every pinned clip decodes cleanly.
    tx.execute(
        "UPDATE video_frames SET pinned = 1
         WHERE pinned = 0 AND id IN (
           SELECT DISTINCT keyframe_id FROM video_frames
           WHERE pinned = 1 AND keyframe_id IS NOT NULL
         )",
        [],
    )
    .map_err(|e| e.to_string())?;

    tx.commit().map_err(|e| e.to_string())?;

    let win = if post_us > 0 {
        Some(ActiveWindow {
            incident_id,
            start_qpc_us: start_us,
            end_qpc_us: end_us,
        })
    } else {
        None
    };
    Ok((incident_id, win))
}

fn pin_referenced_keyframes(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE video_frames SET pinned = 1
         WHERE pinned = 0 AND id IN (
           SELECT DISTINCT keyframe_id FROM video_frames
           WHERE pinned = 1 AND keyframe_id IS NOT NULL
         )",
        [],
    )
}

/// Delete unpinned rolling rows of \`table\` older than \`cutoff\` (QPC µs); returns the number of rows deleted.
fn delete_unpinned_before(conn: &Connection, table: &str, cutoff: i64) -> usize {
    conn.execute(
        &format!("DELETE FROM {table} WHERE pinned = 0 AND qpc_us < ?1"),
        params![cutoff],
    )
    .unwrap_or(0)
}

fn prune_unpinned(
    conn: &mut Connection,
    _path: &Path,
    now_qpc_us: i64,
    diag: &DiagnosticsConfig,
    force_all_unpinned: bool,
) -> std::result::Result<PruneStats, String> {
    let mut stats = PruneStats::default();
    // Rolling logs rotate, but the last MIN_RETAIN_SECS (10 minutes) always stay, whatever the size budget says. In
    // continuous mode the Win+W pre-window also needs its 5-second cushion above pre_window_sec (the setting can be
    // raised above 10 minutes).
    let keep_secs = if force_all_unpinned {
        0
    } else if diag.eff_continuous() {
        MIN_RETAIN_SECS.max(diag.pre_window_sec + 5)
    } else {
        MIN_RETAIN_SECS
    };
    let cutoff = now_qpc_us.saturating_sub((keep_secs as i64) * 1_000_000);

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    if force_all_unpinned {
        stats.traces_deleted = tx
            .execute("DELETE FROM traces WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.spans_deleted = tx
            .execute("DELETE FROM spans WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.marks_deleted = tx
            .execute("DELETE FROM marks WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.counters_deleted = tx
            .execute("DELETE FROM counters WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.telemetry_deleted = tx
            .execute("DELETE FROM frame_telemetry WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.render_frames_deleted = tx
            .execute("DELETE FROM render_frames WHERE pinned = 0", [])
            .unwrap_or(0);
        stats.video_frames_deleted = tx
            .execute("DELETE FROM video_frames WHERE pinned = 0", [])
            .unwrap_or(0);
    } else {
        stats.traces_deleted = delete_unpinned_before(&tx, "traces", cutoff);
        stats.spans_deleted = delete_unpinned_before(&tx, "spans", cutoff);
        stats.marks_deleted = delete_unpinned_before(&tx, "marks", cutoff);
        stats.counters_deleted = delete_unpinned_before(&tx, "counters", cutoff);
        stats.telemetry_deleted = delete_unpinned_before(&tx, "frame_telemetry", cutoff);
        stats.render_frames_deleted = delete_unpinned_before(&tx, "render_frames", cutoff);
        stats.video_frames_deleted = delete_unpinned_before(&tx, "video_frames", cutoff);
    }
    tx.commit().map_err(|e| e.to_string())?;

    // Size rotation: when the database is over its budget (`max_db_mb`, 2 GB by default), delete the oldest
    // unpinned evidence that is older than the 10-minute floor, largest evidence first, in batches, until the
    // database is back under budget or nothing eligible is left. The floor always wins: recent logs are never
    // rotated out to meet the budget, and pinned evidence (notes, stalls, flags) is never deleted here.
    if !force_all_unpinned {
        rotate_unpinned_to_budget(conn, now_qpc_us, diag.max_db_mb, &mut stats);
    }

    let total = stats.traces_deleted
        + stats.spans_deleted
        + stats.marks_deleted
        + stats.counters_deleted
        + stats.telemetry_deleted
        + stats.render_frames_deleted
        + stats.video_frames_deleted;
    if total > 0 || force_all_unpinned {
        let _ = reclaim_free_pages(conn, 1_024);
    }
    Ok(stats)
}

/// Logical size of the database (page count times page size): shrinks as incremental_vacuum releases free pages, so
/// rotation makes progress without waiting for a full VACUUM or a checkpoint of the WAL.
fn db_logical_bytes(conn: &Connection) -> u64 {
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap_or(0);
    let size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap_or(0);
    (pages.max(0) as u64).saturating_mul(size.max(0) as u64)
}

/// Bytes of live data in the database: total page bytes minus the free (deleted) pages SQLite can reuse.
fn db_live_bytes(conn: &Connection) -> u64 {
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap_or(0);
    let free: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    let size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap_or(0);
    (pages.max(0) - free.max(0)).max(0) as u64 * size.max(0) as u64
}

/// Reclaim free pages so the database file shrinks. `PRAGMA incremental_vacuum(N)` yields one row per freed page,
/// so every row must be stepped (a plain `execute` frees one page only). A database created before `auto_vacuum` was
/// enabled in the schema is converted once with `VACUUM`, after which incremental vacuum works. Returns true when
/// pages were reclaimed.
fn reclaim_free_pages(conn: &Connection, limit: i64) -> bool {
    let auto: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap_or(0);
    if auto != 2 {
        return conn
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .is_ok();
    }
    let Ok(mut st) = conn.prepare(&format!("PRAGMA incremental_vacuum({limit})")) else {
        return false;
    };
    let Ok(mut rows) = st.query([]) else {
        return false;
    };
    let mut freed = 0usize;
    while let Ok(Some(_)) = rows.next() {
        freed += 1;
    }
    freed > 0
}

/// Rotate the rolling evidence of `planor.db` down to the `max_db_mb` budget: delete the oldest unpinned rows older
/// than `MIN_RETAIN_SECS`, biggest evidence tables first (embedded video frames, render frames, traces, then the
/// small telemetry tables), one batch per table per round, vacuuming freed pages after each round. Stops when the
/// database is within budget or when no unpinned row older than the floor is left.
fn rotate_unpinned_to_budget(
    conn: &mut Connection,
    now_qpc_us: i64,
    max_db_mb: u64,
    stats: &mut PruneStats,
) {
    let cap = max_db_mb.saturating_mul(1024 * 1024);
    if cap == 0 {
        return;
    }
    let floor = now_qpc_us.saturating_sub((MIN_RETAIN_SECS as i64) * 1_000_000);
    // (table, rows per batch): video rows carry up to ~frames of pixels, the rest are small records.
    const BATCHES: [(&str, i64); 7] = [
        ("video_frames", 200),
        ("render_frames", 2_000),
        ("traces", 4_000),
        ("spans", 4_000),
        ("frame_telemetry", 4_000),
        ("counters", 4_000),
        ("marks", 2_000),
    ];
    for _round in 0..64 {
        if db_live_bytes(conn) <= cap {
            break;
        }
        let mut deleted_any = false;
        for (table, batch) in BATCHES {
            let sql = format!(
                "DELETE FROM {table} WHERE rowid IN (
                   SELECT rowid FROM {table}
                   WHERE pinned = 0 AND qpc_us < ?1 ORDER BY qpc_us ASC LIMIT ?2)"
            );
            let n = conn.execute(&sql, params![floor, batch]).unwrap_or(0);
            if n > 0 {
                deleted_any = true;
                match table {
                    "video_frames" => stats.video_frames_deleted += n,
                    "render_frames" => stats.render_frames_deleted += n,
                    "traces" => stats.traces_deleted += n,
                    "spans" => stats.spans_deleted += n,
                    "frame_telemetry" => stats.telemetry_deleted += n,
                    "counters" => stats.counters_deleted += n,
                    "marks" => stats.marks_deleted += n,
                    _ => {}
                }
            }
            if db_live_bytes(conn) <= cap {
                break;
            }
        }
        let _ = reclaim_free_pages(conn, 65_536);
        if !deleted_any {
            break;
        }
    }
    // Reclaim the freed pages so the file also shrinks towards the budget (and convert a legacy database once).
    if db_logical_bytes(conn) > cap && db_live_bytes(conn) <= cap {
        let _ = reclaim_free_pages(conn, 65_536);
    }
}

// -----------------------------------------------------------------------------
// Portable CLI & LLM Inspection Queries (`planor db ...`)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbSummary {
    pub path: String,
    pub size_bytes: u64,
    pub schema_version: i64,
    pub sessions: i64,
    pub notes: i64,
    pub incidents: i64,
    pub traces: i64,
    pub spans: i64,
    pub marks: i64,
    pub counters: i64,
    pub render_frames: i64,
    pub video_frames: i64,
    pub video_bytes: i64,
    pub pinned_video_frames: i64,
    pub gesture_recordings: i64,
    pub recent_notes: Vec<serde_json::Value>,
    pub recent_marks: Vec<serde_json::Value>,
    pub top_slow_spans: Vec<serde_json::Value>,
}

pub fn build_summary(path: &Path) -> Result<DbSummary> {
    let conn = open_or_create(path)?;
    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or(0)
    };
    let schema_version: i64 = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(SCHEMA_VERSION);
    let video_bytes: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(payload)), 0) FROM video_frames",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let pinned_video_frames: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM video_frames WHERE pinned = 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut recent_notes = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT id, kind, slug, COALESCE(note_text, ''), status, trace_count, mark_count, render_frame_count, video_frame_count,
                app_version, build_commit
         FROM v_incident_summary ORDER BY created_at_ms DESC LIMIT 8",
    )
        && let Ok(rows) = st.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "kind": r.get::<_, String>(1)?,
                "slug": r.get::<_, String>(2)?,
                "note": r.get::<_, String>(3)?,
                "status": r.get::<_, String>(4)?,
                "traces": r.get::<_, i64>(5)?,
                "marks": r.get::<_, i64>(6)?,
                "render_frames": r.get::<_, i64>(7)?,
                "video_frames": r.get::<_, i64>(8)?,
                "app_version": r.get::<_, Option<String>>(9)?,
                "build_commit": r.get::<_, Option<String>>(10)?,
            }))
        }) {
            for row in rows.flatten() {
                recent_notes.push(row);
            }
        }

    let mut recent_marks = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT qpc_us, name, cat, detail FROM marks
         WHERE name IN ('STALL', 'SLOW', 'INVARIANT', 'JANK', 'NOTE')
         ORDER BY id DESC LIMIT 10",
    ) && let Ok(rows) = st.query_map([], |r| {
        Ok(serde_json::json!({
            "qpc_us": r.get::<_, i64>(0)?,
            "name": r.get::<_, String>(1)?,
            "cat": r.get::<_, String>(2)?,
            "detail": r.get::<_, String>(3)?,
        }))
    }) {
        for row in rows.flatten() {
            recent_marks.push(row);
        }
    }

    let mut top_slow_spans = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT name, COUNT(*) AS n, CAST(AVG(dur_us) AS INTEGER) AS avg_us, MAX(dur_us) AS max_us
         FROM spans GROUP BY name ORDER BY max_us DESC LIMIT 8",
    ) && let Ok(rows) = st.query_map([], |r| {
        Ok(serde_json::json!({
            "name": r.get::<_, String>(0)?,
            "count": r.get::<_, i64>(1)?,
            "avg_us": r.get::<_, i64>(2)?,
            "max_us": r.get::<_, i64>(3)?,
        }))
    }) {
        for row in rows.flatten() {
            top_slow_spans.push(row);
        }
    }

    Ok(DbSummary {
        path: path.to_string_lossy().to_string(),
        size_bytes,
        schema_version,
        sessions: count("sessions"),
        notes: count("notes"),
        incidents: count("incidents"),
        traces: count("traces"),
        spans: count("spans"),
        marks: count("marks"),
        counters: count("counters"),
        render_frames: count("render_frames"),
        video_frames: count("video_frames"),
        video_bytes,
        pinned_video_frames,
        gesture_recordings: count("gesture_recordings"),
        recent_notes,
        recent_marks,
        top_slow_spans,
    })
}

pub fn format_summary_text(s: &DbSummary) -> String {
    let mb = s.size_bytes as f64 / (1024.0 * 1024.0);
    let vmb = s.video_bytes as f64 / (1024.0 * 1024.0);
    let mut out = format!(
        "DB: {} ({:.2} MB, schema v{})\n\
         Counts: sessions={} notes={} incidents={} traces={} spans={} marks={} render_frames={} video_frames={} ({:.2} MB, {} pinned) gestures={}\n",
        s.path,
        mb,
        s.schema_version,
        s.sessions,
        s.notes,
        s.incidents,
        s.traces,
        s.spans,
        s.marks,
        s.render_frames,
        s.video_frames,
        vmb,
        s.pinned_video_frames,
        s.gesture_recordings
    );
    if !s.recent_notes.is_empty() {
        out.push_str("Recent incidents/notes:\n");
        for n in &s.recent_notes {
            out.push_str(&format!(
                "  #{} [{}] {} ({}) v={} ({}) traces={} marks={} rf={} vf={} {}\n",
                n["id"],
                n["kind"].as_str().unwrap_or(""),
                n["slug"].as_str().unwrap_or(""),
                n["status"].as_str().unwrap_or(""),
                n["app_version"].as_str().unwrap_or("?"),
                n["build_commit"].as_str().unwrap_or("?"),
                n["traces"],
                n["marks"],
                n["render_frames"],
                n["video_frames"],
                n["note"].as_str().unwrap_or(""),
            ));
        }
    }
    if !s.recent_marks.is_empty() {
        out.push_str("Recent marks:\n");
        for m in &s.recent_marks {
            out.push_str(&format!(
                "  {} [{}] {}\n",
                m["name"].as_str().unwrap_or(""),
                m["cat"].as_str().unwrap_or(""),
                m["detail"].as_str().unwrap_or("")
            ));
        }
    }
    if !s.top_slow_spans.is_empty() {
        out.push_str("Top spans (by max_us):\n");
        for sp in &s.top_slow_spans {
            out.push_str(&format!(
                "  {} n={} avg={}us max={}us\n",
                sp["name"].as_str().unwrap_or(""),
                sp["count"],
                sp["avg_us"],
                sp["max_us"]
            ));
        }
    }
    out
}

/// List incidents/notes from `v_incident_summary`.
pub fn list_incidents(path: &Path, limit: usize) -> Result<Vec<serde_json::Value>> {
    let conn = open_or_create(path)?;
    let mut st = conn.prepare(
        "SELECT id, session_id, kind, slug, COALESCE(note_text, ''), created_at_ms, status,
                trigger_qpc_us, window_start_qpc_us, window_end_qpc_us, has_screenshot,
                trace_count, mark_count, render_frame_count, video_frame_count
         FROM v_incident_summary
         ORDER BY created_at_ms DESC LIMIT ?1",
    )?;
    let rows = st.query_map(params![limit as i64], |r| {
        Ok(serde_json::json!({
            "id": r.get::<_, i64>(0)?,
            "session_id": r.get::<_, i64>(1)?,
            "kind": r.get::<_, String>(2)?,
            "slug": r.get::<_, String>(3)?,
            "note_text": r.get::<_, String>(4)?,
            "created_at_ms": r.get::<_, i64>(5)?,
            "status": r.get::<_, String>(6)?,
            "trigger_qpc_us": r.get::<_, i64>(7)?,
            "window_start_qpc_us": r.get::<_, i64>(8)?,
            "window_end_qpc_us": r.get::<_, i64>(9)?,
            "has_screenshot": r.get::<_, i64>(10)? != 0,
            "trace_count": r.get::<_, i64>(11)?,
            "mark_count": r.get::<_, i64>(12)?,
            "render_frame_count": r.get::<_, i64>(13)?,
            "video_frame_count": r.get::<_, i64>(14)?,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

const EVIDENCE_TABLES: [&str; 7] = [
    "traces",
    "spans",
    "marks",
    "counters",
    "frame_telemetry",
    "render_frames",
    "video_frames",
];

fn delete_note_conn(
    conn: &mut Connection,
    note_id: i64,
) -> std::result::Result<(DeleteNotesStats, Option<i64>), String> {
    let incident_id: Option<i64> = match conn.query_row(
        "SELECT incident_id FROM notes WHERE id = ?1",
        params![note_id],
        |r| r.get::<_, Option<i64>>(0),
    ) {
        Ok(inc) => inc,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Ok((DeleteNotesStats::default(), None));
        }
        Err(e) => return Err(e.to_string()),
    };

    let mut stats = DeleteNotesStats::default();
    let mut deleted_incident_id = None;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    stats.notes_deleted = tx
        .execute("DELETE FROM notes WHERE id = ?1", params![note_id])
        .map_err(|e| e.to_string())?;

    if let Some(inc_id) = incident_id {
        let other_notes: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM notes WHERE incident_id = ?1",
                params![inc_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if other_notes == 0
            && let Ok((kind, sid, start_us, end_us)) = tx.query_row(
                "SELECT kind, session_id, window_start_qpc_us, window_end_qpc_us
                 FROM incidents WHERE id = ?1",
                params![inc_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            && kind == "note"
        {
            stats.incidents_deleted = tx
                .execute("DELETE FROM incidents WHERE id = ?1", params![inc_id])
                .map_err(|e| e.to_string())?;
            deleted_incident_id = Some(inc_id);
            for table in EVIDENCE_TABLES {
                let sql = format!(
                    "UPDATE {table} SET pinned = 0
                     WHERE session_id = ?1
                       AND pinned = 1
                       AND qpc_us BETWEEN ?2 AND ?3
                       AND NOT EXISTS (
                         SELECT 1 FROM incidents i
                         WHERE i.session_id = {table}.session_id
                           AND {table}.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                       )"
                );
                stats.unpinned_rows += tx
                    .execute(&sql, params![sid, start_us, end_us])
                    .map_err(|e| e.to_string())?;
            }
            let _ = pin_referenced_keyframes(&tx);
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    if stats.notes_deleted > 0 || stats.incidents_deleted > 0 {
        let _ = reclaim_free_pages(conn, 256);
    }
    Ok((stats, deleted_incident_id))
}

fn delete_all_notes_conn(
    conn: &mut Connection,
) -> std::result::Result<(DeleteNotesStats, Vec<i64>), String> {
    let mut stats = DeleteNotesStats::default();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let deleted_incidents: Vec<i64> = {
        let mut st = tx
            .prepare("SELECT id FROM incidents WHERE kind = 'note'")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };
    stats.notes_deleted = tx
        .execute("DELETE FROM notes", [])
        .map_err(|e| e.to_string())?;
    stats.incidents_deleted = tx
        .execute("DELETE FROM incidents WHERE kind = 'note'", [])
        .map_err(|e| e.to_string())?;
    if stats.incidents_deleted > 0 {
        for table in EVIDENCE_TABLES {
            let sql = format!(
                "UPDATE {table} SET pinned = 0
                 WHERE pinned = 1
                   AND NOT EXISTS (
                     SELECT 1 FROM incidents i
                     WHERE i.session_id = {table}.session_id
                       AND {table}.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                   )"
            );
            stats.unpinned_rows += tx.execute(&sql, []).map_err(|e| e.to_string())?;
        }
        let _ = pin_referenced_keyframes(&tx);
    }
    tx.commit().map_err(|e| e.to_string())?;
    if stats.notes_deleted > 0 || stats.incidents_deleted > 0 {
        let _ = reclaim_free_pages(conn, 512);
    }
    Ok((stats, deleted_incidents))
}

/// List saved Win+W notes (newest first) along with the total note count and linked evidence counts.
pub fn list_notes_page(path: &Path, limit: usize) -> Result<NotesPage> {
    let conn = open_or_create(path)?;
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
        .unwrap_or(0);
    let mut st = conn.prepare(
        "SELECT n.id,
                n.session_id,
                n.incident_id,
                n.created_at_ms,
                COALESCE(datetime(n.created_at_ms / 1000, 'unixepoch', 'localtime'), ''),
                n.slug,
                n.text,
                n.status,
                COALESCE(i.screenshot_png IS NOT NULL, 0),
                CASE WHEN i.id IS NULL THEN 0 ELSE (
                    SELECT COUNT(*) FROM traces t
                    WHERE t.session_id = i.session_id
                      AND t.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                ) END,
                CASE WHEN i.id IS NULL THEN 0 ELSE (
                    SELECT COUNT(*) FROM marks m
                    WHERE m.session_id = i.session_id
                      AND m.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                ) END,
                CASE WHEN i.id IS NULL THEN 0 ELSE (
                    SELECT COUNT(*) FROM video_frames vf
                    WHERE vf.session_id = i.session_id
                      AND vf.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                ) END
         FROM notes n
         LEFT JOIN incidents i ON i.id = n.incident_id
         ORDER BY n.created_at_ms DESC, n.id DESC
         LIMIT ?1",
    )?;
    let rows = st.query_map(params![limit as i64], |r| {
        Ok(NoteRow {
            id: r.get(0)?,
            session_id: r.get(1)?,
            incident_id: r.get(2)?,
            created_at_ms: r.get(3)?,
            created_local: r.get(4)?,
            slug: r.get(5)?,
            text: r.get(6)?,
            status: r.get(7)?,
            has_screenshot: r.get::<_, i64>(8)? != 0,
            trace_count: r.get(9)?,
            mark_count: r.get(10)?,
            video_frame_count: r.get(11)?,
        })
    })?;
    let mut notes = Vec::new();
    for row in rows {
        notes.push(row?);
    }
    Ok(NotesPage {
        total: total.max(0) as usize,
        notes,
    })
}

/// Extract an incident's note, screenshot PNG, state/perf JSON, traces, marks, and decoded video frames.
pub fn dump_incident(
    path: &Path,
    incident_id: i64,
    out_dir: &Path,
    decode_frames: bool,
) -> Result<String> {
    let conn = open_or_create(path)?;
    let row = conn
        .query_row(
            "SELECT i.session_id, i.kind, i.slug, COALESCE(n.text, ''), i.created_at_ms, i.status,
                    i.trigger_qpc_us, i.window_start_qpc_us, i.window_end_qpc_us,
                    i.state_json, i.perf_json, i.screenshot_png
             FROM incidents i
             LEFT JOIN notes n ON n.incident_id = i.id
             WHERE i.id = ?1",
            params![incident_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<Vec<u8>>>(11)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| format!("incident #{incident_id} not found"))?;
    let (
        sid,
        kind,
        slug,
        note_text,
        created_ms,
        status,
        trig,
        w_start,
        w_end,
        state_j,
        perf_j,
        shot,
    ) = row;
    fs::create_dir_all(out_dir)?;
    fs::write(
        out_dir.join("incident.txt"),
        format!(
            "id={incident_id}\nsession_id={sid}\nkind={kind}\nslug={slug}\nstatus={status}\ncreated_at_ms={created_ms}\ntrigger_qpc_us={trig}\nwindow=[{w_start}, {w_end}]\nnote={note_text}\n"
        ),
    )?;
    if let Some(s) = state_j {
        fs::write(out_dir.join("state.json"), s)?;
    }
    if let Some(p) = perf_j {
        fs::write(out_dir.join("perf.json"), p)?;
    }
    if let Some(png) = shot {
        fs::write(out_dir.join("screenshot.png"), png)?;
    }

    // Export traces in window.
    let mut trace_lines = String::new();
    let mut st = conn.prepare(
        "SELECT qpc_us, tid, level, category, message FROM traces
         WHERE session_id = ?1 AND qpc_us BETWEEN ?2 AND ?3 ORDER BY qpc_us ASC, id ASC",
    )?;
    let mut t_count = 0usize;
    for r in st
        .query_map(params![sid, w_start, w_end], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .flatten()
    {
        let rel_ms = (r.0 - trig) as f64 / 1000.0;
        trace_lines.push_str(&format!(
            "{:+.1}ms [t={} tid={} {}/{}] {}\n",
            rel_ms, r.0, r.1, r.2, r.3, r.4
        ));
        t_count += 1;
    }
    fs::write(out_dir.join("traces.log"), trace_lines)?;

    // Export marks in window.
    let mut mark_lines = String::new();
    let mut st = conn.prepare(
        "SELECT qpc_us, name, cat, tid, detail FROM marks
         WHERE session_id = ?1 AND qpc_us BETWEEN ?2 AND ?3 ORDER BY qpc_us ASC, id ASC",
    )?;
    let mut m_count = 0usize;
    for r in st
        .query_map(params![sid, w_start, w_end], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .flatten()
    {
        let rel_ms = (r.0 - trig) as f64 / 1000.0;
        mark_lines.push_str(&format!(
            "{:+.1}ms {} [{}] tid={} {}\n",
            rel_ms, r.1, r.2, r.3, r.4
        ));
        m_count += 1;
    }
    fs::write(out_dir.join("marks.log"), mark_lines)?;

    // Export video frame index (+ optional decoded PNGs).
    let mut v_count = 0usize;
    let mut vf_csv =
        String::from("id,monitor,seq,rel_ms,qpc_us,present_qpc_us,w,h,codec,is_keyframe,bytes\n");
    let mut st = conn.prepare(
        "SELECT id, monitor_index, seq, qpc_us, present_qpc_us, width, height, codec, is_keyframe, keyframe_id, raw_size, payload
         FROM video_frames
         WHERE session_id = ?1 AND qpc_us BETWEEN ?2 AND ?3
         ORDER BY monitor_index ASC, seq ASC",
    )?;
    let frames_dir = out_dir.join("frames");
    if decode_frames {
        fs::create_dir_all(&frames_dir)?;
    }
    let mut decoded_keyframes: std::collections::HashMap<i64, Vec<u8>> =
        std::collections::HashMap::new();
    for r in st
        .query_map(params![sid, w_start, w_end], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, u32>(5)?,
                r.get::<_, u32>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)? != 0,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, usize>(10)?,
                r.get::<_, Vec<u8>>(11)?,
            ))
        })?
        .flatten()
    {
        let (id, mon, seq, qpc, pres, w, h, codec, is_kf, kf_id, raw_sz, payload) = r;
        let rel_ms = (qpc - trig) as f64 / 1000.0;
        vf_csv.push_str(&format!(
            "{id},{mon},{seq},{rel_ms:+.1},{qpc},{pres},{w},{h},{codec},{},{}\n",
            if is_kf { 1 } else { 0 },
            payload.len()
        ));
        v_count += 1;
        if decode_frames {
            let out_png = frames_dir.join(format!("m{mon}_seq{seq:06}_{rel_ms:+.0}ms.png"));
            if codec == "png" {
                let _ = fs::write(&out_png, &payload);
            } else if let Some(bgra) = decode_video_frame(
                &conn,
                id,
                &codec,
                kf_id,
                raw_sz,
                &payload,
                &mut decoded_keyframes,
            ) {
                let mut rgba = bgra;
                for px in rgba.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                    px[3] = 255;
                }
                let _ = write_png_rgba(&out_png, w, h, &rgba);
            }
        }
    }
    fs::write(out_dir.join("video_frames.csv"), vf_csv)?;

    Ok(format!(
        "Dumped incident #{incident_id} ({slug}) to {} (traces={t_count}, marks={m_count}, video_frames={v_count})",
        out_dir.display()
    ))
}

fn decode_video_frame(
    conn: &Connection,
    id: i64,
    codec: &str,
    kf_id: Option<i64>,
    raw_size: usize,
    payload: &[u8],
    kf_cache: &mut std::collections::HashMap<i64, Vec<u8>>,
) -> Option<Vec<u8>> {
    match codec {
        "raw_bgra" => {
            let v = payload.to_vec();
            kf_cache.insert(id, v.clone());
            Some(v)
        }
        "lz4_bgra" => {
            let v = lz4_flex::block::decompress(payload, raw_size).ok()?;
            kf_cache.insert(id, v.clone());
            Some(v)
        }
        "lz4_delta" => {
            let delta = lz4_flex::block::decompress(payload, raw_size).ok()?;
            let kid = kf_id?;
            let base = if let Some(b) = kf_cache.get(&kid) {
                b.clone()
            } else {
                let (k_codec, k_raw, k_payload): (String, usize, Vec<u8>) = conn
                    .query_row(
                        "SELECT codec, raw_size, payload FROM video_frames WHERE id = ?1",
                        params![kid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .ok()?;
                decode_video_frame(conn, kid, &k_codec, None, k_raw, &k_payload, kf_cache)?
            };
            if base.len() != delta.len() {
                return None;
            }
            let out: Vec<u8> = base.iter().zip(&delta).map(|(a, b)| a ^ b).collect();
            Some(out)
        }
        _ => None,
    }
}

fn write_png_rgba(path: &Path, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    let file = fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(std::io::Error::other)?;
    writer
        .write_image_data(rgba)
        .map_err(std::io::Error::other)?;
    Ok(())
}

/// Run a read-only SQL query against `planor.db` and return compact JSON rows (capped at `max_rows`).
pub fn query_readonly_json(path: &Path, sql: &str, max_rows: usize) -> Result<String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")?;
    let mut stmt = conn.prepare(sql)?;
    let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        if out.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut obj = serde_json::Map::new();
        for (i, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(n) => serde_json::Value::from(n),
                rusqlite::types::ValueRef::Real(f) => serde_json::Value::from(f),
                rusqlite::types::ValueRef::Text(b) => {
                    serde_json::Value::String(String::from_utf8_lossy(b).into_owned())
                }
                rusqlite::types::ValueRef::Blob(b) => {
                    serde_json::Value::String(format!("<blob {} bytes>", b.len()))
                }
            };
            obj.insert(name.clone(), val);
        }
        out.push(serde_json::Value::Object(obj));
    }
    let payload = serde_json::json!({
        "rows": out,
        "count": out.len(),
        "truncated": truncated,
    });
    Ok(serde_json::to_string_pretty(&payload)?)
}

/// Catalog of built-in agent diagnostic queries (`planor db q <preset>`).
pub const PREMADE_QUERIES: &[(&str, &str)] = &[
    ("list", "List all built-in diagnostic query presets"),
    (
        "health",
        "One-shot health digest: latest session, screens, crashes, stalls, worst spans, counter peaks",
    ),
    (
        "screens",
        "Display topology: resolution, work area, DPI/scale%, refresh Hz, orientation, primary, taskbar, park edge",
    ),
    (
        "apps",
        "Observed windows: hwnd, pid, process, full exe_path, is_elevated (admin), DPI, min/max bounds, rule",
    ),
    (
        "elevated",
        "Elevated/Administrator windows only (instant UIPI triage)",
    ),
    (
        "crashes",
        "Panics, Win32/D3D/DXGI errors, and UIPI denials from `exceptions`",
    ),
    (
        "stalls",
        "Watchdog STALL, SLOW, JANK, and INVARIANT marks plus stall incidents",
    ),
    (
        "spans",
        "Min / avg / max timings per profiler span (`v_span_stats`)",
    ),
    (
        "counters",
        "Min / avg / max CPU %, RAM, GDI/USER/handles, VRAM, and DWM compose FPS (`v_counter_stats`)",
    ),
    (
        "notes",
        "Win+W notes and incidents with 2-minute evidence counts (`v_incident_summary`)",
    ),
    (
        "incident",
        "Relative-ms trace & mark timeline around `--incident <id>`",
    ),
    (
        "latency",
        "Worst render-flush to screen-present latencies (`v_frame_latency`)",
    ),
    (
        "settings",
        "Non-default settings (value vs default/min/max) and active window rules",
    ),
    (
        "timeline",
        "Unified chronological timeline of exceptions, marks, and notes",
    ),
    (
        "flags",
        "Auto-flagger rule violations (border clipping, bad placement, overlaps, rule mismatches)",
    ),
    (
        "sessions",
        "Recent daemon sessions (pid, version, installed, elevated, OS build, monitors, exit reason, dropped)",
    ),
];

/// Execute a premade read-only agent diagnostic query against `path` and return structured JSON.
pub fn run_premade_query(
    path: &Path,
    preset: &str,
    incident_id: Option<i64>,
    limit: usize,
) -> Result<String> {
    let lim = limit.clamp(1, 500);
    if preset == "list" {
        let items: Vec<_> = PREMADE_QUERIES
            .iter()
            .map(|(name, desc)| serde_json::json!({ "preset": name, "description": desc }))
            .collect();
        return Ok(serde_json::to_string_pretty(&items)?);
    }
    if preset == "health" {
        return run_doctor(path);
    }
    if preset == "settings" {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let non_default = query_conn_rows(
            &conn,
            "SELECT section, key, value, default_value, min_value, max_value FROM settings WHERE value != default_value ORDER BY section, key",
            lim,
        )?;
        let rules = query_conn_rows(
            &conn,
            "SELECT id, priority, process_pattern, class_pattern, action, enabled FROM window_rules ORDER BY priority, id",
            lim,
        )?;
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "non_default_settings": non_default,
            "window_rules": rules,
        }))?);
    }
    if preset == "incident" {
        let id = incident_id.ok_or("preset 'incident' requires --incident <id>")?;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let header = query_conn_rows(
            &conn,
            &format!("SELECT * FROM v_incident_summary WHERE id = {id}"),
            1,
        )?;
        let traces = query_conn_rows(
            &conn,
            &format!(
                "SELECT ROUND((t.qpc_us - i.trigger_qpc_us)/1000.0, 1) AS rel_ms, t.tid, t.level, t.category, t.message
                 FROM traces t
                 JOIN incidents i ON i.id = {id} AND t.session_id = i.session_id
                  AND t.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                 ORDER BY t.qpc_us ASC LIMIT {lim}"
            ),
            lim,
        )?;
        let marks = query_conn_rows(
            &conn,
            &format!(
                "SELECT ROUND((m.qpc_us - i.trigger_qpc_us)/1000.0, 1) AS rel_ms, m.name, m.cat, m.detail
                 FROM marks m
                 JOIN incidents i ON i.id = {id} AND m.session_id = i.session_id
                  AND m.qpc_us BETWEEN i.window_start_qpc_us AND i.window_end_qpc_us
                 ORDER BY m.qpc_us ASC LIMIT {lim}"
            ),
            lim,
        )?;
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "incident": header.into_iter().next(),
            "marks": marks,
            "traces": traces,
        }))?);
    }

    let sql = match preset {
        "screens" => format!(
            "SELECT session_id, monitor_index, device_name, x, y, w, h, work_x, work_y, work_w, work_h,
                    dpi, scale_pct, refresh_hz, orientation, is_primary, taskbar_edge, taskbar_px, park_edge
             FROM screens
             WHERE session_id = (SELECT MAX(session_id) FROM screens)
             ORDER BY monitor_index ASC LIMIT {lim}"
        ),
        "apps" => format!(
            "SELECT hwnd, pid, process_name, exe_path, is_elevated, dpi, style, ex_style, min_w, min_h, max_w, max_h, rule_action
             FROM windows_seen
             ORDER BY last_seen_qpc DESC LIMIT {lim}"
        ),
        "elevated" => format!(
            "SELECT hwnd, pid, process_name, exe_path, dpi, min_w, min_h, rule_action
             FROM windows_seen WHERE is_elevated = 1
             ORDER BY last_seen_qpc DESC LIMIT {lim}"
        ),
        "crashes" => format!(
            "SELECT id, session_id, created_at_ms, kind, thread_name, location, error_code, hwnd, exe_path, message,
                    SUBSTR(backtrace, 1, 600) AS backtrace_head
             FROM exceptions ORDER BY id DESC LIMIT {lim}"
        ),
        "stalls" => format!(
            "SELECT id, session_id, qpc_us, name, cat, tid, detail
             FROM marks WHERE name IN ('STALL', 'SLOW', 'JANK', 'INVARIANT')
             ORDER BY id DESC LIMIT {lim}"
        ),
        "spans" => format!(
            "SELECT session_id, name, cat, sample_count, min_us, avg_us, max_us
             FROM v_span_stats
             WHERE session_id = (SELECT MAX(id) FROM sessions)
             ORDER BY max_us DESC LIMIT {lim}"
        ),
        "counters" => format!(
            "SELECT * FROM v_counter_stats ORDER BY session_id DESC LIMIT {lim}"
        ),
        "notes" => format!(
            "SELECT v.*, i.thread_name, i.stall_ms, i.stall_span, s.exit_reason AS session_exit_reason,
                    CASE WHEN v.status = 'interrupted' THEN
                        CASE WHEN s.exit_reason IS NULL THEN 'the session ended without a recorded exit (crash or kill)'
                             ELSE 'the session ended (' || s.exit_reason || ') ' ||
                                  ROUND((s.ended_at_ms - v.created_at_ms) / 1000.0, 1) || ' s after the trigger' END
                    END AS interrupted_by
             FROM v_incident_summary v
             JOIN incidents i ON i.id = v.id
             LEFT JOIN sessions s ON s.id = v.session_id
             ORDER BY v.created_at_ms DESC LIMIT {lim}"
        ),
        "latency" => format!(
            "SELECT video_frame_id, session_id, monitor_index, seq, render_frame_id, flush_to_present_us
             FROM v_frame_latency
             WHERE flush_to_present_us IS NOT NULL
             ORDER BY flush_to_present_us DESC LIMIT {lim}"
        ),
        "timeline" => format!(
            "SELECT 'exception' AS kind, session_id, qpc_us, kind AS tag, message AS detail FROM exceptions
             UNION ALL
             SELECT 'mark' AS kind, session_id, qpc_us, name AS tag, detail FROM marks
             UNION ALL
             SELECT 'note' AS kind, session_id, trigger_qpc_us AS qpc_us, slug AS tag, text AS detail FROM notes
             ORDER BY qpc_us DESC LIMIT {lim}"
        ),
        "flags" => format!(
            "SELECT id, session_id, rule_code, severity, layer, effort_level, process_name, window_hwnd,
                    occurrences, expected_rect_json, actual_rect_json, incident_id, status, detail
             FROM verification_findings
             ORDER BY id DESC LIMIT {lim}"
        ),
        "sessions" => format!(
            "SELECT id, pid, app_version, is_installed, is_elevated, os_build, cpu_cores, monitor_count,
                    dark_mode, reduced_motion, exit_reason, obs_written, obs_dropped
             FROM sessions ORDER BY id DESC LIMIT {lim}"
        ),
        other => {
            return Err(format!(
                "unknown query preset {other:?}; run `planor db q list` to see available presets"
            )
            .into());
        }
    };
    query_readonly_json(path, &sql, lim)
}

fn query_conn_rows(
    conn: &Connection,
    sql: &str,
    max_rows: usize,
) -> Result<Vec<serde_json::Value>> {
    let mut stmt = conn.prepare(sql)?;
    let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if out.len() >= max_rows {
            break;
        }
        let mut obj = serde_json::Map::new();
        for (i, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(n) => serde_json::Value::from(n),
                rusqlite::types::ValueRef::Real(f) => serde_json::Value::from(f),
                rusqlite::types::ValueRef::Text(b) => {
                    serde_json::Value::String(String::from_utf8_lossy(b).into_owned())
                }
                rusqlite::types::ValueRef::Blob(b) => {
                    serde_json::Value::String(format!("<blob {} bytes>", b.len()))
                }
            };
            obj.insert(name.clone(), val);
        }
        out.push(serde_json::Value::Object(obj));
    }
    Ok(out)
}

/// One-shot diagnostic doctor: DB integrity, size, latest session, screens, elevated apps,
/// recent exceptions, stalls, counter peaks, and worst spans.
pub fn run_doctor(path: &Path) -> Result<String> {
    let conn = open_or_create(path)?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap_or_else(|e| format!("error: {e}"));
    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let session = query_conn_rows(
        &conn,
        "SELECT id, pid, app_version, is_installed, is_elevated, os_build, cpu_cores, monitor_count,
                dark_mode, reduced_motion, exit_reason, obs_written, obs_dropped
         FROM sessions ORDER BY id DESC LIMIT 1",
        1,
    )?
    .into_iter()
    .next();
    let screens = query_conn_rows(
        &conn,
        "SELECT monitor_index, device_name, w, h, dpi, scale_pct, refresh_hz, orientation, is_primary, taskbar_edge, taskbar_px
         FROM screens WHERE session_id = (SELECT MAX(session_id) FROM screens) ORDER BY monitor_index",
        16,
    )?;
    let elevated_apps = query_conn_rows(
        &conn,
        "SELECT process_name, exe_path, hwnd FROM windows_seen WHERE is_elevated = 1 LIMIT 10",
        10,
    )?;
    let recent_exceptions = query_conn_rows(
        &conn,
        "SELECT id, kind, thread_name, location, message FROM exceptions ORDER BY id DESC LIMIT 5",
        5,
    )?;
    let recent_stalls = query_conn_rows(
        &conn,
        "SELECT name, cat, detail FROM marks WHERE name IN ('STALL', 'JANK', 'INVARIANT') ORDER BY id DESC LIMIT 5",
        5,
    )?;
    let recent_flags = query_conn_rows(
        &conn,
        "SELECT f.id, f.rule_code, f.severity, f.layer, f.process_name, f.window_hwnd, f.occurrences,
                f.incident_id, i.app_version, i.build_commit, f.detail
         FROM verification_findings f
         LEFT JOIN incidents i ON i.id = f.incident_id
         ORDER BY f.id DESC LIMIT 8",
        8,
    )?;
    let recent_notes = query_conn_rows(
        &conn,
        "SELECT id, kind, slug, status, app_version, build_commit, created_at_ms
         FROM v_incident_summary ORDER BY created_at_ms DESC LIMIT 8",
        8,
    )?;
    let findings_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM verification_findings", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    let worst_spans = query_conn_rows(
        &conn,
        "SELECT name, sample_count, min_us, avg_us, max_us FROM v_span_stats
         WHERE session_id = (SELECT MAX(id) FROM sessions) ORDER BY max_us DESC LIMIT 6",
        6,
    )?;
    let counter_peaks = query_conn_rows(
        &conn,
        "SELECT * FROM v_counter_stats ORDER BY session_id DESC LIMIT 1",
        1,
    )?
    .into_iter()
    .next();
    let summary = build_summary(path)?;
    let report = serde_json::json!({
        "db_path": path.to_string_lossy(),
        "size_mb": ((size_bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0,
        "integrity": integrity,
        "counts": {
            "sessions": summary.sessions,
            "notes": summary.notes,
            "incidents": summary.incidents,
            "traces": summary.traces,
            "spans": summary.spans,
            "marks": summary.marks,
            "render_frames": summary.render_frames,
            "video_frames": summary.video_frames,
            "pinned_video_frames": summary.pinned_video_frames,
            "findings": findings_count,
        },
        "latest_session": session,
        "screens": screens,
        "elevated_apps": elevated_apps,
        "recent_exceptions": recent_exceptions,
        "recent_stalls": recent_stalls,
        "recent_flags": recent_flags,
        "recent_notes": recent_notes,
        "worst_spans": worst_spans,
        "counter_peaks": counter_peaks,
    });
    Ok(serde_json::to_string_pretty(&report)?)
}
#[cfg(test)]
mod tests {

    #[test]
    fn recovery_replace_all_async_persists_offline_and_via_live_writer() {
        let _serial = lock_live_writer_for_test();
        let dir = std::env::temp_dir().join(format!(
            "planor-db-recov-async-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("planor.db");
        let _ = open_or_create(&db).unwrap();

        // Offline fallback (no live writer active for this path) writes synchronously.
        let rows1: Vec<RecoveryRow> = vec![(
            101,
            0,
            0,
            960,
            1080,
            1,
            false,
            None,
            r#"{"pid":1,"cookie":1,"flags":0,"show":1,"normal":[0,0,960,1080]}"#.to_string(),
        )];
        recovery_replace_all_async(&db, rows1).unwrap();
        let loaded = recovery_load_all(&db).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, 101);

        // With live writer active on `db`, async replace queues on the writer's open connection
        // and is visible after flush_live().
        let _ = start_live_writer(db.clone(), DiagnosticsConfig::default()).unwrap();
        let rows2: Vec<RecoveryRow> = vec![
            (
                202,
                10,
                20,
                970,
                1100,
                1,
                false,
                None,
                r#"{"pid":2,"cookie":3,"flags":0,"show":1,"normal":[10,20,970,1100]}"#.to_string(),
            ),
            (
                303,
                970,
                20,
                1920,
                1100,
                3,
                true,
                None,
                r#"{"pid":3,"cookie":5,"flags":0,"show":3,"normal":[970,20,1920,1100]}"#
                    .to_string(),
            ),
        ];
        recovery_replace_all_async(&db, rows2).unwrap();
        flush_live();
        stop_live_writer("test");

        let loaded2 = recovery_load_all(&db).unwrap();
        assert_eq!(loaded2.len(), 2);
        assert_eq!(loaded2[0].0, 202);
        assert_eq!(loaded2[1].0, 303);

        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;

    #[test]
    fn recovery_replacement_is_non_blocking_and_keeps_one_outstanding_commit() {
        struct ReleaseGate;
        impl Drop for ReleaseGate {
            fn drop(&mut self) {
                release_recovery_writer_for_test();
            }
        }
        let _serial = lock_live_writer_for_test();
        let dir = std::env::temp_dir().join(format!(
            "planor-db-recovery-async-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        let db = dir.join("planor.db");
        let _ = open_or_create(&db).unwrap();
        let _ = start_live_writer(db.clone(), DiagnosticsConfig::default()).unwrap();
        let _gate = ReleaseGate;
        block_recovery_writer_for_test();
        let submits_before = RECOVERY_SUBMITS.load(Ordering::Relaxed);
        let rows_a: Vec<RecoveryRow> = vec![(
            202,
            10,
            20,
            970,
            1100,
            1,
            false,
            None,
            r#"{"pid":2,"cookie":3,"flags":0,"show":1,"normal":[10,20,970,1100]}"#.to_string(),
        )];
        assert_eq!(
            recovery_replace_all_async(&db, rows_a).unwrap(),
            RecoveryWrite::Pending,
            "live writer commit returns pending without waiting"
        );
        assert!(
            wait_recovery_writer_entered_for_test(Duration::from_secs(12)),
            "writer entered the blocked recovery gate"
        );
        assert!(
            !recovery_writer_gate_timed_out_for_test(),
            "submit returned while the writer was still blocked"
        );
        let rows_b: Vec<RecoveryRow> = vec![(
            303,
            970,
            20,
            1920,
            1100,
            3,
            true,
            None,
            r#"{"pid":3,"cookie":5,"flags":0,"show":3,"normal":[970,20,1920,1100]}"#.to_string(),
        )];
        assert_eq!(
            recovery_replace_all_async(&db, rows_b.clone()).unwrap(),
            RecoveryWrite::Pending,
            "a second submit while one is outstanding returns pending at once"
        );
        assert_eq!(
            RECOVERY_SUBMITS.load(Ordering::Relaxed),
            submits_before + 1,
            "only one recovery commit may be outstanding"
        );
        release_recovery_writer_for_test();
        // Wait (bounded polling) until the first blocked write finishes, then the newer snapshot
        // is submitted and acknowledged; both without blocking the caller.
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            match recovery_replace_all_async(&db, rows_b.clone()).unwrap() {
                RecoveryWrite::Committed => break,
                RecoveryWrite::Pending => {
                    assert!(
                        Instant::now() < until,
                        "recovery snapshot was not acknowledged"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        assert_eq!(
            RECOVERY_SUBMITS.load(Ordering::Relaxed),
            submits_before + 2,
            "newer snapshot is submitted once after the outstanding one completes"
        );
        assert!(
            RECOVERY_WRITES_STARTED.load(Ordering::Relaxed) >= 2,
            "the writer processed the snapshots"
        );
        stop_live_writer("test");
        let loaded = recovery_load_all(&db).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, 303);
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("planor-db-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("planor.db")
    }

    #[test]
    fn creates_and_seeds_defaults_with_rules() {
        let p = temp_db("seed");
        let conn = open_or_create(&p).unwrap();
        let cfg = load_config_toml(&conn).unwrap();
        assert_eq!(cfg["layout"]["gap_px"].as_integer(), Some(6));
        assert_eq!(cfg["diagnostics"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            cfg["diagnostics"]["continuous_traces"].as_bool(),
            Some(false)
        );
        assert_eq!(cfg["diagnostics"]["pre_window_sec"].as_integer(), Some(60));
        assert_eq!(cfg["diagnostics"]["post_window_sec"].as_integer(), Some(60));
        let rules = load_rules(&conn).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].process_pattern.as_deref(), Some("Taskmgr.exe"));
        assert_eq!(rules[0].action, "ignore");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn continuous_incident_pins_pre_and_post_and_survives_prune() {
        let p = temp_db("incident_pin");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let diag = DiagnosticsConfig {
            continuous_traces: true,
            pre_window_sec: 60,
            post_window_sec: 60,
            ..DiagnosticsConfig::default()
        };

        // Insert traces at T-120s (outside), T-30s (inside pre), T (trigger)
        let trig = 200_000_000_i64;
        let mut kf_map = std::collections::HashMap::new();
        let mut batch = vec![
            DbEvent::Trace {
                qpc_us: trig - 120_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "too old".into(),
            },
            DbEvent::Trace {
                qpc_us: trig - 30_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "inside pre window".into(),
            },
        ];
        flush_batch(&mut conn, sid, &[], &mut kf_map, &mut batch).unwrap();

        let (inc_id, win) = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "note".into(),
                slug: "test-note".into(),
                note_text: Some("saw hitch".into()),
                trigger_qpc_us: trig,
                state_json: Some("{}".into()),
                perf_json: Some("{}".into()),
                screenshot_png: Some(vec![0x89, b'P', b'N', b'G']),
                screenshot_w: Some(4),
                screenshot_h: Some(4),
                thread_name: None,
                stall_ms: None,
                stall_span: None,
            },
        )
        .unwrap();
        assert!(inc_id > 0);
        let active = vec![win.expect("post window active")];

        // Post-window trace at T+30s gets pinned on insert; T+90s stays unpinned.
        batch.push(DbEvent::Trace {
            qpc_us: trig + 30_000_000,
            tid: 1,
            level: "info",
            category: "diag",
            message: "inside post window".into(),
        });
        batch.push(DbEvent::Trace {
            qpc_us: trig + 90_000_000,
            tid: 1,
            level: "info",
            category: "diag",
            message: "after post window".into(),
        });
        flush_batch(&mut conn, sid, &active, &mut kf_map, &mut batch).unwrap();

        // Force prune all unpinned rows; pinned 2-minute window must survive intact!
        let stats = prune_unpinned(&mut conn, &p, trig + 200_000_000, &diag, true).unwrap();
        assert_eq!(stats.traces_deleted, 2);
        let remaining: Vec<String> = conn
            .prepare("SELECT message FROM traces ORDER BY qpc_us ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining, vec!["inside pre window", "inside post window"]);

        let summary = build_summary(&p).unwrap();
        assert_eq!(summary.notes, 1);
        assert_eq!(summary.incidents, 1);
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn export_and_import_roundtrip_replaces_db() {
        let p = temp_db("exp_imp");
        let export_path = p.parent().unwrap().join("exported.db");
        let _ = open_or_create(&p).unwrap();
        set_setting(&p, "layout", "gap_px", &toml::Value::Integer(14)).unwrap();
        export_db_file(&p, &export_path).unwrap();

        // Change active DB, then import the exported backup and verify restoration.
        set_setting(&p, "layout", "gap_px", &toml::Value::Integer(2)).unwrap();
        assert_eq!(
            load_config_toml(&open_or_create(&p).unwrap()).unwrap()["layout"]["gap_px"]
                .as_integer(),
            Some(2)
        );
        import_db_file_offline(&p, &export_path).unwrap();
        assert_eq!(
            load_config_toml(&open_or_create(&p).unwrap()).unwrap()["layout"]["gap_px"]
                .as_integer(),
            Some(14)
        );
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn export_refuses_active_db_and_sidecars_and_dirs() {
        let p = temp_db("exp_guard");
        let conn = open_or_create(&p).unwrap();
        let wal = PathBuf::from(format!("{}-wal", p.display()));
        for bad in [
            p.clone(),
            wal,
            p.parent().unwrap().to_path_buf(),
            PathBuf::new(),
        ] {
            assert!(
                export_connection(&conn, &bad).is_err(),
                "must refuse {bad:?}"
            );
        }
        let ok: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn export_overwrites_existing_destination_and_leaves_no_tmp() {
        let p = temp_db("exp_over");
        let dest = p.parent().unwrap().join("out.db");
        fs::write(&dest, b"stale garbage").unwrap();
        let conn = open_or_create(&p).unwrap();
        export_connection(&conn, &dest).unwrap();
        validate_import_db(&dest).unwrap();
        assert!(!dest.with_extension("db.export.tmp").exists());
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn import_rejects_bad_inputs_and_preserves_active_db() {
        let p = temp_db("imp_bad");
        drop(open_or_create(&p).unwrap());
        set_setting(&p, "layout", "gap_px", &toml::Value::Integer(7)).unwrap();
        let dir = p.parent().unwrap().to_path_buf();
        let garbage = dir.join("garbage.db");
        fs::write(&garbage, b"this is not sqlite at all").unwrap();
        let empty = dir.join("empty.db");
        fs::write(&empty, b"").unwrap();
        let no_meta = dir.join("nometa.db");
        Connection::open(&no_meta)
            .unwrap()
            .execute_batch("CREATE TABLE x(a);")
            .unwrap();
        let newer = dir.join("newer.db");
        {
            let c = open_or_create(&newer).unwrap();
            c.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                params![(SCHEMA_VERSION + 1).to_string()],
            )
            .unwrap();
        }
        for bad in [
            garbage,
            empty,
            no_meta,
            newer,
            dir.join("missing.db"),
            dir.clone(),
            p.clone(),
        ] {
            assert!(
                import_db_file_offline(&p, &bad).is_err(),
                "must reject {bad:?}"
            );
            let cfg = load_config_toml(&open_or_create(&p).unwrap()).unwrap();
            assert_eq!(
                cfg["layout"]["gap_px"].as_integer(),
                Some(7),
                "active db damaged by {bad:?}"
            );
        }
        assert!(!p.with_extension("db.import.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_screen_metrics_resolves_hz_for_pnp_device_path() {
        let (dpi, hz) = query_screen_metrics(r"\\?\DISPLAY#FAKE#0", 0, 0, 1920, 1080);
        assert!(dpi >= 96, "expected DPI >= 96, got {dpi}");
        if let Some(rate) = hz {
            assert!(rate > 1.0, "expected refresh_hz > 1.0, got {rate}");
        }
    }

    #[test]
    fn finding_coalescing_and_v1_migration() {
        let p = temp_db("findings");
        {
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(
                "CREATE TABLE incidents (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                    kind TEXT NOT NULL CHECK (kind IN ('note', 'stall', 'manual', 'crash')),
                    slug TEXT NOT NULL, created_at_ms INTEGER NOT NULL, trigger_qpc_us INTEGER NOT NULL,
                    window_start_qpc_us INTEGER NOT NULL, window_end_qpc_us INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'complete', state_json TEXT, perf_json TEXT,
                    screenshot_png BLOB, screenshot_w INTEGER, screenshot_h INTEGER,
                    thread_name TEXT, stall_ms INTEGER, stall_span TEXT);
                 CREATE TABLE verification_findings (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                    monitor_index INTEGER NOT NULL, seq INTEGER NOT NULL, present_qpc_us INTEGER NOT NULL,
                    kind TEXT NOT NULL, window_hwnd INTEGER, detail TEXT NOT NULL);",
            )
            .unwrap();
        }
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let mut kf = std::collections::HashMap::new();
        let mut batch = vec![
            DbEvent::Finding(FindingRow {
                monitor_index: 0,
                seq: 1,
                qpc_us: 10_000_000,
                rule_code: "border_clip_unmanaged".into(),
                severity: "error".into(),
                layer: "os_state".into(),
                effort_level: "standard".into(),
                window_hwnd: Some(1234),
                process_name: Some("notepad.exe".into()),
                expected_rect_json: Some("[0,0,500,500]".into()),
                actual_rect_json: Some("[10,10,400,400]".into()),
                detail: "first hit".into(),
                incident_id: None,
            }),
            DbEvent::Finding(FindingRow {
                monitor_index: 0,
                seq: 2,
                qpc_us: 12_000_000,
                rule_code: "border_clip_unmanaged".into(),
                severity: "error".into(),
                layer: "os_state".into(),
                effort_level: "standard".into(),
                window_hwnd: Some(1234),
                process_name: Some("notepad.exe".into()),
                expected_rect_json: Some("[0,0,500,500]".into()),
                actual_rect_json: Some("[10,10,400,400]".into()),
                detail: "second hit".into(),
                incident_id: None,
            }),
        ];
        flush_batch(&mut conn, sid, &[], &mut kf, &mut batch).unwrap();
        let (count, occ, detail): (i64, i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(occurrences), MAX(detail) FROM verification_findings",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1, "hits within 5s should coalesce into one episode");
        assert_eq!(occ, 2);
        assert_eq!(detail, "second hit");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn list_and_delete_single_note_unpins_only_non_overlapping_evidence() {
        let p = temp_db("del_single_note");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let diag = DiagnosticsConfig {
            continuous_traces: true,
            pre_window_sec: 60,
            post_window_sec: 60,
            ..DiagnosticsConfig::default()
        };

        let mut kf_map = std::collections::HashMap::new();
        let mut batch = vec![
            DbEvent::Trace {
                qpc_us: 150_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "only-note-a".into(),
            },
            DbEvent::Trace {
                qpc_us: 210_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "overlap-a-b".into(),
            },
            DbEvent::Trace {
                qpc_us: 280_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "only-note-b".into(),
            },
            DbEvent::Trace {
                qpc_us: 500_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "stall-trace".into(),
            },
        ];
        flush_batch(&mut conn, sid, &[], &mut kf_map, &mut batch).unwrap();

        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "note".into(),
                slug: "note-a".into(),
                note_text: Some("first note".into()),
                trigger_qpc_us: 200_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: Some(vec![1, 2, 3, 4]),
                screenshot_w: Some(2),
                screenshot_h: Some(2),
                thread_name: None,
                stall_ms: None,
                stall_span: None,
            },
        )
        .unwrap();
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "note".into(),
                slug: "note-b".into(),
                note_text: Some("second note".into()),
                trigger_qpc_us: 240_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: None,
                stall_ms: None,
                stall_span: None,
            },
        )
        .unwrap();
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "stall".into(),
                slug: "stall-daemon".into(),
                note_text: None,
                trigger_qpc_us: 500_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: Some("daemon".into()),
                stall_ms: Some(120),
                stall_span: Some("layout".into()),
            },
        )
        .unwrap();
        drop(conn);

        let page = list_notes_page(&p, 50).unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.notes.len(), 2);
        let note_a = page.notes.iter().find(|n| n.text == "first note").unwrap();
        assert!(note_a.has_screenshot);
        assert_eq!(note_a.trace_count, 2);

        let stats = delete_note_offline(&p, note_a.id).unwrap();
        assert_eq!(stats.notes_deleted, 1);
        assert_eq!(stats.incidents_deleted, 1);
        assert_eq!(stats.unpinned_rows, 1);

        // Non-existent ID is a safe no-op.
        let noop = delete_note_offline(&p, 999_999).unwrap();
        assert_eq!(noop.notes_deleted, 0);

        let after = list_notes_page(&p, 50).unwrap();
        assert_eq!(after.total, 1);
        assert_eq!(after.notes[0].text, "second note");

        let conn = open_or_create(&p).unwrap();
        let pinned_msgs: Vec<String> = conn
            .prepare("SELECT message FROM traces WHERE pinned = 1 ORDER BY qpc_us ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            pinned_msgs,
            vec!["overlap-a-b", "only-note-b", "stall-trace"]
        );
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn delete_all_notes_clears_note_incidents_and_preserves_stalls() {
        let p = temp_db("del_all_notes");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let diag = DiagnosticsConfig {
            continuous_traces: true,
            pre_window_sec: 60,
            post_window_sec: 60,
            ..DiagnosticsConfig::default()
        };

        let mut kf_map = std::collections::HashMap::new();
        let mut batch = vec![
            DbEvent::Trace {
                qpc_us: 100_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "note-trace".into(),
            },
            DbEvent::Trace {
                qpc_us: 400_000_000,
                tid: 1,
                level: "info",
                category: "diag",
                message: "stall-trace".into(),
            },
        ];
        flush_batch(&mut conn, sid, &[], &mut kf_map, &mut batch).unwrap();

        for (i, txt) in ["one", "two"].iter().enumerate() {
            let _ = insert_incident_and_pin(
                &mut conn,
                sid,
                &diag,
                &IncidentRequest {
                    kind: "note".into(),
                    slug: format!("note-{i}"),
                    note_text: Some((*txt).into()),
                    trigger_qpc_us: 100_000_000 + (i as i64) * 5_000_000,
                    state_json: None,
                    perf_json: None,
                    screenshot_png: None,
                    screenshot_w: None,
                    screenshot_h: None,
                    thread_name: None,
                    stall_ms: None,
                    stall_span: None,
                },
            )
            .unwrap();
        }
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "stall".into(),
                slug: "stall-daemon".into(),
                note_text: None,
                trigger_qpc_us: 400_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: Some("daemon".into()),
                stall_ms: Some(90),
                stall_span: None,
            },
        )
        .unwrap();
        drop(conn);

        let stats = delete_all_notes_offline(&p).unwrap();
        assert_eq!(stats.notes_deleted, 2);
        assert_eq!(stats.incidents_deleted, 2);
        assert_eq!(stats.unpinned_rows, 1);

        let page = list_notes_page(&p, 50).unwrap();
        assert_eq!(page.total, 0);
        assert!(page.notes.is_empty());

        let summary = build_summary(&p).unwrap();
        assert_eq!(summary.notes, 0);
        assert_eq!(summary.incidents, 1, "stall incident must survive");

        let mut conn = open_or_create(&p).unwrap();
        let prune = prune_unpinned(&mut conn, &p, 500_000_000, &diag, true).unwrap();
        assert_eq!(prune.traces_deleted, 1);
        let remaining: Vec<String> = conn
            .prepare("SELECT message FROM traces")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining, vec!["stall-trace"]);
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn exception_gate_admits_new_errors_and_rate_limits_repeats() {
        let mut gate = ExceptionGate {
            last: HashMap::new(),
        };
        let window = Duration::from_secs(60);
        let t0 = Instant::now();
        let key: ExceptionKey = (
            "uipi_denied".into(),
            "win32::place".into(),
            Some(4242),
            Some(5),
            "SetWindowPos failed: access denied".into(),
        );
        assert!(
            gate.admit(key.clone(), t0, window),
            "the first error is stored"
        );
        assert!(
            !gate.admit(key.clone(), t0 + Duration::from_secs(59), window),
            "the same error inside the repeat window is dropped"
        );
        assert!(
            gate.admit(key.clone(), t0 + Duration::from_secs(60), window),
            "after the repeat window it is stored again"
        );
        let other_kind: ExceptionKey = (
            "win32_error".into(),
            "win32::place".into(),
            Some(4242),
            Some(5),
            "SetWindowPos failed: access denied".into(),
        );
        assert!(
            gate.admit(other_kind, t0, window),
            "a different kind is a different error"
        );
        let other_hwnd: ExceptionKey = (
            "uipi_denied".into(),
            "win32::place".into(),
            Some(77),
            Some(5),
            "SetWindowPos failed: access denied".into(),
        );
        assert!(
            gate.admit(other_hwnd, t0, window),
            "the same refusal for another window is stored"
        );
    }

    #[test]
    fn win32_error_kind_classifies_access_denied_as_uipi_denied() {
        let denied = windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i64;
        assert_eq!(win32_error_kind(Some(denied)), "uipi_denied");
        assert_eq!(win32_error_kind(Some(1400)), "win32_error");
        assert_eq!(win32_error_kind(None), "win32_error");
    }

    #[test]
    fn recorded_errors_are_stored_and_listed_by_the_crashes_preset() {
        let p = temp_db("exceptions");
        drop(open_or_create(&p).unwrap());
        let row =
            |kind: &str, code: Option<i64>, hwnd: Option<isize>, message: &str| ExceptionRow {
                qpc_us: 1_000_000,
                created_at_ms: 1_700_000_000_000,
                kind: kind.to_string(),
                thread_name: "render".to_string(),
                location: "win32::place".to_string(),
                error_code: code,
                hwnd,
                exe_path: Some(r"C:\Windows\System32\Taskmgr.exe".to_string()),
                message: message.to_string(),
                backtrace: String::new(),
            };
        // The offline path `record_error` uses when the live writer is not running.
        record_exception_at(
            &p,
            &row(
                "uipi_denied",
                Some(5),
                Some(4242),
                "SetWindowPos (async move/park) failed: access denied",
            ),
        );
        record_exception_at(
            &p,
            &row(
                "d3d_error",
                Some(0x887A_0005),
                None,
                "overlay GPU device generation 7 lost; its overlay surfaces are dropped until recovery",
            ),
        );
        record_exception_at(
            &p,
            &row(
                "win32_error",
                Some(87),
                Some(77),
                "synchronous placement failed after 3 attempts (DeferWindowPos)",
            ),
        );

        let out = run_premade_query(&p, "crashes", None, 50).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rows = v["rows"].as_array().expect("crashes rows");
        assert_eq!(
            rows.len(),
            3,
            "q crashes must list every recorded error: {out}"
        );
        assert_eq!(rows[0]["kind"], "win32_error");
        assert_eq!(rows[0]["error_code"], 87);
        assert_eq!(rows[1]["kind"], "d3d_error");
        assert_eq!(rows[1]["error_code"], 0x887A_0005_i64);
        assert!(rows[1]["hwnd"].is_null());
        assert_eq!(rows[2]["kind"], "uipi_denied");
        assert_eq!(rows[2]["error_code"], 5);
        assert_eq!(rows[2]["hwnd"], 4242);
        assert_eq!(rows[2]["location"], "win32::place");
        assert_eq!(rows[2]["exe_path"], r"C:\Windows\System32\Taskmgr.exe");
        assert!(
            rows[2]["message"]
                .as_str()
                .unwrap()
                .contains("access denied")
        );
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn writer_batch_stores_exception_rows_with_their_session() {
        let p = temp_db("exceptions_writer");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let mut batch = vec![DbEvent::Exception(ExceptionRow {
            qpc_us: 1234,
            created_at_ms: 1_700_000_000_001,
            kind: "d3d_error".into(),
            thread_name: "render".into(),
            location: "render::device".into(),
            error_code: Some(0x887A_0006),
            hwnd: None,
            exe_path: None,
            message: "overlay GPU device generation 3 lost".into(),
            backtrace: String::new(),
        })];
        let mut keyframe_row_ids = HashMap::new();
        flush_batch(&mut conn, sid, &[], &mut keyframe_row_ids, &mut batch).unwrap();
        let (got_sid, kind, code, message): (Option<i64>, String, Option<i64>, String) = conn
            .query_row(
                "SELECT session_id, kind, error_code, message FROM exceptions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(got_sid, Some(sid));
        assert_eq!(kind, "d3d_error");
        assert_eq!(code, Some(0x887A_0006));
        assert_eq!(message, "overlay GPU device generation 3 lost");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn app_min_sizes_are_saved_updated_and_loaded() {
        let p = temp_db("app_min_sizes");
        drop(open_or_create(&p).unwrap());
        assert!(load_app_min_sizes(&p).is_empty());
        save_app_min_size(&p, "notepad.exe", "Notepad", 300, 200);
        assert_eq!(
            load_app_min_sizes(&p),
            vec![("notepad.exe".to_string(), "Notepad".to_string(), 300, 200)]
        );
        // A new minimum for the same app window class updates the row and counts the sample.
        save_app_min_size(&p, "notepad.exe", "Notepad", 320, 220);
        save_app_min_size(&p, "code.exe", "Chrome_WidgetWin_1", 500, 300);
        assert_eq!(
            load_app_min_sizes(&p),
            vec![
                (
                    "code.exe".to_string(),
                    "Chrome_WidgetWin_1".to_string(),
                    500,
                    300
                ),
                ("notepad.exe".to_string(), "Notepad".to_string(), 320, 220),
            ]
        );
        let conn = Connection::open(&p).unwrap();
        let samples: i64 = conn
            .query_row(
                "SELECT samples FROM app_min_sizes WHERE process_name = 'notepad.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(samples, 2, "one row per app window class, samples counted");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }
    fn insert_trace_row(
        conn: &Connection,
        session_id: i64,
        qpc_us: i64,
        message: &str,
        pinned: i64,
    ) {
        conn.execute(
            "INSERT INTO traces(session_id, qpc_us, tid, level, category, message, pinned)
             VALUES(?1, ?2, 1, 'info', 'diag', ?3, ?4)",
            params![session_id, qpc_us, message, pinned],
        )
        .unwrap();
    }

    fn insert_video_row(conn: &Connection, session_id: i64, qpc_us: i64, bytes: usize) {
        conn.execute(
            "INSERT INTO video_frames
             (session_id, monitor_index, seq, qpc_us, present_qpc_us, accumulated_frames, width, height, stride,
              pixel_format, codec, is_keyframe, keyframe_id, dirty_rects_json, raw_size, payload, pinned)
             VALUES(?1, 0, ?2, ?2, ?2, 1, 2, 2, 8, 'bgra8', 'raw_bgra', 1, NULL, NULL, ?3, ?4, 0)",
            params![session_id, qpc_us, bytes as i64, vec![7u8; bytes]],
        )
        .unwrap();
    }

    fn trace_messages(conn: &Connection) -> Vec<String> {
        let mut st = conn
            .prepare("SELECT message FROM traces ORDER BY id")
            .unwrap();
        let rows = st.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.flatten().collect()
    }

    const TEN_MIN_US: i64 = (MIN_RETAIN_SECS as i64) * 1_000_000;

    /// The logs always keep the last 10 minutes: unpinned rows newer than 10 minutes survive in both retention modes
    /// (continuous mode used to keep only 65 s, plain mode 5 minutes), rows older than 10 minutes are rotated out.
    #[test]
    fn prune_keeps_the_last_ten_minutes_in_both_modes() {
        for continuous in [false, true] {
            let p = temp_db("prune_floor");
            let mut conn = open_or_create(&p).unwrap();
            let sid = insert_session(&conn).unwrap();
            let now = 2_000_000_000_i64;
            insert_trace_row(&conn, sid, now - 9 * 60_000_000, "recent", 0);
            insert_trace_row(&conn, sid, now - 11 * 60_000_000, "old", 0);
            let diag = DiagnosticsConfig {
                continuous_traces: continuous,
                pre_window_sec: 60,
                ..Default::default()
            };
            prune_unpinned(&mut conn, &p, now, &diag, false).unwrap();
            let left = trace_messages(&conn);
            assert!(
                left.contains(&"recent".to_string()),
                "continuous={continuous}: the last 10 minutes must be kept, left {left:?}"
            );
            assert!(
                !left.contains(&"old".to_string()),
                "continuous={continuous}: rows older than 10 minutes rotate out, left {left:?}"
            );
            drop(conn);
            let _ = fs::remove_dir_all(p.parent().unwrap());
        }
    }

    /// The database budget (max_db_mb, 2 GB by default): over budget, the oldest unpinned rows older than the
    /// 10-minute floor rotate out, biggest evidence tables first, until the database is back under budget. Rows
    /// inside the 10-minute floor are never deleted to meet the budget.
    #[test]
    fn size_budget_rotates_oldest_unpinned_evidence_and_keeps_the_last_ten_minutes() {
        assert_eq!(DEFAULT_MAX_DB_MB, 2048, "the default log budget is 2 GB");
        let p = temp_db("prune_budget");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let now = 4_000_000_000_i64;
        // Old unpinned evidence (older than the floor): 4 old video frames and 700 old traces of ~4 KB each.
        for i in 0..4 {
            insert_video_row(&conn, sid, now - 30 * 60_000_000 + i, 50_000);
        }
        let big = "x".repeat(4_000);
        for i in 0..700 {
            insert_trace_row(&conn, sid, now - 30 * 60_000_000 + i, &big, 0);
        }
        // Recent evidence (inside the 10-minute floor): must survive even though the budget is tiny.
        insert_trace_row(&conn, sid, now - 2 * 60_000_000, "recent-trace", 0);
        insert_video_row(&conn, sid, now - 2 * 60_000_000, 50_000);
        let diag = DiagnosticsConfig {
            max_db_mb: 2,
            ..Default::default()
        };
        assert!(
            db_logical_bytes(&conn) > 2 * 1024 * 1024,
            "precondition: the test database is over its 2 MB budget"
        );
        let stats = prune_unpinned(&mut conn, &p, now, &diag, false).unwrap();
        assert!(
            db_logical_bytes(&conn) <= 2 * 1024 * 1024,
            "the rotation must bring the database back under the budget: {} bytes",
            db_logical_bytes(&conn)
        );
        assert_eq!(
            stats.video_frames_deleted, 4,
            "the old video frames rotate out first"
        );
        assert!(
            stats.traces_deleted > 0,
            "old traces rotate out once the video frames are gone"
        );
        let left = trace_messages(&conn);
        assert!(
            left.contains(&"recent-trace".to_string()),
            "the last 10 minutes survive the rotation"
        );
        let recent_video: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM video_frames WHERE qpc_us > ?1",
                params![now - TEN_MIN_US],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(recent_video, 1, "recent video frames survive the rotation");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    /// Pinned evidence (a Win+W note, a watchdog STALL incident) survives age pruning and the size rotation; it is
    /// released only when its note is deleted, and stall evidence stays after notes are cleared.
    #[test]
    fn pinned_evidence_survives_rotation_until_its_note_is_deleted() {
        let p = temp_db("prune_pinned");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let now = 4_000_000_000_i64;
        let diag = DiagnosticsConfig {
            max_db_mb: 2,
            ..Default::default()
        };
        // Old evidence, 30 minutes back, pinned by a Win+W note and by a watchdog STALL incident.
        let note_trigger = now - 30 * 60_000_000;
        insert_trace_row(&conn, sid, note_trigger, "note-evidence", 0);
        insert_trace_row(&conn, sid, now - 31 * 60_000_000, "stall-evidence", 0);
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "note".into(),
                slug: "note-pinned".into(),
                note_text: Some("pinned note".into()),
                trigger_qpc_us: note_trigger,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: None,
                stall_ms: None,
                stall_span: None,
            },
        )
        .unwrap();
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "stall".into(),
                slug: "stall-daemon".into(),
                note_text: None,
                trigger_qpc_us: now - 31 * 60_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: Some("daemon".into()),
                stall_ms: Some(120),
                stall_span: Some("layout".into()),
            },
        )
        .unwrap();
        // Old unpinned evidence over budget plus recent evidence inside the 10-minute floor.
        insert_trace_row(&conn, sid, now - 40 * 60_000_000, "rotate-me", 0);
        for i in 0..6 {
            insert_video_row(&conn, sid, now - 40 * 60_000_000 + i, 100_000);
        }
        insert_trace_row(&conn, sid, now - 60_000_000, "recent", 0);
        let stats = prune_unpinned(&mut conn, &p, now, &diag, false).unwrap();
        assert!(stats.video_frames_deleted > 0 || stats.traces_deleted > 0);
        let left = trace_messages(&conn);
        assert!(
            left.contains(&"note-evidence".to_string()),
            "pinned by the note: {left:?}"
        );
        assert!(
            left.contains(&"stall-evidence".to_string()),
            "pinned by the STALL incident: {left:?}"
        );
        assert!(
            !left.contains(&"rotate-me".to_string()),
            "unpinned old evidence rotates out: {left:?}"
        );
        assert!(
            left.contains(&"recent".to_string()),
            "the last 10 minutes stay: {left:?}"
        );

        // Deleting the note unpins its evidence; the next prune rotates it out. Stall evidence stays.
        let note_id: i64 = conn
            .query_row("SELECT id FROM notes WHERE slug = 'note-pinned'", [], |r| {
                r.get(0)
            })
            .unwrap();
        delete_note_conn(&mut conn, note_id).unwrap();
        prune_unpinned(&mut conn, &p, now, &diag, false).unwrap();
        let left = trace_messages(&conn);
        assert!(
            !left.contains(&"note-evidence".to_string()),
            "the note's evidence is released and pruned after the note is deleted: {left:?}"
        );
        assert!(left.contains(&"stall-evidence".to_string()));

        // A second note, then delete-all-notes: its evidence is released too, stall evidence stays.
        insert_trace_row(&conn, sid, now - 33 * 60_000_000, "note2-evidence", 0);
        let _ = insert_incident_and_pin(
            &mut conn,
            sid,
            &diag,
            &IncidentRequest {
                kind: "note".into(),
                slug: "note-two".into(),
                note_text: Some("second note".into()),
                trigger_qpc_us: now - 33 * 60_000_000,
                state_json: None,
                perf_json: None,
                screenshot_png: None,
                screenshot_w: None,
                screenshot_h: None,
                thread_name: None,
                stall_ms: None,
                stall_span: None,
            },
        )
        .unwrap();
        delete_all_notes_conn(&mut conn).unwrap();
        prune_unpinned(&mut conn, &p, now, &diag, false).unwrap();
        let left = trace_messages(&conn);
        assert!(
            !left.contains(&"note2-evidence".to_string()),
            "delete-all-notes releases the note evidence: {left:?}"
        );
        assert!(
            left.contains(&"stall-evidence".to_string()),
            "stall evidence stays after notes are cleared: {left:?}"
        );
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }
    /// When the embedded example changes a default (max_db_mb 512 -> 2048), an existing database follows it unless
    /// the user changed the setting.
    #[test]
    fn changed_defaults_are_refreshed_on_open_without_overwriting_a_chosen_value() {
        let p = temp_db("defaults_refresh");
        drop(open_or_create(&p).unwrap());
        {
            let conn = Connection::open(&p).unwrap();
            // Simulate a database seeded with the old default 512.
            conn.execute(
                "UPDATE settings SET value = '512', default_value = '512'
                 WHERE section = 'diagnostics' AND key = 'max_db_mb'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE settings SET value = '512', default_value = '512'
                 WHERE section = 'diagnostics' AND key = 'post_window_sec'",
                [],
            )
            .unwrap();
        }
        let conn = open_or_create(&p).unwrap();
        let (value, default): (String, String) = conn
            .query_row(
                "SELECT value, default_value FROM settings WHERE section = 'diagnostics' AND key = 'max_db_mb'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(default, "2048", "the stored default follows the example");
        assert_eq!(
            value, "2048",
            "a setting still at the old default follows the new default"
        );

        // A value the user chose is kept; only the default is refreshed.
        {
            let conn = Connection::open(&p).unwrap();
            conn.execute(
                "UPDATE settings SET value = '900', default_value = '512'
                 WHERE section = 'diagnostics' AND key = 'max_db_mb'",
                [],
            )
            .unwrap();
        }
        let conn = open_or_create(&p).unwrap();
        let (value, default): (String, String) = conn
            .query_row(
                "SELECT value, default_value FROM settings WHERE section = 'diagnostics' AND key = 'max_db_mb'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(default, "2048");
        assert_eq!(value, "900", "a chosen value must not be overwritten");
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    /// Recreate the pre-v3 layout on a freshly seeded database: no `app_version`, `build_commit`
    /// or `exe_path` columns on `incidents`/`notes`, the old view shape, and `schema_version = 2`.
    fn downgrade_to_v2(conn: &Connection) {
        conn.execute_batch(
            "DROP VIEW IF EXISTS v_incident_summary;
             ALTER TABLE incidents DROP COLUMN app_version;
             ALTER TABLE incidents DROP COLUMN build_commit;
             ALTER TABLE incidents DROP COLUMN exe_path;
             ALTER TABLE notes DROP COLUMN app_version;
             ALTER TABLE notes DROP COLUMN build_commit;
             ALTER TABLE notes DROP COLUMN exe_path;
             CREATE VIEW v_incident_summary AS
             SELECT i.id, i.session_id, i.kind, i.slug, n.text AS note_text, i.created_at_ms, i.status,
                    i.trigger_qpc_us, i.window_start_qpc_us, i.window_end_qpc_us,
                    (i.screenshot_png IS NOT NULL) AS has_screenshot,
                    0 AS trace_count, 0 AS mark_count, 0 AS render_frame_count, 0 AS video_frame_count
             FROM incidents i LEFT JOIN notes n ON n.incident_id = i.id;
             UPDATE meta SET value = '2' WHERE key = 'schema_version';",
        )
        .unwrap();
    }

    fn request(kind: &str, slug: &str, note_text: Option<&str>, trigger: i64) -> IncidentRequest {
        IncidentRequest {
            kind: kind.into(),
            slug: slug.into(),
            note_text: note_text.map(str::to_string),
            trigger_qpc_us: trigger,
            state_json: None,
            perf_json: None,
            screenshot_png: None,
            screenshot_w: None,
            screenshot_h: None,
            thread_name: (kind == "stall").then(|| "daemon".to_string()),
            stall_ms: (kind == "stall").then_some(120),
            stall_span: (kind == "stall").then(|| "layout".to_string()),
        }
    }

    fn identity_of(
        conn: &Connection,
        sql: &str,
        id: i64,
    ) -> (Option<String>, Option<String>, Option<String>) {
        conn.query_row(sql, params![id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
    }

    fn identity_by_slug(
        conn: &Connection,
        table: &str,
        slug: &str,
    ) -> (Option<String>, Option<String>, Option<String>) {
        conn.query_row(
            &format!("SELECT app_version, build_commit, exe_path FROM {table} WHERE slug = ?1"),
            params![slug],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap()
    }

    #[test]
    fn note_stall_manual_and_flag_rows_record_build_identity() {
        let p = temp_db("build_identity");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let diag = DiagnosticsConfig::default();
        let exe = current_exe_path().expect("test executable path");
        let mut note_rows = 0usize;
        for (i, kind) in ["note", "stall", "manual", "flag"].into_iter().enumerate() {
            let note_text = (kind == "note" || kind == "flag").then(|| format!("{kind} text"));
            let (inc_id, _) = insert_incident_and_pin(
                &mut conn,
                sid,
                &diag,
                &request(
                    kind,
                    &format!("{kind}-slug"),
                    note_text.as_deref(),
                    10_000_000 * (i as i64 + 1),
                ),
            )
            .unwrap();
            let inc = identity_of(
                &conn,
                "SELECT app_version, build_commit, exe_path FROM incidents WHERE id = ?1",
                inc_id,
            );
            assert_eq!(
                inc.0.as_deref(),
                Some(APP_VERSION),
                "{kind} incident version"
            );
            assert_eq!(
                inc.1.as_deref(),
                Some(BUILD_COMMIT),
                "{kind} incident commit"
            );
            assert_eq!(inc.2.as_deref(), Some(exe.as_str()), "{kind} incident exe");
            if note_text.is_some() {
                note_rows += 1;
                let note = identity_of(
                    &conn,
                    "SELECT app_version, build_commit, exe_path FROM notes WHERE incident_id = ?1",
                    inc_id,
                );
                assert_eq!(note.0.as_deref(), Some(APP_VERSION), "{kind} note version");
                assert_eq!(note.1.as_deref(), Some(BUILD_COMMIT), "{kind} note commit");
                assert_eq!(note.2.as_deref(), Some(exe.as_str()), "{kind} note exe");
            }
        }
        let notes: i64 = conn
            .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(notes as usize, note_rows);
        assert!(!APP_VERSION.is_empty());
        assert!(!BUILD_COMMIT.is_empty());
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn v2_database_migrates_backfills_and_never_overwrites() {
        let p = temp_db("migrate_v2_v3");
        {
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            let sid_known = insert_session(&conn).unwrap();
            conn.execute(
                "UPDATE sessions SET app_version = '0.15.0', exe_path = 'C:\\Old\\planor.exe' WHERE id = ?1",
                params![sid_known],
            )
            .unwrap();
            let sid_unknown = insert_session(&conn).unwrap();
            conn.execute(
                "UPDATE sessions SET app_version = '', exe_path = '' WHERE id = ?1",
                params![sid_unknown],
            )
            .unwrap();
            downgrade_to_v2(&conn);
            conn.execute(
                "INSERT INTO incidents(session_id, kind, slug, created_at_ms, trigger_qpc_us,
                                       window_start_qpc_us, window_end_qpc_us, status)
                 VALUES(?1, 'note', 'old-note', 1000, 10, 0, 20, 'complete')",
                params![sid_known],
            )
            .unwrap();
            let inc_known = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO notes(session_id, incident_id, created_at_ms, trigger_qpc_us, slug, text)
                 VALUES(?1, ?2, 1000, 10, 'old-note', 'kept text')",
                params![sid_known, inc_known],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO incidents(session_id, kind, slug, created_at_ms, trigger_qpc_us,
                                       window_start_qpc_us, window_end_qpc_us, status)
                 VALUES(?1, 'manual', 'no-session-info', 2000, 30, 0, 40, 'complete')",
                params![sid_unknown],
            )
            .unwrap();
        }

        let conn = open_or_create(&p).unwrap();
        for table in ["incidents", "notes"] {
            let cols: std::collections::HashSet<String> = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .flatten()
                .collect();
            for col in ["app_version", "build_commit", "exe_path"] {
                assert!(cols.contains(col), "{table}.{col} missing after migration");
            }
        }
        let inc_known = identity_by_slug(&conn, "incidents", "old-note");
        assert_eq!(inc_known.0.as_deref(), Some("0.15.0"));
        assert_eq!(inc_known.1, None, "build_commit cannot be backfilled");
        assert_eq!(inc_known.2.as_deref(), Some("C:\\Old\\planor.exe"));
        let note_text: String = conn
            .query_row("SELECT text FROM notes WHERE slug = 'old-note'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(note_text, "kept text");
        let note_identity: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT app_version, exe_path FROM notes WHERE slug = 'old-note'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(note_identity.0.as_deref(), Some("0.15.0"));
        assert_eq!(note_identity.1.as_deref(), Some("C:\\Old\\planor.exe"));
        let unknown: (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT app_version, build_commit, exe_path FROM incidents WHERE slug = 'no-session-info'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(unknown, (None, None, None), "unknown stays NULL");
        let v: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT app_version, build_commit FROM v_incident_summary WHERE id = (SELECT id FROM incidents WHERE slug = 'old-note')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(v.0.as_deref(), Some("0.15.0"));
        assert_eq!(v.1, None);
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION.to_string());

        // A later value is not overwritten by another open, and repeated opens are idempotent.
        conn.execute(
            "UPDATE incidents SET app_version = '9.9.9', build_commit = 'deadbee' WHERE slug = 'old-note'",
            [],
        )
        .unwrap();
        drop(conn);
        let conn = open_or_create(&p).unwrap();
        let kept = identity_by_slug(&conn, "incidents", "old-note");
        assert_eq!(kept.0.as_deref(), Some("9.9.9"));
        assert_eq!(kept.1.as_deref(), Some("deadbee"));
        assert_eq!(kept.2.as_deref(), Some("C:\\Old\\planor.exe"));
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn empty_database_has_build_identity_columns_and_view_columns() {
        let p = temp_db("empty_v3");
        let conn = open_or_create(&p).unwrap();
        for table in ["incidents", "notes"] {
            let cols: std::collections::HashSet<String> = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .flatten()
                .collect();
            for col in ["app_version", "build_commit", "exe_path"] {
                assert!(cols.contains(col), "{table}.{col} missing on a new DB");
            }
        }
        let rows = query_conn_rows(
            &conn,
            "SELECT app_version, build_commit FROM v_incident_summary",
            5,
        )
        .unwrap();
        assert!(rows.is_empty());
        drop(conn);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn export_and_import_roundtrip_preserves_build_identity() {
        let p = temp_db("identity_export");
        let dest = p.parent().unwrap().join("identity-export.db");
        let exe = current_exe_path().expect("test executable path");
        {
            let mut conn = open_or_create(&p).unwrap();
            let sid = insert_session(&conn).unwrap();
            insert_incident_and_pin(
                &mut conn,
                sid,
                &DiagnosticsConfig::default(),
                &request("note", "saved-note", Some("saved text"), 50_000_000),
            )
            .unwrap();
        }
        export_db_file(&p, &dest).unwrap();
        {
            let c = Connection::open(&dest).unwrap();
            let row = identity_by_slug(&c, "notes", "saved-note");
            assert_eq!(row.0.as_deref(), Some(APP_VERSION));
            assert_eq!(row.1.as_deref(), Some(BUILD_COMMIT));
            assert_eq!(row.2.as_deref(), Some(exe.as_str()));
        }
        let q = temp_db("identity_import");
        drop(open_or_create(&q).unwrap());
        import_db_file_offline(&q, &dest).unwrap();
        let c = open_or_create(&q).unwrap();
        let row = identity_by_slug(&c, "incidents", "saved-note");
        assert_eq!(row.0.as_deref(), Some(APP_VERSION));
        assert_eq!(row.1.as_deref(), Some(BUILD_COMMIT));
        assert_eq!(row.2.as_deref(), Some(exe.as_str()));
        let v: (Option<String>, Option<String>) = c
            .query_row(
                "SELECT app_version, build_commit FROM v_incident_summary WHERE slug = 'saved-note'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(v.0.as_deref(), Some(APP_VERSION));
        assert_eq!(v.1.as_deref(), Some(BUILD_COMMIT));
        drop(c);
        let _ = fs::remove_dir_all(p.parent().unwrap());
        let _ = fs::remove_dir_all(q.parent().unwrap());
    }

    #[test]
    fn import_accepts_older_database_and_migrates_it() {
        let old = temp_db("old_import_src");
        {
            let conn = open_or_create(&old).unwrap();
            let sid = insert_session(&conn).unwrap();
            conn.execute(
                "UPDATE sessions SET app_version = '0.14.0', exe_path = 'C:\\Old\\planor.exe' WHERE id = ?1",
                params![sid],
            )
            .unwrap();
            downgrade_to_v2(&conn);
            conn.execute(
                "INSERT INTO incidents(session_id, kind, slug, created_at_ms, trigger_qpc_us,
                                       window_start_qpc_us, window_end_qpc_us, status)
                 VALUES(?1, 'note', 'imported-note', 1000, 10, 0, 20, 'complete')",
                params![sid],
            )
            .unwrap();
            let inc_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO notes(session_id, incident_id, created_at_ms, trigger_qpc_us, slug, text)
                 VALUES(?1, ?2, 1000, 10, 'imported-note', 'from v2')",
                params![sid, inc_id],
            )
            .unwrap();
        }
        let active = temp_db("old_import_active");
        drop(open_or_create(&active).unwrap());
        import_db_file_offline(&active, &old).unwrap();
        let conn = open_or_create(&active).unwrap();
        let row = identity_by_slug(&conn, "notes", "imported-note");
        assert_eq!(row.0.as_deref(), Some("0.14.0"));
        assert_eq!(row.1, None);
        assert_eq!(row.2.as_deref(), Some("C:\\Old\\planor.exe"));
        let note_text: String = conn
            .query_row(
                "SELECT text FROM notes WHERE slug = 'imported-note'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note_text, "from v2");
        let view_row: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT app_version, build_commit FROM v_incident_summary WHERE slug = 'imported-note'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(view_row.0.as_deref(), Some("0.14.0"));
        drop(conn);
        let _ = fs::remove_dir_all(old.parent().unwrap());
        let _ = fs::remove_dir_all(active.parent().unwrap());
    }

    #[test]
    fn notes_incident_presets_and_doctor_show_build_identity() {
        let p = temp_db("preset_identity");
        let mut conn = open_or_create(&p).unwrap();
        let sid = insert_session(&conn).unwrap();
        let (note_inc, _) = insert_incident_and_pin(
            &mut conn,
            sid,
            &DiagnosticsConfig::default(),
            &request("note", "preset-note", Some("preset text"), 20_000_000),
        )
        .unwrap();
        let (flag_inc, _) = insert_incident_and_pin(
            &mut conn,
            sid,
            &DiagnosticsConfig::default(),
            &request("flag", "flag-overlap", Some("flag text"), 30_000_000),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_findings(session_id, monitor_index, seq, present_qpc_us, kind, detail, incident_id)
             VALUES(?1, 0, 1, 30_000_000, 'overlap', 'flag detail', ?2)",
            params![sid, flag_inc],
        )
        .unwrap();
        drop(conn);

        let notes: serde_json::Value =
            serde_json::from_str(&run_premade_query(&p, "notes", None, 50).unwrap()).unwrap();
        let rows = notes["rows"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|r| r["id"].as_i64() == Some(note_inc))
            .expect("note row in notes preset");
        assert_eq!(row["app_version"].as_str(), Some(APP_VERSION));
        assert_eq!(row["build_commit"].as_str(), Some(BUILD_COMMIT));

        let incident: serde_json::Value =
            serde_json::from_str(&run_premade_query(&p, "incident", Some(note_inc), 50).unwrap())
                .unwrap();
        assert_eq!(
            incident["incident"]["app_version"].as_str(),
            Some(APP_VERSION)
        );
        assert_eq!(
            incident["incident"]["build_commit"].as_str(),
            Some(BUILD_COMMIT)
        );

        let doctor: serde_json::Value = serde_json::from_str(&run_doctor(&p).unwrap()).unwrap();
        let recent_notes = doctor["recent_notes"].as_array().unwrap();
        let doctor_note = recent_notes
            .iter()
            .find(|r| r["id"].as_i64() == Some(note_inc))
            .expect("recent note in doctor");
        assert_eq!(doctor_note["app_version"].as_str(), Some(APP_VERSION));
        assert_eq!(doctor_note["build_commit"].as_str(), Some(BUILD_COMMIT));
        let recent_flags = doctor["recent_flags"].as_array().unwrap();
        let doctor_flag = recent_flags.first().expect("recent flag in doctor");
        assert_eq!(doctor_flag["app_version"].as_str(), Some(APP_VERSION));
        assert_eq!(doctor_flag["build_commit"].as_str(), Some(BUILD_COMMIT));

        let summary = build_summary(&p).unwrap();
        let text = format_summary_text(&summary);
        assert!(
            text.contains(&format!("v={APP_VERSION} ({BUILD_COMMIT})")),
            "summary text names the build: {text}"
        );
    }

    #[test]
    fn v3_database_migrates_to_region_ownership_and_crud_round_trips() {
        let p = temp_db("migrate_v3_v4");
        let _ = std::fs::remove_file(&p);
        {
            let conn = open_or_create(&p).unwrap();
            conn.execute_batch(
                "DROP TABLE region_ownership;
                 UPDATE meta SET value = '3' WHERE key = 'schema_version';",
            )
            .unwrap();
        }
        let conn = open_or_create(&p).unwrap();
        let has_table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='region_ownership'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_table, 1, "v3 -> v4 creates region_ownership");
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION.to_string());
        drop(conn);

        let hwnd = 4_242_424isize;
        let row = RegionOwnershipRow {
            hwnd,
            pid: 1234,
            process_created: 987_654_321,
            rects: vec![(0, 0, 8, 61), (0, 61, 973, 1148)],
            window_rect: Some((-8, 0, 965, 1148)),
            dpi: Some(120),
            app_version: APP_VERSION.to_string(),
            build_commit: BUILD_COMMIT.to_string(),
            state: REGION_STATE_INSTALLING.to_string(),
        };
        region_ownership_upsert(&row).unwrap();
        let got = region_ownership_get(hwnd).unwrap().expect("row stored");
        assert_eq!(got, row);
        assert!(
            region_ownership_list()
                .unwrap()
                .iter()
                .any(|r| r.hwnd == hwnd && r.state == REGION_STATE_INSTALLING)
        );
        assert!(
            region_ownership_update_applied(
                hwnd,
                &[(1, 2, 3, 4)],
                Some((10, 20, 100, 200)),
                Some(144),
                REGION_STATE_INSTALLED,
            )
            .unwrap()
        );
        let got = region_ownership_get(hwnd).unwrap().unwrap();
        assert_eq!(got.state, REGION_STATE_INSTALLED);
        assert_eq!(got.rects, vec![(1, 2, 3, 4)]);
        assert_eq!(got.dpi, Some(144));
        region_ownership_set_state(hwnd, REGION_STATE_CLEARING).unwrap();
        assert_eq!(
            region_ownership_get(hwnd).unwrap().unwrap().state,
            REGION_STATE_CLEARING
        );
        region_ownership_set_state(hwnd, REGION_STATE_CLEARED).unwrap();
        assert!(
            !region_ownership_list()
                .unwrap()
                .iter()
                .any(|r| r.hwnd == hwnd)
        );
        region_ownership_delete(hwnd).unwrap();
        assert!(region_ownership_get(hwnd).unwrap().is_none());
        let _ = std::fs::remove_file(&p);
    }
}
