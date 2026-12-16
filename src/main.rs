mod alpha;
mod backend;
// Shared with build.rs through #[path]; compiled here for the unit tests only.
#[cfg(test)]
mod build_info;
mod config_watch;
mod cue;
mod daemon;
mod db;
mod diag;
mod fault;
mod flagger;
mod gpu;
mod group_badge;
mod guide;
mod input;
mod install;
mod note;
mod obs;
mod perf;
mod recorder;
mod region;
mod render;
mod settings_model;
mod settings_ui;
mod settings_view;
#[cfg(test)]
mod sim_tests;
mod theme;
mod tray;
mod watchdog;
mod win32;
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle},
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{Pipes::*, Threading::*},
    UI::HiDpi::*,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
/// CLI output that never panics. `println!` panics when stdout is a closed pipe ("failed printing to stdout: The pipe
/// has been ended", os error 109): a caller that stops reading (a script piping to `Select-Object -First`, a killed
/// parent) crashed `planor` and wrote crash.log (N-030 bundle). Write errors are ignored instead.
macro_rules! println {
    () => { $crate::out_line(::std::io::stdout(), "") };
    ($($arg:tt)*) => { $crate::out_line(::std::io::stdout(), &format!($($arg)*)) };
}
/// Write `line` and a newline to `w`, ignoring errors (closed pipe, no console).
pub(crate) fn out_line(mut w: impl std::io::Write, line: &str) {
    let _ = writeln!(w, "{line}");
    let _ = w.flush();
}
/// Optional isolation suffix so test daemons never share the pipe or mutex of a real session.
fn instance() -> String {
    std::env::var("PLANOR_INSTANCE")
        .map(|v| format!("-{v}"))
        .unwrap_or_default()
}
/// Test mode disables OS-wide global hotkeys, raw input registration, low-level hooks, and
/// interactive Win+W note popups so isolated test daemons can coexist with the user's real daemon.
pub(crate) fn test_mode() -> bool {
    if let Ok(v) = std::env::var("PLANOR_TEST_MODE") {
        if v == "1" || v.eq_ignore_ascii_case("true") {
            return true;
        }
        if v == "0" || v.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    !instance().is_empty()
}
fn pipe_name() -> String {
    format!(r"\\.\pipe\planor-ipc{}", instance())
}
const EXAMPLE: &str = include_str!("../planor.example.toml");
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn folder(var: &str) -> Result<PathBuf> {
    let dir =
        PathBuf::from(std::env::var_os(var).ok_or("missing profile directory")?).join("planor");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}
fn config() -> Result<toml::Value> {
    db::load_active_config()
}
/// Choices for the settings that take one of a few words (offered by the settings window).
pub(crate) fn choices(key: &str) -> Option<&'static [&'static str]> {
    match key {
        "curve" => Some(&["ease_out_cubic", "spring"]),
        "reduced_motion_scope" => Some(&["all", "effects"]),
        "drag_stack_modifier" => Some(&["Shift", "Ctrl", "Alt"]),
        "video_codec" => Some(&["lz4_delta", "lz4_bgra", "png"]),
        "auto_flagger_level" => Some(&["off", "light", "standard", "deep", "full"]),
        _ => None,
    }
}
/// Keys removed in Milestone 4.8 (#111, #112): an old config that still sets them loads without a warning.
#[cfg(test)]
pub(crate) const REMOVED_KEYS: &[&str] = &[
    "stack_zone_percent",
    "swipe_drag_cross_monitors",
    "drop_target_color",
    "group_hover_color",
    "drag_vacancy_delay_ms",
    "drag_dwell_ms",
    "max_log_mb",
    "max_log_files",
];

/// Largest accepted integer for setting `k` (the single source for validation, stepping and range hints).
pub(crate) fn int_max(k: &str) -> i64 {
    match k {
        "drag_edge_scroll_percent" => 40,
        "video_fps" => 60,
        "video_scale_percent" => 100,
        "pre_window_sec" | "post_window_sec" => 600,
        "max_db_mb" => 16384,
        "hold_preview_ms" => 10000,
        _ => 100000,
    }
}
/// Whether `v` may replace the default `old` for setting `k`: same type, sane range, a known word, a
/// `#RRGGBB` colour. Shared by the daemon config merge and the settings window.
pub(crate) fn valid_value(k: &str, old: &toml::Value, v: &toml::Value) -> bool {
    let int_ok = |n: i64| (0..=int_max(k)).contains(&n);
    let typed = old.type_str() == v.type_str()
        && v.as_integer().is_none_or(int_ok)
        && v.as_float().is_none_or(|n| {
            n.is_finite()
                && n > 0.
                && (k != "default_tile_share" || n <= 1.)
                && (k != "drag_opacity" || (0.2..=1.0).contains(&n))
        });
    let known = match (choices(k), k) {
        (Some(c), _) => v.as_str().is_some_and(|s| c.contains(&s)),
        (None, k) if k.ends_with("_color") => v.as_str().is_some_and(|v| {
            v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit())
        }),
        _ => true,
    };
    typed && known
}
#[cfg(test)]
fn parse(s: &str) -> Result<toml::Value> {
    let mut cfg = toml::from_str::<toml::Value>(EXAMPLE)?;
    let incoming = toml::from_str::<toml::Table>(s)?;
    for (section, value) in incoming {
        if section == "rules" {
            if let Some(rows) = value.as_array() {
                cfg["rules"] = toml::Value::Array(
                    rows.iter()
                        .filter(|r| {
                            matches!(
                                r.get("action").and_then(|v| v.as_str()),
                                Some("ignore" | "float" | "tile")
                            ) && ["process", "class"]
                                .iter()
                                .any(|k| r.get(*k).and_then(|v| v.as_str()).is_some())
                        })
                        .cloned()
                        .collect(),
                )
            }
            continue;
        }
        let Some(base) = cfg.get_mut(&section).and_then(|v| v.as_table_mut()) else {
            eprintln!("unknown config section");
            continue;
        };
        if let Some(table) = value.as_table() {
            for (k, v) in table {
                if let Some(old) = base.get_mut(k)
                    && valid_value(k, old, v)
                {
                    *old = v.clone();
                    continue;
                }
                if REMOVED_KEYS.contains(&k.as_str()) {
                    continue; // removed in 4.8: dropped silently, never an error
                }
                eprintln!("ignored invalid config key in {section}")
            }
        }
    }
    Ok(cfg)
}
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Command>,
}
#[derive(Subcommand, Serialize, Deserialize, Debug)]
enum Command {
    Start,
    /// Open the Win+W note box in the foreground (for screenshots and checks).
    #[command(hide = true)]
    Note,
    Stop,
    Reload,
    Pause,
    Resume,
    Pin,
    PullOrphans,
    /// Trigger a hotkey action over IPC (for isolated test mode without global hotkeys).
    Key {
        name: String,
    },
    /// Dump current monitors, strips, tiles, parked/pinned/orphan windows.
    State {
        #[arg(long)]
        json: bool,
    },
    /// Inspect timing spans, process/thread telemetry, and budgets, or export a QPC Chrome trace.
    Perf {
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        trace: Option<PathBuf>,
        #[arg(long)]
        seconds: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        bundle: Option<PathBuf>,
        /// Compute the perf report or Chrome trace offline from an `obs.jsonl` file.
        #[arg(long)]
        from_obs: Option<PathBuf>,
    },
    Autostart {
        mode: Switch,
    },
    /// Observation stream for verification runs: every trace line, span, counter and render frame on the QPC
    /// clock into <dir>/obs.jsonl (see docs/VISUAL_VERIFICATION_PLAN.md).
    Obs {
        #[command(subcommand)]
        action: ObsAction,
    },
    Diag {
        #[command(subcommand)]
        action: Diagnostic,
    },
    /// Record real touchpad gestures into a fixture file the tests replay (landscape and portrait).
    Gestures {
        #[command(subcommand)]
        action: GestureAction,
    },
    /// Open the settings window (the planor.toml in the roaming AppData planor folder).
    Settings,
    /// Same as `settings` (kept so older habits and scripts keep working).
    Config,
    /// Manage and query the unified portable SQLite database (planor.db).
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// List (or with --confirm clear) windows a previous Planor process left with a hiding-region
    /// marker. Runs locally in this CLI process, not through the daemon.
    RepairRegions {
        /// Clear each listed window's hiding region and marker, restoring it to a visible size first.
        #[arg(long)]
        confirm: bool,
    },
}
#[derive(Subcommand, Serialize, Deserialize, Debug)]
enum ObsAction {
    Start {
        dir: PathBuf,
    },
    Stop,
    Status,
    /// Return a valid `obs.jsonl` snapshot of the daemon's recent in-memory trace/span/counter rings.
    Snapshot {
        #[arg(long)]
        seconds: Option<u64>,
    },
}
#[derive(Subcommand, Serialize, Deserialize, Debug)]
enum GestureAction {
    /// Capture every touchpad frame the daemon sees for `seconds`, then write `out` (events.jsonl format).
    Record {
        /// Short name, e.g. "scroll-right-slow"; used in the file name.
        name: String,
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        /// Output file (default: %LOCALAPPDATA%\planor\gestures\<stamp>-<name>.jsonl).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Record only: Planor does not act on the gestures while recording.
        #[arg(long)]
        passive: bool,
    },
    /// Guided session: a window on top walks through every gesture (1-5 fingers, taps, clicks, all
    /// directions) while the daemon records them, marked step by step.
    Guide {
        #[arg(default_value = "guided")]
        name: String,
        /// Seconds per step (plus 2 s to get ready).
        #[arg(long, default_value_t = 6)]
        step_seconds: u64,
        /// Let Planor act on the gestures while recording (default: record only).
        #[arg(long)]
        live: bool,
        /// Which steps: "full" (every gesture, record only), "topup" (what the first session missed, Planor
        /// live) or "group" (grouping, rolling and a slow swipe, 20 s per step, Planor live).
        #[arg(long, default_value = "full")]
        set: String,
    },
    /// Name every gesture in a recording (fingers, tap/swipe/drag/scroll/pinch/circle, direction, pace) and,
    /// for a guided one, check each against its step's instruction.
    Analyze { file: PathBuf },
    /// Play a recording's gestures into the running daemon at their recorded speed, as if the touchpad sent
    /// them (only gestures done as instructed; --step keeps the guided steps whose label contains it).
    Replay {
        file: PathBuf,
        #[arg(long)]
        step: Option<String>,
        /// Pause between gestures, ms.
        #[arg(long, default_value_t = 600)]
        gap_ms: u64,
    },
    /// Add a step label to the running recording.
    Mark { text: String },
    /// Finish the running recording now and write it.
    Stop,
}
#[derive(Subcommand, Serialize, Deserialize, Debug)]
enum Diagnostic {
    On,
    Off,
    Live,
    Export { path: PathBuf },
}
#[derive(Subcommand, Serialize, Deserialize, Debug)]
enum DbAction {
    /// Print the active planor.db path.
    Path,
    /// Print a concise LLM-friendly summary of planor.db (sizes, counts, recent notes, marks, slow spans).
    Summary {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// List Win+W notes and watchdog stall incidents with their 2-minute evidence counts.
    Incidents {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Extract an incident's note, screenshot PNG, state/perf JSON, traces, marks, and optional decoded video frames.
    DumpIncident {
        id: i64,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        frames: bool,
    },
    /// Export a clean standalone copy of planor.db (safe while daemon is running).
    Export { dest: PathBuf },
    /// Validate and import a .db file, replacing the active planor.db and hot-reloading the daemon.
    Import { src: PathBuf },
    /// Run a read-only SQL SELECT query against planor.db and print compact JSON rows.
    Sql {
        query: String,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Prune expired unpinned rolling rows and run incremental vacuum.
    Prune,
    /// Delete a saved Win+W note (and unpin its linked note incident evidence).
    DeleteNote { id: i64 },
    /// Delete all saved Win+W notes (and unpin their linked note incident evidence).
    ClearNotes,
    /// Set a [diagnostics] setting in planor.db and reload the running daemon.
    SetDiag { key: String, value: String },
    /// Run a premade agent diagnostic query preset (`list`, `health`, `screens`, `apps`, `elevated`, `crashes`, `stalls`, `spans`, `counters`, `notes`, `incident`, `latency`, `settings`, `timeline`, `sessions`).
    Q {
        preset: String,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        incident: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Run a one-shot health & environment doctor report against planor.db.
    Doctor {
        #[arg(long)]
        db: Option<PathBuf>,
    },
}
#[derive(ValueEnum, Clone, Serialize, Deserialize, Debug)]
enum Switch {
    On,
    Off,
}
fn identity_acl() -> Result<*mut std::ffi::c_void> {
    unsafe {
        let mut handle = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let _token = File::from_raw_handle(handle);
        let mut size = 0;
        GetTokenInformation(handle, TokenUser, null_mut(), 0, &mut size);
        let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(handle, TokenUser, buf.as_mut_ptr().cast(), size, &mut size) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut ptr = null_mut();
        if ConvertSidToStringSidW((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, &mut ptr) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        LocalFree(ptr.cast());
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(&format!("D:P(A;;GRGW;;;{sid})S:(ML;;NW;;;ME)")).as_ptr(),
            1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(sd)
    }
}
fn pipe(name: &str) -> Result<File> {
    unsafe {
        let sd = identity_acl()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as _,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            4096,
            0,
            &sa,
        );
        let err = io::Error::last_os_error();
        LocalFree(sd);
        if h == INVALID_HANDLE_VALUE {
            return Err(err.into());
        }
        Ok(File::from_raw_handle(h))
    }
}
fn frame(f: &mut File, data: &[u8]) -> Result<()> {
    f.write_all(&(u32::try_from(data.len())?).to_le_bytes())?;
    f.write_all(data)?;
    Ok(())
}
fn read_frame(f: &mut File) -> Result<Vec<u8>> {
    let mut size = [0; 4];
    f.read_exact(&mut size)?;
    let n = u32::from_le_bytes(size);
    if n > 16_777_216 {
        return Err("oversized IPC message".into());
    }
    let mut data = vec![0; n as usize];
    f.read_exact(&mut data)?;
    Ok(data)
}
struct PipeServer {
    file: File,
    connected: bool,
    reply: Vec<u8>,
    sent: usize,
    started: std::time::Instant,
    closing: bool,
    pending: Option<(
        crossbeam_channel::Receiver<std::result::Result<String, String>>,
        bool,
    )>,
}
impl PipeServer {
    fn new(name: &str) -> Result<Self> {
        let file = pipe(name)?;
        let mode = PIPE_NOWAIT;
        if unsafe { SetNamedPipeHandleState(file.as_raw_handle(), &mode, null(), null()) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self {
            file,
            connected: false,
            reply: vec![],
            sent: 0,
            started: std::time::Instant::now(),
            closing: false,
            pending: None,
        })
    }
    fn has_pending_write(&self) -> bool {
        self.sent < self.reply.len()
    }
    fn has_pending_async(&self) -> bool {
        self.pending.is_some()
    }
    fn reset(&mut self) {
        unsafe {
            DisconnectNamedPipe(self.file.as_raw_handle());
        }
        self.connected = false;
        self.reply.clear();
        self.sent = 0;
        self.pending = None;
    }
    fn poll(&mut self, mut handle: impl FnMut(Command) -> Result<String>) -> Result<bool> {
        let h = self.file.as_raw_handle();
        if !self.connected {
            let ok = unsafe { ConnectNamedPipe(h, null_mut()) };
            if ok == 0 {
                match unsafe { GetLastError() } {
                    ERROR_PIPE_LISTENING => return Ok(false),
                    ERROR_PIPE_CONNECTED => (),
                    ERROR_NO_DATA => {
                        self.reset();
                        return Ok(self.closing);
                    }
                    _ => return Err(io::Error::last_os_error().into()),
                }
            }
            self.connected = true;
            self.started = std::time::Instant::now()
        }
        let mut _span: Option<perf::SpanGuard> = None;
        let mut available = 0;
        let mut prefix = [0; 4];
        let mut n = 0;
        let max_secs = if self.pending.is_some() { 35 } else { 10 };
        if unsafe {
            PeekNamedPipe(
                h,
                prefix.as_mut_ptr().cast(),
                4,
                &mut n,
                &mut available,
                null_mut(),
            )
        } == 0
            || self.started.elapsed().as_secs() > max_secs
        {
            self.reset();
            return Ok(self.closing);
        }
        if self.reply.is_empty()
            && let Some((ref rx, _)) = self.pending
        {
            match rx.try_recv() {
                Ok(mut result) => {
                    let reload_on_ok = self.pending.take().is_some_and(|(_, r)| r);
                    _span = Some(perf::SpanGuard::new(perf::SpanKind::DaemonIpc));
                    if reload_on_ok
                        && result.is_ok()
                        && let Err(e) = handle(Command::Reload)
                    {
                        result = Err(e.to_string());
                    }
                    let body = serde_json::to_vec(&result)?;
                    self.reply
                        .extend_from_slice(&(body.len() as u32).to_le_bytes());
                    self.reply.extend(body);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(false),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.pending = None;
                    let result: std::result::Result<String, String> =
                        Err("background database command terminated unexpectedly".into());
                    let body = serde_json::to_vec(&result)?;
                    self.reply
                        .extend_from_slice(&(body.len() as u32).to_le_bytes());
                    self.reply.extend(body);
                }
            }
        }
        if self.reply.is_empty() && self.pending.is_none() && n == 4 {
            let len = u32::from_le_bytes(prefix);
            if len > 65536 {
                self.reset();
                return Ok(false);
            }
            if available >= 4 + len {
                _span = Some(perf::SpanGuard::new(perf::SpanKind::DaemonIpc));
                let parsed = read_frame(&mut self.file)
                    .and_then(|data| Ok(serde_json::from_slice::<Command>(&data)?));
                match parsed {
                    Ok(Command::Db {
                        action: DbAction::Export { dest },
                    }) => {
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        let _ =
                            std::thread::Builder::new()
                                .name("db-export".into())
                                .spawn(move || {
                                    let res = crate::db::export_live(dest.clone())
                                        .map(|()| format!("exported {}", dest.display()));
                                    let _ = tx.send(res);
                                });
                        self.pending = Some((rx, false));
                        return Ok(false);
                    }
                    Ok(Command::Db {
                        action: DbAction::Import { src },
                    }) => {
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        let _ =
                            std::thread::Builder::new()
                                .name("db-import".into())
                                .spawn(move || {
                                    crate::recorder::stop();
                                    let res = crate::db::import_live(src.clone()).map(|()| {
                                        format!("imported {} and reloaded", src.display())
                                    });
                                    let _ = tx.send(res);
                                });
                        self.pending = Some((rx, true));
                        return Ok(false);
                    }
                    Ok(Command::Db {
                        action: DbAction::Prune,
                    }) => {
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        let _ =
                            std::thread::Builder::new()
                                .name("db-prune".into())
                                .spawn(move || {
                                    let res = crate::db::prune_live().and_then(|stats| {
                                        serde_json::to_string_pretty(&stats)
                                            .map_err(|e| e.to_string())
                                    });
                                    let _ = tx.send(res);
                                });
                        self.pending = Some((rx, false));
                        return Ok(false);
                    }
                    Ok(Command::Db {
                        action: DbAction::DeleteNote { id },
                    }) => {
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        let _ = std::thread::Builder::new()
                            .name("db-delete-note".into())
                            .spawn(move || {
                                let res = crate::db::delete_note_live(id).and_then(|stats| {
                                    serde_json::to_string_pretty(&stats).map_err(|e| e.to_string())
                                });
                                let _ = tx.send(res);
                            });
                        self.pending = Some((rx, false));
                        return Ok(false);
                    }
                    Ok(Command::Db {
                        action: DbAction::ClearNotes,
                    }) => {
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        let _ = std::thread::Builder::new()
                            .name("db-clear-notes".into())
                            .spawn(move || {
                                let res = crate::db::delete_all_notes_live().and_then(|stats| {
                                    serde_json::to_string_pretty(&stats).map_err(|e| e.to_string())
                                });
                                let _ = tx.send(res);
                            });
                        self.pending = Some((rx, false));
                        return Ok(false);
                    }
                    other => {
                        let result = other
                            .and_then(|cmd| {
                                let stop = matches!(cmd, Command::Stop)
                                    || matches!(&cmd, Command::Key { name } if name == "panic_exit");
                                let result = handle(cmd);
                                self.closing = stop && result.is_ok();
                                result
                            })
                            .map_err(|e| e.to_string());
                        let body = serde_json::to_vec(&result)?;
                        self.reply
                            .extend_from_slice(&(body.len() as u32).to_le_bytes());
                        self.reply.extend(body)
                    }
                }
            }
        }
        if self.sent < self.reply.len() && _span.is_none() {
            _span = Some(perf::SpanGuard::new(perf::SpanKind::DaemonIpc));
        }
        while self.sent < self.reply.len() {
            match self.file.write(&self.reply[self.sent..]) {
                Ok(0) => break,
                Ok(n) => self.sent += n,
                Err(e)
                    if e.raw_os_error() == Some(ERROR_NO_DATA as i32)
                        || e.kind() == io::ErrorKind::WouldBlock =>
                {
                    break;
                }
                Err(e)
                    if matches!(
                        e.raw_os_error().map(|c| c as u32),
                        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                    ) =>
                {
                    self.reset();
                    return Ok(self.closing);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    }
}
fn client(name: &str, cmd: &Command) -> Result<String> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut file = loop {
        match OpenOptions::new().read(true).write(true).open(name) {
            Ok(f) => break f,
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && std::time::Instant::now() < until =>
            {
                unsafe {
                    WaitNamedPipeW(wide(name).as_ptr(), 50);
                }
                std::thread::yield_now()
            }
            Err(e) => return Err(e.into()),
        }
    };
    frame(&mut file, &serde_json::to_vec(cmd)?)?;
    let response: std::result::Result<String, String> =
        serde_json::from_slice(&read_frame(&mut file)?)?;
    Ok(response?)
}
fn main() -> Result<()> {
    // Panics in any thread are appended to crash.log (the daemon usually runs without a console).
    std::panic::set_hook(Box::new(|info| {
        let line = format!("{info}\n{}\n", std::backtrace::Backtrace::force_capture());
        eprintln!("{line}");
        if let Ok(dir) = folder("LOCALAPPDATA") {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("crash.log"))
                .and_then(|mut f| io::Write::write_all(&mut f, line.as_bytes()));
        }
    }));
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let build = unsafe {
        let mut info = [0u32; 71];
        info[0] = 284;
        unsafe extern "system" {
            fn RtlGetVersion(info: *mut u32) -> i32;
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {}
        if RtlGetVersion(info.as_mut_ptr()) < 0 || info[1] != 10 || info[70].to_le_bytes()[2] != 1 {
            0
        } else {
            info[3]
        }
    };
    if build < 26300 {
        return Err("Windows build 26300 or newer required".into());
    }
    let cmd = Cli::parse().cmd.unwrap_or(Command::Start);
    match cmd {
        Command::Start => daemon::run(),
        Command::Autostart { mode } => install::set_autostart(matches!(mode, Switch::On)),
        Command::Diag {
            action: Diagnostic::Export { ref path },
        } => {
            fs::write(path, client(&pipe_name(), &cmd)?)?;
            Ok(())
        }
        Command::Diag {
            action: Diagnostic::Live,
        } => loop {
            println!("{}", client(&pipe_name(), &cmd)?);
            std::thread::sleep(std::time::Duration::from_secs(1))
        },
        Command::Perf {
            from_obs: Some(ref obs_path),
            ref trace,
            seconds,
            json,
            ..
        } => {
            if let Some(out_path) = trace {
                let payload =
                    serde_json::to_string(&perf::chrome_trace_from_obs(obs_path, seconds)?)?;
                if out_path.as_os_str() == "-" {
                    println!("{payload}");
                } else {
                    if let Some(parent) = out_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(out_path, payload)?;
                    println!("{}", out_path.display());
                }
            } else {
                let report = perf::report_from_obs(obs_path)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("{}", perf::format_summary(&report));
                }
            }
            Ok(())
        }
        Command::Perf {
            bundle: Some(ref dir),
            seconds,
            ..
        } => {
            fs::create_dir_all(dir)?;
            let state_json = client(&pipe_name(), &Command::State { json: true })?;
            let perf_json = client(
                &pipe_name(),
                &Command::Perf {
                    reset: false,
                    trace: None,
                    seconds,
                    json: true,
                    bundle: None,
                    from_obs: None,
                },
            )?;
            let trace_json = client(
                &pipe_name(),
                &Command::Perf {
                    reset: false,
                    trace: Some(PathBuf::from("-")),
                    seconds: seconds.or(Some(15)),
                    json: false,
                    bundle: None,
                    from_obs: None,
                },
            )?;
            let obs_jsonl = client(
                &pipe_name(),
                &Command::Obs {
                    action: ObsAction::Snapshot {
                        seconds: seconds.or(Some(30)),
                    },
                },
            )
            .unwrap_or_default();
            fs::write(dir.join("state.json"), state_json)?;
            fs::write(dir.join("perf.json"), perf_json)?;
            fs::write(dir.join("perf.trace.json"), trace_json)?;
            if !obs_jsonl.is_empty() {
                fs::write(dir.join("obs.jsonl"), obs_jsonl)?;
            }
            if let Ok(exe) = std::env::current_exe() {
                let candidates = [
                    exe.parent().map(|d| d.join("planor-rec.exe")),
                    Some(
                        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("tools/planor-rec-bin/planor-rec.exe"),
                    ),
                ];
                if let Some(rec) = candidates.into_iter().flatten().find(|p| p.is_file()) {
                    let _ = std::process::Command::new(rec)
                        .args(["dump", "--out"])
                        .arg(dir.join("video"))
                        .args(["--reason", "perf-bundle", "--pipe", "ring"])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            println!("{}", dir.display());
            Ok(())
        }
        Command::Perf {
            trace: Some(ref path),
            seconds,
            ..
        } => {
            let payload = client(
                &pipe_name(),
                &Command::Perf {
                    reset: false,
                    trace: Some(path.clone()),
                    seconds,
                    json: false,
                    bundle: None,
                    from_obs: None,
                },
            )?;
            if path.as_os_str() == "-" {
                println!("{payload}");
            } else {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(path, payload)?;
                println!("{}", path.display());
            }
            Ok(())
        }
        Command::Stop => match client(&pipe_name(), &cmd) {
            Ok(reply) => {
                println!("{reply}");
                Ok(())
            }
            Err(_) => {
                // No daemon is listening: it crashed, was killed, or its console was closed. Restore
                // whatever its journal still holds so no window stays parked off-screen.
                let restored = daemon::recover()?;
                println!(
                    "no daemon running; restored {restored} window(s) from the recovery journal"
                );
                Ok(())
            }
        },
        Command::Note => {
            unsafe { note::run() };
            Ok(())
        }
        Command::Settings | Command::Config => settings_ui::run(&db::resolve_db_path()?),
        Command::Db { action } => handle_db_cli(action),
        Command::RepairRegions { confirm } => handle_repair_regions(confirm),
        Command::Gestures {
            action:
                GestureAction::Record {
                    name,
                    seconds,
                    out,
                    passive,
                },
        } => record_gestures(name, seconds, out, passive),
        Command::Gestures {
            action:
                GestureAction::Guide {
                    name,
                    step_seconds,
                    live,
                    set,
                },
        } => guide::run(name, step_seconds, live, set),
        Command::Gestures {
            action: GestureAction::Analyze { file },
        } => analyze_gestures(&file),
        _ => {
            println!("{}", client(&pipe_name(), &cmd)?);
            Ok(())
        }
    }
}
/// `planor gestures record <name>`: the daemon captures every touchpad frame it sees for `seconds` and
/// writes them (events.jsonl, plus a meta line) to the output file; this side waits and summarises.
/// `planor gestures analyze <file>`: what each gesture was, step by step.
fn analyze_gestures(file: &std::path::Path) -> Result<()> {
    use planor::replay::{fits, identify, parse_events_jsonl, segments};
    let text = fs::read_to_string(file)?;
    let events = parse_events_jsonl(&text);
    let segs = segments(&events);
    // Clicks per step, from the `button` lines (not part of the replay events).
    let mut clicks: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut label = String::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match v["kind"].as_str() {
            Some("mark") => {
                let m = v["text"].as_str().unwrap_or("");
                if !m.starts_with("end ") {
                    label = m.to_string()
                }
            }
            Some("button") if v["down"].as_bool() == Some(true) => clicks
                .entry(label.clone())
                .or_default()
                .push(v["button"].as_str().unwrap_or("?").to_string()),
            _ => (),
        }
    }
    let (mut ok, mut off, mut current) = (0, 0, None::<String>);
    for s in &segs {
        if current.as_deref() != Some(&s.label) {
            current = Some(s.label.clone());
            let c = clicks
                .get(&s.label)
                .map(|c| format!("   clicks: {}", c.join(" ")))
                .unwrap_or_default();
            println!(
                "\n{}{c}",
                if s.label.is_empty() {
                    "(no step)"
                } else {
                    &s.label
                }
            );
        }
        let g = identify(s);
        let guided = !s.label.is_empty();
        // Made in the get-ready gap: it may be finishing the previous step instead of starting this one.
        let late = !s.previous.is_empty() && !fits(&s.label, &g) && fits(&s.previous, &g);
        let good = !guided || late || fits(&s.label, &g);
        if guided {
            if good { ok += 1 } else { off += 1 }
        }
        println!(
            "  {} {:<34} travel ({:>5.0}, {:>5.0})  {:>5.0} ms{}",
            if !guided {
                " "
            } else if good {
                "ok"
            } else {
                "--"
            },
            g.name(),
            g.dx,
            g.dy,
            g.ms,
            if late {
                "   (late, belongs to the step before)"
            } else {
                ""
            }
        );
    }
    println!(
        "\n{} gestures: {ok} as instructed, {off} different from the step (\"--\").",
        segs.len()
    );
    Ok(())
}

/// `planor repair-regions [--confirm]`: report-only legacy marker sweep and user-confirmed repair.
/// Runs locally in the CLI process (never through the daemon) so it works with no daemon running.
fn handle_repair_regions(confirm: bool) -> Result<()> {
    let outcomes = win32::repair_marked_regions(confirm);
    if outcomes.is_empty() {
        println!("no windows with a Planor hiding-region marker");
    } else {
        for outcome in &outcomes {
            println!("{}", outcome.line(confirm));
        }
        if !confirm {
            println!(
                "report only; rerun with --confirm to clear these {} window(s)",
                outcomes.len()
            );
        }
    }
    let alpha_lines = daemon::repair_journal_drag_alpha(confirm)?;
    for line in &alpha_lines {
        println!("{line}");
    }
    if !confirm && !alpha_lines.is_empty() {
        println!(
            "report only; rerun with --confirm to restore these {} drag-opacity journal entries",
            alpha_lines.len()
        );
    }
    Ok(())
}

fn handle_db_cli(action: DbAction) -> Result<()> {
    match action {
        DbAction::Path => {
            println!("{}", db::resolve_db_path()?.display());
            Ok(())
        }
        DbAction::Summary { db, json } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            let s = db::build_summary(&path)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                println!("{}", db::format_summary_text(&s));
            }
            Ok(())
        }
        DbAction::Incidents { db, limit, json } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            let list = db::list_incidents(&path, limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("No incidents or notes recorded in {}", path.display());
            } else {
                for row in &list {
                    println!(
                        "#{} [{}] {} ({}) traces={} marks={} rf={} vf={} {}",
                        row["id"],
                        row["kind"].as_str().unwrap_or(""),
                        row["slug"].as_str().unwrap_or(""),
                        row["status"].as_str().unwrap_or(""),
                        row["trace_count"],
                        row["mark_count"],
                        row["render_frame_count"],
                        row["video_frame_count"],
                        row["note_text"].as_str().unwrap_or(""),
                    );
                }
            }
            Ok(())
        }
        DbAction::DumpIncident {
            id,
            db,
            out,
            frames,
        } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            println!("{}", db::dump_incident(&path, id, &out, frames)?);
            Ok(())
        }
        DbAction::Export { dest } => {
            let cmd = Command::Db {
                action: DbAction::Export { dest: dest.clone() },
            };
            match client(&pipe_name(), &cmd) {
                Ok(msg) => {
                    println!("{msg}");
                    Ok(())
                }
                Err(_) => {
                    let path = db::resolve_db_path()?;
                    db::export_db_file(&path, &dest).map_err(io::Error::other)?;
                    println!("exported {} -> {}", path.display(), dest.display());
                    Ok(())
                }
            }
        }
        DbAction::Import { src } => {
            let cmd = Command::Db {
                action: DbAction::Import { src: src.clone() },
            };
            match client(&pipe_name(), &cmd) {
                Ok(msg) => {
                    println!("{msg}");
                    Ok(())
                }
                Err(_) => {
                    let path = db::resolve_db_path()?;
                    db::import_db_file_offline(&path, &src).map_err(io::Error::other)?;
                    println!("imported {} -> {}", src.display(), path.display());
                    Ok(())
                }
            }
        }
        DbAction::Sql { query, db, limit } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            println!("{}", db::query_readonly_json(&path, &query, limit)?);
            Ok(())
        }
        DbAction::Prune => {
            let cmd = Command::Db {
                action: DbAction::Prune,
            };
            match client(&pipe_name(), &cmd) {
                Ok(msg) => println!("{msg}"),
                Err(_) => {
                    let stats = db::prune_live().map_err(io::Error::other)?;
                    println!("{}", serde_json::to_string_pretty(&stats)?);
                }
            }
            Ok(())
        }
        DbAction::DeleteNote { id } => {
            let cmd = Command::Db {
                action: DbAction::DeleteNote { id },
            };
            match client(&pipe_name(), &cmd) {
                Ok(msg) => println!("{msg}"),
                Err(_) => {
                    let path = db::resolve_db_path()?;
                    let stats = db::delete_note_offline(&path, id).map_err(io::Error::other)?;
                    println!("{}", serde_json::to_string_pretty(&stats)?);
                }
            }
            Ok(())
        }
        DbAction::ClearNotes => {
            let cmd = Command::Db {
                action: DbAction::ClearNotes,
            };
            match client(&pipe_name(), &cmd) {
                Ok(msg) => println!("{msg}"),
                Err(_) => {
                    let path = db::resolve_db_path()?;
                    let stats = db::delete_all_notes_offline(&path).map_err(io::Error::other)?;
                    println!("{}", serde_json::to_string_pretty(&stats)?);
                }
            }
            Ok(())
        }
        DbAction::SetDiag { key, value } => {
            let example: toml::Value = toml::from_str(EXAMPLE)?;
            let def = example
                .get("diagnostics")
                .and_then(|t| t.get(&key))
                .ok_or_else(|| format!("unknown diagnostics key: {key}"))?;
            let parsed = match def {
                toml::Value::Boolean(_) => toml::Value::Boolean(matches!(
                    value.to_ascii_lowercase().as_str(),
                    "true" | "1" | "on" | "yes"
                )),
                toml::Value::Integer(_) => toml::Value::Integer(value.parse::<i64>()?),
                toml::Value::Float(_) => toml::Value::Float(value.parse::<f64>()?),
                toml::Value::String(_) => toml::Value::String(value.clone()),
                _ => return Err("unsupported setting type".into()),
            };
            if !valid_value(&key, def, &parsed) {
                return Err(format!("invalid value {value:?} for diagnostics.{key}").into());
            }
            let path = db::resolve_db_path()?;
            db::set_setting(&path, "diagnostics", &key, &parsed)?;
            let _ = client(&pipe_name(), &Command::Reload);
            println!("diagnostics.{key} = {parsed}");
            Ok(())
        }
        DbAction::Q {
            preset,
            db,
            incident,
            limit,
        } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            println!(
                "{}",
                db::run_premade_query(&path, &preset, incident, limit)?
            );
            Ok(())
        }
        DbAction::Doctor { db } => {
            let path = db.unwrap_or(db::resolve_db_path()?);
            println!("{}", db::run_doctor(&path)?);
            Ok(())
        }
    }
}
fn record_gestures(name: String, seconds: u64, out: Option<PathBuf>, passive: bool) -> Result<()> {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let out = match out {
        Some(p) => std::path::absolute(p)?,
        None => {
            let stamp = diag::stamp().replace([':', '.'], "");
            folder("LOCALAPPDATA")?
                .join("gestures")
                .join(format!("{stamp}-{slug}.jsonl"))
        }
    };
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir)?;
    }
    let _ = fs::remove_file(&out);
    let reply = client(
        &pipe_name(),
        &Command::Gestures {
            action: GestureAction::Record {
                name: slug,
                seconds,
                out: Some(out.clone()),
                passive,
            },
        },
    )?;
    println!("{reply}");
    println!(
        "Recording for {seconds} s: do the gesture(s) now on the touchpad (each one, then lift all fingers)."
    );
    let until = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while std::time::Instant::now() < until {
        let left = until
            .saturating_duration_since(std::time::Instant::now())
            .as_secs();
        print!("\r  {left:>3} s left ");
        let _ = io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // The daemon writes the file on its next tick.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !out.is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!();
    let text = fs::read_to_string(&out)
        .map_err(|e| format!("no recording written to {}: {e}", out.display()))?;
    let events = planor::replay::parse_events_jsonl(&text);
    let mut gestures = vec![];
    let mut fingers = 0;
    for e in &events {
        if let planor::replay::ReplayKind::Contacts(p) = &e.kind {
            if p.is_empty() {
                if fingers > 0 {
                    gestures.push(fingers)
                }
                fingers = 0;
            } else {
                fingers = fingers.max(p.len());
            }
        }
    }
    if fingers > 0 {
        gestures.push(fingers)
    }
    println!(
        "{} frames, {} gesture(s) ({}) -> {}",
        events.len(),
        gestures.len(),
        gestures
            .iter()
            .map(|f| format!("{f} fingers"))
            .collect::<Vec<_>>()
            .join(", "),
        out.display()
    );
    println!("Give this path to Claude to add it under tests/fixtures/gestures/recorded/.");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_reports_package_version() {
        let Err(err) = Cli::try_parse_from(["planor", "--version"]) else {
            panic!("--version must display the package version");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn malformed() {
        assert!(parse("[bad").is_err());
        assert_eq!(
            parse("[layout]\ngap_px=-4").unwrap()["layout"]["gap_px"].as_integer(),
            Some(6)
        )
    }
    #[test]
    fn round_trip() {
        let name = format!(r"\\.\pipe\planor-test-{}", std::process::id());
        let mut server = PipeServer::new(&name).unwrap();
        let worker = std::thread::spawn(move || -> Result<()> {
            while server.reply.is_empty() || server.sent < server.reply.len() {
                server.poll(|c| Ok(format!("{c:?}")))?;
                std::thread::yield_now()
            }
            unsafe {
                FlushFileBuffers(server.file.as_raw_handle());
            }
            Ok(())
        });
        assert_eq!(client(&name, &Command::Pause).unwrap(), "Pause");
        worker.join().unwrap().unwrap()
    }
    #[test]
    fn large_reply_round_trip() {
        let name = format!(r"\\.\pipe\planor-test-large-{}", std::process::id());
        let mut server = PipeServer::new(&name).unwrap();
        let big = "x".repeat(180_000);
        let expected = big.clone();
        let worker = std::thread::spawn(move || -> Result<()> {
            while !server.connected || server.reply.is_empty() || server.sent < server.reply.len() {
                server.poll(|_| Ok(big.clone()))?;
                std::thread::yield_now()
            }
            unsafe {
                FlushFileBuffers(server.file.as_raw_handle());
            }
            Ok(())
        });
        assert_eq!(client(&name, &Command::Pause).unwrap(), expected);
        worker.join().unwrap().unwrap()
    }
}
#[cfg(test)]
mod out_tests {
    /// A writer whose reader went away: every write fails like a closed pipe (os error 109).
    struct ClosedPipe;
    impl std::io::Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(109))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(109))
        }
    }
    #[test]
    fn cli_output_to_a_closed_pipe_does_not_panic() {
        // N-030 crash.log: `planor::main` panicked in `std::io::stdio::print_to` ("The pipe has been ended").
        super::out_line(ClosedPipe, "state");
        let mut buf = Vec::new();
        super::out_line(&mut buf, "ok");
        assert_eq!(buf, b"ok\n");
    }
}
