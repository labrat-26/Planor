use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation as F,
        Graphics::{Direct3D::*, Direct3D11::*, Dxgi::*},
    },
    core::Interface,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::LibraryLoader::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
struct Sentinel {
    hwnd: isize,
    join: Option<thread::JoinHandle<()>>,
}
/// Side of the magenta interior marker of `Sentinel::with_marker`.
const INTERIOR_MARKER_PX: i32 = 40;
/// The next `Sentinel::at` draws the interior marker from its very first paint (set by `with_marker`).
static MARKER_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The next `Sentinel::at` is grey, a colour the pixel scans do not look for (set by `plain`).
static PLAIN_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
unsafe extern "system" fn proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_ERASEBKGND || m == WM_PAINT || m == WM_PRINTCLIENT {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let dc = if m == WM_PAINT {
                BeginPaint(h, &mut ps)
            } else {
                w as HDC
            };
            let mut rect = RECT::default();
            GetClientRect(h, &mut rect);
            let prop = wide("Planor.Test.Brush");
            let custom = GetPropW(h, prop.as_ptr()) as HBRUSH;
            let brush = if !custom.is_null() {
                custom
            } else {
                GetClassLongPtrW(h, GCLP_HBRBACKGROUND) as HBRUSH
            };
            FillRect(dc, &rect, brush);
            // A window with an interior: a magenta square (INTERIOR_MARKER_PX) at client (20, 20). Its size and place show whether
            // what is drawn inside a window is shown 1:1 (never stretched, shifted or blank) while Planor animates it.
            if GetPropW(h, wide("Planor.Test.Marker").as_ptr()) as usize != 0 {
                let marker = CreateSolidBrush(0xff00ff);
                let square = RECT {
                    left: 20,
                    top: 20,
                    right: 20 + INTERIOR_MARKER_PX,
                    bottom: 20 + INTERIOR_MARKER_PX,
                };
                FillRect(dc, &square, marker);
                DeleteObject(marker as _);
                // Text inside too: stretched, shifted or flashing glyphs are what a person notices first.
                let text = wide("Planor interior: text stays 1:1");
                SetBkMode(dc, 1);
                TextOutW(dc, 20, 80, text.as_ptr(), (text.len() - 1) as i32);
            }
            if m == WM_PAINT {
                EndPaint(h, &ps);
            }
            return if m == WM_ERASEBKGND { 1 } else { 0 };
        }
    }
    if m == WM_WINDOWPOSCHANGING
        && unsafe { GetPropW(h, wide("Planor.Test.Minimum").as_ptr()) } as usize != 0
    {
        let pos = unsafe { &mut *(l as *mut WINDOWPOS) };
        if pos.flags & SWP_NOSIZE == 0 && pos.cx < 1300 {
            pos.cx = 1300;
        }
    }
    if m == WM_DESTROY {
        unsafe { RemovePropW(h, wide("Planor.Test.Marker").as_ptr()) };
        let prop = wide("Planor.Test.Brush");
        let custom = unsafe { RemovePropW(h, prop.as_ptr()) } as HBRUSH;
        if !custom.is_null() {
            unsafe { DeleteObject(custom as _) };
        }
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}
impl Sentinel {
    fn new(index: usize, owner: isize) -> Self {
        Self::at(index, owner, 50 + index as i32 * 60, 70)
    }
    /// A sentinel that also draws the magenta interior marker (`INTERIOR_MARKER_PX` square at client 20, 20) from its
    /// first paint. Sentinel 0 is magenta too, so a scenario using markers must not use index 0 for any window.
    fn with_marker(index: usize, owner: isize) -> Self {
        assert_ne!(index % 3, 0, "the marker is magenta, as sentinel 0");
        MARKER_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
        let s = Self::new(index, owner);
        MARKER_NEXT.store(false, std::sync::atomic::Ordering::SeqCst);
        s
    }
    /// A grey sentinel: a real tiled window that the colour scans of `Capture` do not see, so a scenario can use more
    /// than the three scannable colours (the plain ones are the windows it does not measure).
    fn plain(index: usize, owner: isize) -> Self {
        PLAIN_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
        let s = Self::new(index, owner);
        PLAIN_NEXT.store(false, std::sync::atomic::Ordering::SeqCst);
        s
    }
    /// Create a sentinel with its top-left at physical virtual-desktop coordinates (x, y).
    fn at(index: usize, owner: isize, x: i32, y: i32) -> Self {
        Self::at_rect(index, owner, x, y, 360, 240)
    }
    fn at_rect(index: usize, owner: isize, x: i32, y: i32, w: i32, h: i32) -> Self {
        Self::spawn(index, owner, x, y, w, h, 0)
    }
    /// A starting app that does not pump its message loop for `stall_ms` after it shows its
    /// window: the window is on screen at (x, y, w, h) but stays unpainted until the stall ends
    /// (N-061). The handle comes back right after `ShowWindow`, before the stall.
    fn slow_start(
        index: usize,
        owner: isize,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        stall_ms: u64,
    ) -> Self {
        Self::spawn(index, owner, x, y, w, h, stall_ms)
    }
    fn spawn(index: usize, owner: isize, x: i32, y: i32, w: i32, h: i32, stall_ms: u64) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let marker = MARKER_NEXT.load(std::sync::atomic::Ordering::SeqCst);
        let plain = PLAIN_NEXT.load(std::sync::atomic::Ordering::SeqCst);
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide(&format!("PlanorSentinel_p{}", std::process::id()));
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush(if plain {
                0x808080
            } else {
                [0xff00ff, 0xffff00, 0x00ffff][index % 3]
            });
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: inst,
                hbrBackground: brush,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            });
            let h = CreateWindowExW(
                0,
                name.as_ptr(),
                name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                x,
                y,
                w,
                h,
                owner as _,
                null_mut(),
                inst,
                null(),
            );
            // Attach this sentinel's colour brush before showing so the very first paint (and WGC's
            // first capture) uses this window's colour rather than sentinel 0's class background.
            SetPropW(h, wide("Planor.Test.Brush").as_ptr(), brush as HANDLE);
            if marker {
                SetPropW(h, wide("Planor.Test.Marker").as_ptr(), 1 as HANDLE);
            }
            ShowWindow(h, SW_SHOW);
            if stall_ms > 0 {
                // Report the visible window, then stall like a starting app that does not pump:
                // no UpdateWindow and no message loop, so the window stays unpainted.
                tx.send(h as isize).unwrap();
                thread::sleep(Duration::from_millis(stall_ms));
            }
            UpdateWindow(h);
            if stall_ms == 0 {
                tx.send(h as isize).unwrap();
            }
            let mut m = MSG::default();
            while !h.is_null() && GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        });
        let hwnd = rx.recv().unwrap();
        assert_ne!(hwnd, 0);
        // A new visible window normally becomes the foreground window, and every scenario relies on that (#93).
        // Under a foreground lock (another process received the last input inside the lock timeout, as with a
        // keep-awake helper that injects input) Windows leaves it behind the foreground window instead. Restore
        // the normal outcome rather than letting an unrelated window cover the sentinels and keep the focus.
        if unsafe { GetForegroundWindow() } as isize != hwnd {
            let _ = take_foreground(hwnd);
        }
        Self {
            hwnd,
            join: Some(join),
        }
    }
    fn rect(&self) -> [i32; 4] {
        let mut r = RECT::default();
        assert_ne!(unsafe { GetWindowRect(self.hwnd as _, &mut r) }, 0);
        [r.left, r.top, r.right, r.bottom]
    }
    fn placement(&self) -> [i32; 10] {
        let mut p = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as _,
            ..Default::default()
        };
        assert_ne!(unsafe { GetWindowPlacement(self.hwnd as _, &mut p) }, 0);
        [
            p.flags as _,
            p.showCmd as _,
            p.ptMinPosition.x,
            p.ptMinPosition.y,
            p.ptMaxPosition.x,
            p.ptMaxPosition.y,
            p.rcNormalPosition.left,
            p.rcNormalPosition.top,
            p.rcNormalPosition.right,
            p.rcNormalPosition.bottom,
        ]
    }
    fn visible(&self) -> RECT {
        let mut r = RECT::default();
        assert_eq!(
            unsafe {
                DwmGetWindowAttribute(
                    self.hwnd as _,
                    DWMWA_EXTENDED_FRAME_BOUNDS as _,
                    (&mut r as *mut RECT).cast(),
                    size_of::<RECT>() as _,
                )
            },
            0
        );
        r
    }
}
impl Drop for Sentinel {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.hwnd as _, WM_CLOSE, 0, 0) };
        self.join.take().unwrap().join().unwrap();
    }
}
const EXE: &str = env!("CARGO_BIN_EXE_planor");

#[derive(Clone)]
struct ActiveDaemon {
    inst: String,
    dir: PathBuf,
    test_mode: bool,
    animated: bool,
}
static ACTIVE_DAEMON: std::sync::Mutex<Option<ActiveDaemon>> = std::sync::Mutex::new(None);

fn set_active_daemon(inst: &str, dir: &Path, test_mode: bool, animated: bool) {
    if let Ok(mut g) = ACTIVE_DAEMON.lock() {
        *g = Some(ActiveDaemon {
            inst: inst.to_string(),
            dir: dir.to_path_buf(),
            test_mode,
            animated,
        });
    }
}
fn clear_active_daemon(inst: &str) {
    if let Ok(mut g) = ACTIVE_DAEMON.lock()
        && g.as_ref().is_some_and(|a| a.inst == inst) {
            *g = None;
        }
}
fn active_daemon() -> Option<ActiveDaemon> {
    ACTIVE_DAEMON.lock().ok().and_then(|g| g.clone())
}

fn artifacts_dir_for(fallback_label: &str) -> Option<PathBuf> {
    let base = std::env::var_os("PLANOR_KEEP_ARTIFACTS")?;
    if base.is_empty() {
        return None;
    }
    let test_name = std::env::var("PLANOR_TEST_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::thread::current()
                .name()
                .map(|s| s.replace("::", "-"))
                .filter(|s| !s.is_empty() && s != "main")
        })
        .unwrap_or_else(|| fallback_label.to_string());
    let safe: String = test_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(PathBuf::from(base).join(safe))
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    if !src.is_dir() {
        return;
    }
    let _ = fs::create_dir_all(dst);
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if from.is_dir() {
                copy_dir_recursive(&from, &to);
            } else {
                let _ = fs::copy(&from, &to);
            }
        }
    }
}

fn db_path(d: &Daemon) -> std::path::PathBuf {
    d.dir.join("planor/planor.db")
}

/// Rows in the recovery journal of the daemon dir `dir` (no DB yet = no rows).
fn journal_rows_at(dir: &Path) -> i64 {
    match rusqlite::Connection::open_with_flags(dir.join("planor/planor.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c.query_row("SELECT COUNT(*) FROM recovery_windows", [], |r| r.get(0)).unwrap_or(0),
        Err(_) => 0,
    }
}

/// Rows in the crash-recovery journal (`recovery_windows` in planor.db; recovery.json no longer exists).
fn journal_dump(d: &Daemon) -> String {
    let Ok(c) = rusqlite::Connection::open_with_flags(
        db_path(d),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return "no db".into();
    };
    let mut st = c
        .prepare("SELECT hwnd, raw_json FROM recovery_windows")
        .unwrap();
    st.query_map([], |r| {
        Ok(format!(
            "{}:{}",
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?
        ))
    })
    .unwrap()
    .flatten()
    .collect::<Vec<_>>()
    .join(" | ")
}

fn journal_rows(d: &Daemon) -> i64 {
    match rusqlite::Connection::open_with_flags(
        db_path(d),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(c) => c
            .query_row("SELECT COUNT(*) FROM recovery_windows", [], |r| r.get(0))
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// Seeds the recovery journal before the daemon starts: (hwnd, raw entry JSON).
fn seed_journal(d: &Daemon, rows: &[(isize, serde_json::Value)]) {
    std::fs::create_dir_all(db_path(d).parent().unwrap()).unwrap();
    let c = rusqlite::Connection::open(db_path(d)).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS recovery_windows (hwnd INTEGER PRIMARY KEY, rect_left INTEGER NOT NULL,          rect_top INTEGER NOT NULL, rect_right INTEGER NOT NULL, rect_bottom INTEGER NOT NULL, show_cmd INTEGER NOT NULL,          was_maximized INTEGER NOT NULL DEFAULT 0, desktop_id TEXT, raw_json TEXT NOT NULL, captured_at_ms INTEGER NOT NULL);",
    )
    .unwrap();
    for (hwnd, v) in rows {
        let rect = v["rect"].as_array().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO recovery_windows VALUES(?1,?2,?3,?4,?5,1,0,NULL,?6,0)",
            rusqlite::params![
                *hwnd as i64,
                rect[0].as_i64().unwrap(),
                rect[1].as_i64().unwrap(),
                rect[2].as_i64().unwrap(),
                rect[3].as_i64().unwrap(),
                v.to_string()
            ],
        )
        .unwrap();
    }
}

fn set_tile_on_startup(d: &Daemon, on: bool) {
    // Settings live in planor.db (planor.toml no longer exists); a seeded row survives the daemon's own seeding.
    std::fs::create_dir_all(db_path(d).parent().unwrap()).unwrap();
    let c = rusqlite::Connection::open(db_path(d)).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (section TEXT NOT NULL, key TEXT NOT NULL, value_type TEXT NOT NULL, \
         value TEXT NOT NULL, default_value TEXT, min_value TEXT, max_value TEXT, updated_at_ms INTEGER NOT NULL, \
         PRIMARY KEY (section, key));",
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO settings(section, key, value_type, value, updated_at_ms) VALUES('layout','tile_existing_on_startup','bool',?1,0)",
        [if on { "true" } else { "false" }],
    )
    .unwrap();
}

fn copy_daemon_evidence(planor_dir: &Path, dest_dir: &Path) {
    let _ = fs::create_dir_all(dest_dir);
    for name in [
        "obs.jsonl",
        "crash.log",
        "frames.0.log",
        "recovery.json",
        "planor.toml",
        // The daemon's own marks (JANK, STALL), spans and traces for the run.
        "planor.db",
    ] {
        let src = planor_dir.join(name);
        if src.is_file() {
            let _ = fs::copy(&src, dest_dir.join(name));
        }
    }
}

fn copy_recording_evidence(rec_dir: &Path, dest_dir: &Path) {
    let dst = dest_dir.join("rec");
    let _ = fs::create_dir_all(&dst);
    for name in [
        "watch.json",
        "run.db",
        "recorder.log",
        "events.jsonl",
        "meta.json",
    ] {
        let src = rec_dir.join(name);
        if src.is_file() {
            let _ = fs::copy(&src, dst.join(name));
        }
    }
    if let Ok(entries) = fs::read_dir(rec_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("evidence-") && s.ends_with(".png") {
                let _ = fs::copy(entry.path(), dst.join(&name));
            }
        }
    }
}

struct Daemon {
    p: Option<Child>,
    dir: PathBuf,
    inst: String,
    label: String,
    test_mode: bool,
    animated: bool,
    last_pid: Option<u32>,
}
impl Daemon {
    fn create(label: &str, test_mode: bool, animated: bool) -> Self {
        let dir = daemon_dir(label);
        fs::create_dir_all(dir.join("planor")).unwrap();
        let config = format!(
            "{}\n[[rules]]\nprocess={:?}\nclass={:?}\naction=\"tile\"\n[[rules]]\nclass=\"*\"\naction=\"ignore\"\n",
            config_for_test(include_str!("../../planor.example.toml"), animated),
            std::env::current_exe()
                .unwrap()
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap(),
            format!("PlanorSentinel_p{}", std::process::id())
        );
        fs::write(dir.join("planor/planor.toml"), config).unwrap();
        Self {
            dir,
            p: None,
            inst: format!("t{}-{label}", std::process::id()),
            label: label.to_string(),
            test_mode,
            animated,
            last_pid: None,
        }
    }
    fn new(label: &str) -> Self {
        let test_mode = std::env::var("PLANOR_TEST_MODE").as_deref() != Ok("0");
        let animated = std::env::var("PLANOR_KEEP_ANIM").as_deref() == Ok("1");
        Self::create(label, test_mode, animated)
    }
    fn new_animated(label: &str) -> Self {
        let test_mode = std::env::var("PLANOR_TEST_MODE").as_deref() != Ok("0");
        Self::create(label, test_mode, true)
    }
    fn new_with_hooks(label: &str) -> Self {
        let animated = std::env::var("PLANOR_KEEP_ANIM").as_deref() == Ok("1");
        Self::create(label, false, animated)
    }
    fn register_active(&self) {
        set_active_daemon(&self.inst, &self.dir, self.test_mode, self.animated);
    }
    fn start(&mut self) {
        if !self.test_mode {
            let running = Command::new("tasklist")
                .args(["/FI", "IMAGENAME eq planor.exe", "/NH"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).contains("planor.exe"))
                .unwrap_or(false);
            assert!(
                !running,
                "a real planor.exe is running; stop it first (global hotkeys cannot be isolated)"
            );
        }
        let child = Command::new(EXE)
            .env("PLANOR_INSTANCE", &self.inst)
            .env("PLANOR_TEST_MODE", if self.test_mode { "1" } else { "0" })
            .arg("start")
            .env("APPDATA", &self.dir)
            .env("LOCALAPPDATA", &self.dir)
            .spawn()
            .unwrap();
        self.last_pid = Some(child.id());
        self.p = Some(child);
        let until = Instant::now() + Duration::from_secs(8);
        while !self.call("reload") {
            assert!(
                self.p.as_mut().unwrap().try_wait().unwrap().is_none(),
                "daemon exited during startup"
            );
            assert!(Instant::now() < until, "pipe startup timeout");
            thread::sleep(Duration::from_millis(20))
        }
        self.register_active();
    }
    fn call_output(&self, args: &[&str]) -> std::process::Output {
        Command::new(EXE)
            .env("PLANOR_INSTANCE", &self.inst)
            .env("APPDATA", &self.dir)
            .env("LOCALAPPDATA", &self.dir)
            .args(args)
            .output()
            .expect("run planor command")
    }
    fn call_args(&self, args: &[&str]) -> bool {
        Command::new(EXE)
            .env("PLANOR_INSTANCE", &self.inst)
            .env("APPDATA", &self.dir)
            .env("LOCALAPPDATA", &self.dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }
    fn call(&self, cmd: &str) -> bool {
        self.call_args(&[cmd])
    }
    fn stop(&mut self) {
        // The analyzer expects nothing from Planor once it has stopped (its windows go back where they were).
        recording_mark_global("daemon-stopped");
        clear_active_daemon(&self.inst);
        assert!(self.call("stop"));
        assert!(self.p.take().unwrap().wait().unwrap().success())
    }
    fn kill(&mut self) {
        recording_mark_global("daemon-stopped");
        clear_active_daemon(&self.inst);
        let mut p = self.p.take().unwrap();
        self.last_pid = Some(p.id());
        p.kill().unwrap();
        p.wait().unwrap();
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        clear_active_daemon(&self.inst);
        if let Some(p) = self.p.as_mut()
            && p.try_wait().unwrap().is_none() {
                recording_mark_global("daemon-stopped");
                let _ = self.call("stop");
                let _ = self.p.as_mut().unwrap().wait();
            }
        // PLANOR_KEEP_ARTIFACTS_ALWAYS=1 keeps the evidence of passing tests too, to look for glitches and lag spikes.
        if (std::thread::panicking() || std::env::var_os("PLANOR_KEEP_ARTIFACTS_ALWAYS").is_some())
            && let Some(dest) = artifacts_dir_for(&self.label) {
                copy_daemon_evidence(&self.dir.join("planor"), &dest);
            }
        if journal_rows_at(&self.dir) == 0 {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}
fn wait(mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(6);
    while !f() {
        assert!(Instant::now() < until, "window state timeout");
        thread::sleep(Duration::from_millis(30))
    }
}
fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let until = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}
fn wait_settled(d: &Daemon, expected_windows: usize, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let out = d.call_output(&["state", "--json"]);
        if !out.status.success() {
            return false;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            return false;
        };
        if v["schema_version"].as_u64() != Some(1) {
            return false;
        }
        let Some(tiles) = v["tiles"].as_array() else {
            return false;
        };
        if tiles.len() < expected_windows
            || (expected_windows > 0 && v["seq"].as_u64().unwrap_or(0) < 1)
        {
            return false;
        }
        let Some(park_x) = v["park_x"].as_i64() else {
            return false;
        };
        tiles.iter().all(|t| {
            if t["pinned"].as_bool().unwrap_or(false) {
                return true;
            }
            let Some(os) = t["os_rect"].as_object() else {
                return false;
            };
            let (Some(ox), Some(oy), Some(ow), Some(oh)) = (
                os.get("x").and_then(|x| x.as_i64()),
                os.get("y").and_then(|y| y.as_i64()),
                os.get("w").and_then(|w| w.as_i64()),
                os.get("h").and_then(|h| h.as_i64()),
            ) else {
                return false;
            };
            if t["parked"].as_bool().unwrap_or(false) {
                return ox >= park_x - 4;
            }
            let Some(exp) = t["expected_rect"].as_object() else {
                return false;
            };
            let (Some(ex), Some(ey), Some(ew), Some(eh)) = (
                exp.get("x").and_then(|x| x.as_i64()),
                exp.get("y").and_then(|y| y.as_i64()),
                exp.get("w").and_then(|w| w.as_i64()),
                exp.get("h").and_then(|h| h.as_i64()),
            ) else {
                return false;
            };
            let (cx, cy, cw, ch) = if let Some(b) = t["bound"].as_object() {
                if let (Some(bx), Some(by), Some(bw), Some(bh)) = (
                    b.get("x").and_then(|x| x.as_i64()),
                    b.get("y").and_then(|y| y.as_i64()),
                    b.get("w").and_then(|w| w.as_i64()),
                    b.get("h").and_then(|h| h.as_i64()),
                ) {
                    let cl = ex.max(bx);
                    let ct = ey.max(by);
                    let cr = (ex + ew).min(bx + bw);
                    let cb = (ey + eh).min(by + bh);
                    (cl, ct, (cr - cl).max(0), (cb - ct).max(0))
                } else {
                    (ex, ey, ew, eh)
                }
            } else {
                (ex, ey, ew, eh)
            };
            (ox - cx).abs() <= 4
                && (oy - cy).abs() <= 4
                && (ow - cw).abs() <= 4
                && (oh - ch).abs() <= 4
        })
    })
}
fn focus_key(vk: u8) {
    send_chord_raw(&[ALT], vk);
}
struct Capture {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    origin: (i32, i32),
    secondary: bool,
}
struct Pixels {
    mask: Vec<u8>,
    time: i64,
    edge: Option<i32>,
    border: Option<i32>,
    sentinel: bool,
}
/// The primary monitor as Windows reports it: its desktop rectangle (physical pixels, so call `aware()` first) and
/// its current refresh rate in Hz (0 when unknown). Tests use this instead of assuming which output is which.
fn primary_monitor() -> (RECT, u32) {
    unsafe {
        let h = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFOEXW = std::mem::zeroed();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(h, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO);
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        let hz = if EnumDisplaySettingsW(mi.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
        {
            dm.dmDisplayFrequency
        } else {
            0
        };
        (mi.monitorInfo.rcMonitor, hz)
    }
}
/// The primary monitor's work area (above the taskbar), in desktop pixels.
fn primary_work() -> RECT {
    unsafe {
        let h = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(h, &mut mi);
        mi.rcWork
    }
}
/// Put the cursor in the middle of the primary monitor: a new window opens on the monitor under the cursor.
fn cursor_to_primary() {
    let (r, _) = primary_monitor();
    unsafe { SetCursorPos((r.left + r.right) / 2, (r.top + r.bottom) / 2) };
}
impl Capture {
    /// Bounding box (output pixels) of the pixels close to `rgb` (0xRRGGBB, each channel within `tol`) in rows
    /// `y0..y1`, looking at every `step`-th pixel. Used to find the focus border, which is a solid colour.
    fn colour_box(
        &self,
        rgb: u32,
        tol: i32,
        y0: i32,
        y1: i32,
        step: usize,
    ) -> windows::core::Result<BBox> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut out: BBox = None;
                let step = step.max(1);
                for y in (y0.max(0)..(desc.Height as i32).min(y1)).step_by(step) {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for (x, px) in row.iter().enumerate().step_by(step) {
                        let c = px & 0xffffff;
                        let near = (0..3).all(|i| {
                            (((c >> (8 * i)) & 0xff) as i32 - ((rgb >> (8 * i)) & 0xff) as i32)
                                .abs()
                                <= tol
                        });
                        if near {
                            let x = x as i32;
                            out = Some(match out {
                                None => (x, y, x + 1, y + 1),
                                Some((l, t, r, b)) => {
                                    (l.min(x), t.min(y), r.max(x + 1), b.max(y + 1))
                                }
                            });
                        }
                    }
                }
                self.ctx.Unmap(&copy, 0);
                Ok(out)
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
    /// One frame's raw pixels (0x00RRGGBB) of output row `y` (0 = top of this output). The whole
    /// row lets a test check exact colours at known x positions instead of whole-row bounding boxes.
    fn row_pixels(&self, y: i32) -> windows::core::Result<Vec<u32>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row = y.clamp(0, desc.Height as i32 - 1) as usize;
                let line = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(row * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    desc.Width as usize,
                );
                let out: Vec<u32> = line.iter().map(|p| p & 0xffffff).collect();
                self.ctx.Unmap(&copy, 0);
                Ok(out)
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
    /// One captured frame, two answers: the sentinel colour boxes (as `boxes_sampled`) and the box of the pixels near `rgb`
    /// (the focus border). Both come from the SAME frame, so a window sliding at several px per frame and its border
    /// can be compared without one of them being a frame older.
    fn boxes_and_colour(
        &self,
        max_y: i32,
        step: usize,
        rgb: u32,
        tol: i32,
        border_x: (i32, i32),
    ) -> windows::core::Result<([BBox; 3], BBox)> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut sent: [BBox; 3] = [None; 3];
                let mut border: BBox = None;
                let step = step.max(1);
                let grow = |b: BBox, x: i32, y: i32| -> BBox {
                    Some(match b {
                        None => (x, y, x + 1, y + 1),
                        Some((l, t, r, bt)) => (l.min(x), t.min(y), r.max(x + 1), bt.max(y + 1)),
                    })
                };
                for y in (0..(desc.Height as i32).min(max_y)).step_by(step) {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    // A border row is a HORIZONTAL edge: at least 40% of the pixels in the column are the border colour.
                    // (A lone blue pixel or a short run is another app's UI, which would otherwise count as the border.)
                    let (mut hits, mut total) = (0usize, 0usize);
                    for (x, px) in row.iter().enumerate().step_by(step) {
                        let c = px & 0xffffff;
                        if (x as i32) >= border_x.0 && (x as i32) < border_x.1 {
                            total += 1;
                            if (0..3).all(|i| {
                                (((c >> (8 * i)) & 0xff) as i32 - ((rgb >> (8 * i)) & 0xff) as i32)
                                    .abs()
                                    <= tol
                            }) {
                                hits += 1;
                            }
                        }
                        let near = |s: u32| {
                            (0..3).all(|i| {
                                let (p, t) = (
                                    ((c >> (8 * i)) & 0xff) as i32,
                                    ((s >> (8 * i)) & 0xff) as i32,
                                );
                                if t == 0 {
                                    p <= 14
                                } else {
                                    p <= t && p * 100 >= t * 78
                                }
                            })
                        };
                        if let Some(k) = SENTINEL_RGB.iter().position(|&s| near(s)) {
                            sent[k] = grow(sent[k], x as i32, y);
                        }
                    }
                    if total > 0 && hits * 100 >= total * 40 {
                        border = grow(grow(border, border_x.0, y), border_x.1 - 1, y);
                    }
                }
                self.ctx.Unmap(&copy, 0);
                Ok((sent, border))
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
    /// Write the next desktop frame to `path` as a 24-bit BMP, keeping every `step`-th pixel (evidence for the eye, not
    /// for assertions). Rows `y0..y1` only.
    fn save_bmp(&self, path: &Path, step: usize, y0: i32, y1: i32) -> windows::core::Result<()> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let step = step.max(1);
                let (y0, y1) = (y0.max(0), (desc.Height as i32).min(y1));
                let w = (desc.Width as usize).div_ceil(step);
                let h = ((y1 - y0).max(0) as usize).div_ceil(step);
                let pad = (4 - (w * 3) % 4) % 4;
                let mut out = Vec::with_capacity(54 + (w * 3 + pad) * h);
                let size = (54 + (w * 3 + pad) * h) as u32;
                out.extend_from_slice(b"BM");
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&[0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
                out.extend_from_slice(&(w as i32).to_le_bytes());
                out.extend_from_slice(&(h as i32).to_le_bytes());
                out.extend_from_slice(&[1, 0, 24, 0, 0, 0, 0, 0]);
                out.extend_from_slice(&(((w * 3 + pad) * h) as u32).to_le_bytes());
                out.extend_from_slice(&[0; 16]);
                for row in (0..h).rev() {
                    let y = y0 + (row * step) as i32;
                    let line = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for x in (0..desc.Width as usize).step_by(step) {
                        let c = line[x];
                        out.extend_from_slice(&[
                            (c & 0xff) as u8,
                            ((c >> 8) & 0xff) as u8,
                            ((c >> 16) & 0xff) as u8,
                        ]);
                    }
                    out.extend(std::iter::repeat_n(0u8, pad));
                }
                self.ctx.Unmap(&copy, 0);
                fs::write(path, out).ok();
                Ok(())
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
    /// Duplicate whichever DXGI output is the primary monitor, found by matching its desktop rectangle. Fails with a
    /// clear message when the primary monitor is not attached to the default adapter.
    fn open_primary_auto() -> windows::core::Result<Self> {
        let (mon, _) = primary_monitor();
        let found = unsafe {
            let mut dev = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                F::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )?;
            let dx: IDXGIDevice = dev.unwrap().cast()?;
            let adapter = dx.GetAdapter()?;
            let mut hit = None;
            let mut i = 0;
            while let Ok(out) = adapter.EnumOutputs(i) {
                let r = out.GetDesc()?.DesktopCoordinates;
                if (r.left, r.top, r.right, r.bottom) == (mon.left, mon.top, mon.right, mon.bottom)
                {
                    hit = Some(i);
                    break;
                }
                i += 1;
            }
            hit
        };
        let Some(index) = found else {
            return Err(windows::core::Error::new(
                F::E_FAIL,
                "the primary monitor is not an output of the default DXGI adapter",
            ));
        };
        let mut cap = Self::open(index)?;
        // `open` treats every output but 0 as secondary (it then scans the whole frame); the primary one is not.
        cap.secondary = false;
        Ok(cap)
    }
    fn open(index: u32) -> windows::core::Result<Self> {
        unsafe {
            let mut dev = None;
            let mut ctx = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                F::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev = dev.unwrap();
            let dx: IDXGIDevice = dev.cast()?;
            let out: IDXGIOutput1 = dx.GetAdapter()?.EnumOutputs(index)?.cast()?;
            let r = out.GetDesc()?.DesktopCoordinates;
            Ok(Self {
                dupl: out.DuplicateOutput(&dev)?,
                dev,
                ctx: ctx.unwrap(),
                origin: (r.left, r.top),
                secondary: index != 0,
            })
        }
    }
    fn frame(&self, border: RECT) -> windows::core::Result<Pixels> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut p = Pixels {
                    mask: Vec::new(),
                    time: info.LastPresentTime,
                    edge: None,
                    border: None,
                    sentinel: false,
                };
                if !self.secondary && std::env::var_os("PLANOR_FILMSTRIP").is_some() {
                    for y in 0..120 {
                        let row = (mapped.pData as *const u8)
                            .add((y * desc.Height as usize / 120) * mapped.RowPitch as usize)
                            .cast::<u32>();
                        for x in 0..240 {
                            let c = *row.add(x * desc.Width as usize / 240) & 0xffffff;
                            let rgb = match c {
                                0xff00ff => [255, 0, 255],
                                0x00ffff => [0, 255, 255],
                                0xffff00 => [255, 255, 0],
                                0x3b82f6 => [59, 130, 246],
                                _ => [28, 28, 28],
                            };
                            p.mask.extend(rgb)
                        }
                    }
                }
                let y = (border.top + border.bottom) / 2 - self.origin.1;
                for row in 0..desc.Height {
                    if !self.secondary && row as i32 != y {
                        continue;
                    }
                    let line = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(row as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    if row as i32 == y {
                        p.border = line
                            .iter()
                            .enumerate()
                            .filter(|(_, v)| **v & 0xffffff == 0x3b82f6)
                            .map(|(x, _)| (x as i32 + self.origin.0 - border.left).abs())
                            .min();
                        p.edge = line
                            .iter()
                            .rposition(|v| *v & 0xffffff == 0x00ffff)
                            .map(|x| x as i32)
                    }
                    if self.secondary && !p.sentinel {
                        p.sentinel = line
                            .iter()
                            .any(|px| matches!(px & 0xffffff, 0xff00ff | 0x00ffff | 0xffff00))
                    }
                }
                self.ctx.Unmap(&copy, 0);
                Ok(p)
            })();
            self.dupl.ReleaseFrame()?;
            result
        }
    }
}

// ---- Scenario helpers (shared by every live scenario file) -------------------------------------
/// Make the calling test thread per-monitor DPI aware so every rect below is physical pixels.
fn aware() {
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
fn planor_action_for_chord(mods: &[u8], vk: u8) -> Option<&'static str> {
    let has = |m: u8| mods.contains(&m);
    if mods.len() == 1 && has(ALT) {
        match vk {
            LEFT => Some("focus_left"),
            UP => Some("focus_up"),
            RIGHT => Some("focus_right"),
            DOWN => Some("focus_down"),
            0x53 => Some("stack_toggle"),
            0x50 => Some("toggle_pin"),
            0xDB => Some("focus_monitor_prev"),
            0xDD => Some("focus_monitor_next"),
            _ => None,
        }
    } else if mods.len() == 2 && has(ALT) && has(SHIFT) {
        match vk {
            LEFT => Some("move_left"),
            RIGHT => Some("move_right"),
            _ => None,
        }
    } else if mods.len() == 3 && has(CTRL) && has(ALT) && has(SHIFT) && vk == 0x08 {
        Some("panic_exit")
    } else {
        None
    }
}
/// Send a chord immediately without post-action settle. Routes Planor hotkeys via IPC in test mode.
/// Returns `Some(animated)` when a managed test daemon handled it.
fn send_chord_raw(mods: &[u8], vk: u8) -> Option<bool> {
    if let Some(active) = active_daemon()
        && active.test_mode
            && let Some(action) = planor_action_for_chord(mods, vk) {
                let _ = Command::new(EXE)
                    .env("PLANOR_INSTANCE", &active.inst)
                    .env("APPDATA", &active.dir)
                    .env("LOCALAPPDATA", &active.dir)
                    .args(["key", action])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                return Some(active.animated);
            }
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    unsafe {
        for m in mods {
            keybd_event(*m, 0, 0, 0);
        }
        keybd_event(vk, 0, 0, 0);
        keybd_event(vk, 0, KEYEVENTF_KEYUP, 0);
        for m in mods.iter().rev() {
            keybd_event(*m, 0, KEYEVENTF_KEYUP, 0);
        }
    }
    active_daemon().map(|a| a.animated)
}
/// Press a chord: hold `mods` (VK codes, e.g. VK_MENU=0x12, VK_SHIFT=0x10, VK_CONTROL=0x11), tap `vk`.
fn press(mods: &[u8], vk: u8) {
    let animated = send_chord_raw(mods, vk);
    let wait_ms = if mods.is_empty() || animated == Some(false) {
        120
    } else {
        700
    };
    thread::sleep(Duration::from_millis(wait_ms));
}
const ALT: u8 = 0x12;
const SHIFT: u8 = 0x10;
const CTRL: u8 = 0x11;
const LEFT: u8 = 0x25;
const UP: u8 = 0x26;
const RIGHT: u8 = 0x27;
const DOWN: u8 = 0x28;
/// Foreground window handle.
fn fg() -> isize {
    unsafe { GetForegroundWindow() as isize }
}
/// Index of the foreground window inside `ws`, or None if some other window has focus.
fn fg_index(ws: &[Sentinel]) -> Option<usize> {
    let f = fg();
    ws.iter().position(|w| w.hwnd == f)
}
/// Make `h` (a window of this test process) the foreground window even when another process holds the
/// foreground lock (issue #93: newly created sentinels were left behind an unrelated foreground window and a plain
/// `SetForegroundWindow` from the test was refused). An Alt tap with the
/// unassigned VK 0xE8 in between (no menu bar opens; same technique as the daemon's `win32::activate`) counts as
/// user input and lifts the lock. Up to 4 tries, 100 ms apart; returns whether `h` is the foreground window.
fn take_foreground(h: isize) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    for attempt in 0..4 {
        unsafe {
            keybd_event(VK_MENU as u8, 0, 0, 0);
            keybd_event(0xE8, 0, 0, 0);
            keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            SetForegroundWindow(h as _);
            BringWindowToTop(h as _);
        }
        if fg() == h {
            return true;
        }
        if attempt < 3 {
            thread::sleep(Duration::from_millis(100));
        }
    }
    fg() == h
}
// ---- Read-only window-state probe (#182) ---------------------------------------------------------------------
/// Read-only snapshot of one top-level window: visibility, iconic state, DWM cloak, rectangle, Planor's
/// marker/hash/cookie properties, and the owning process and owner window. Nothing in this probe sends a
/// message or changes a window, so it is safe to call for another process's browser windows at any time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowState {
    hwnd: isize,
    pid: u32,
    process: String,
    class: String,
    title: String,
    visible: bool,
    iconic: bool,
    cloaked: bool,
    rect: (i32, i32, i32, i32),
    style: u32,
    ex_style: u32,
    owner: isize,
    marker: Option<usize>,
    region_hash: Option<usize>,
    park_owner_pid: Option<usize>,
    recovery_cookie: Option<usize>,
}
impl WindowState {
    /// `hwnd=0x.. pid=.. proc=.. class=.. title=".." visible=.. iconic=.. cloaked=.. rect=l,t,r,b style=0x.. ex=0x..
    /// owner=0x.. marker=.. hash=.. ownerpid=.. cookie=..` on one line.
    fn describe(&self) -> String {
        let (l, t, r, b) = self.rect;
        format!(
            "hwnd=0x{:X} pid={} proc={} class={} title={:?} visible={} iconic={} cloaked={} rect={l},{t},{r},{b} \
             style=0x{:08X} ex=0x{:08X} owner=0x{:X} marker={} hash={} ownerpid={} cookie={}",
            self.hwnd,
            self.pid,
            self.process,
            self.class,
            self.title,
            u8::from(self.visible),
            u8::from(self.iconic),
            u8::from(self.cloaked),
            self.style,
            self.ex_style,
            self.owner,
            opt_hex(self.marker),
            opt_hex(self.region_hash),
            opt_hex(self.park_owner_pid),
            opt_hex(self.recovery_cookie),
        )
    }
    fn rect(&self) -> RECT {
        let (l, t, r, b) = self.rect;
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }
}
fn opt_hex(v: Option<usize>) -> String {
    v.map(|x| format!("0x{x:X}")).unwrap_or_else(|| "-".into())
}
/// Basename of the executable of `pid`, lowercase; empty when the process cannot be opened.
fn process_exe_name(pid: u32) -> String {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, path.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&path[..len as usize])
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}
/// Read-only state of one top-level window, or None when the handle is no longer a window.
fn window_state(hwnd: isize) -> Option<WindowState> {
    unsafe {
        if IsWindow(hwnd as _) == 0 {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd as _, &mut pid);
        let mut cb = [0u16; 256];
        let n = GetClassNameW(hwnd as _, cb.as_mut_ptr(), 256).max(0) as usize;
        let class = String::from_utf16_lossy(&cb[..n.min(cb.len())]);
        let mut tb = [0u16; 512];
        let m = GetWindowTextW(hwnd as _, tb.as_mut_ptr(), 512).max(0) as usize;
        let title = String::from_utf16_lossy(&tb[..m.min(tb.len())]);
        let mut r = RECT::default();
        GetWindowRect(hwnd as _, &mut r);
        let mut cloaked_value = 0u32;
        let cloaked = DwmGetWindowAttribute(
            hwnd as _,
            DWMWA_CLOAKED as _,
            (&mut cloaked_value as *mut u32).cast(),
            4,
        ) >= 0
            && cloaked_value != 0;
        let prop = |name: &str| -> Option<usize> {
            let tag = wide(name);
            let v = GetPropW(hwnd as _, tag.as_ptr());
            (!v.is_null()).then_some(v as usize)
        };
        Some(WindowState {
            hwnd,
            pid,
            process: process_exe_name(pid),
            class,
            title,
            visible: IsWindowVisible(hwnd as _) != 0,
            iconic: IsIconic(hwnd as _) != 0,
            cloaked,
            rect: (r.left, r.top, r.right, r.bottom),
            style: GetWindowLongW(hwnd as _, GWL_STYLE) as u32,
            ex_style: GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32,
            owner: GetWindow(hwnd as _, GW_OWNER) as isize,
            marker: prop("Planor.Parked.HidingRegion"),
            region_hash: prop("Planor.Parked.RegionHash"),
            park_owner_pid: prop("Planor.Parked.OwnerPid"),
            recovery_cookie: prop("Planor.Recovery.Identity"),
        })
    }
}
/// Read-only state of every top-level window that exists at the call.
fn all_window_states() -> Vec<WindowState> {
    let mut handles: Vec<isize> = vec![];
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe { (*(l as *mut Vec<isize>)).push(h as isize) };
        1
    }
    unsafe { EnumWindows(Some(cb), &mut handles as *mut _ as isize) };
    handles.into_iter().filter_map(window_state).collect()
}
/// Every browser-class top-level window (Chromium `Chrome_WidgetWin*` or Firefox `MozillaWindowClass`),
/// visible or not, including untitled helper windows. Sorted by handle for stable snapshots.
fn browser_window_states() -> Vec<WindowState> {
    let mut v: Vec<WindowState> = all_window_states()
        .into_iter()
        .filter(|w| w.class.starts_with("Chrome_WidgetWin") || w.class == "MozillaWindowClass")
        .collect();
    v.sort_by_key(|w| w.hwnd);
    v
}
/// Browser-class top-level windows owned by `pid`.
fn browser_window_states_of_pid(pid: u32) -> Vec<WindowState> {
    browser_window_states()
        .into_iter()
        .filter(|w| w.pid == pid)
        .collect()
}
/// Print a labelled read-only snapshot of the browser-class windows and return it. Every line starts with `PROBE`.
fn probe_browser_windows(label: &str) -> Vec<WindowState> {
    let states = browser_window_states();
    println!("PROBE {label}: {} browser-class window(s)", states.len());
    for w in &states {
        println!("PROBE   {}", w.describe());
    }
    states
}
/// True for the #182 fault shape: a browser window that is not visible, not iconic and not cloaked, with no
/// Planor hiding-region marker on it.
fn is_hidden_unmarked(w: &WindowState) -> bool {
    w.class.starts_with("Chrome_WidgetWin")
        && !w.visible
        && !w.iconic
        && !w.cloaked
        && w.marker.is_none()
        && w.owner == 0
        && w.ex_style & WS_EX_TOOLWINDOW == 0
}
/// Visible, unowned, resizable top-level windows of processes running `exe_name` (lowercase basename, e.g.
/// "chrome.exe") whose class starts with `class_prefix`: the windows a tile rule for that process would manage.
/// Browser tests use this to refuse to run beside the owner's browser windows instead of touching them.
fn visible_tileable_windows_of_exe(exe_name: &str, class_prefix: &str) -> Vec<WindowState> {
    all_window_states()
        .into_iter()
        .filter(|w| w.process.eq_ignore_ascii_case(exe_name))
        .filter(|w| w.class.starts_with(class_prefix))
        .filter(|w| {
            w.visible
                && !w.iconic
                && w.owner == 0
                && w.ex_style & WS_EX_TOOLWINDOW == 0
                && w.style & WS_THICKFRAME != 0
        })
        .collect()
}

// ---- Safe process cleanup and window ownership guards (#182) -------------------------------------------------
// A test may close a window of, or kill, only a process it launched itself: a process whose image matches the
// launched program and whose command line carries the test's own throwaway profile directory. Cleanup never
// targets an image name, so it cannot hit the owner's browser or editor that the test did not start.
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: u32,
        info: *mut core::ffi::c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
}
const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
/// Command line of another process, read with `NtQueryInformationProcess(ProcessCommandLineInformation)`.
/// Read-only; None when the process is gone or cannot be opened.
fn process_command_line(pid: u32) -> Option<String> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 8192];
        let mut ret = 0u32;
        let status = NtQueryInformationProcess(
            h,
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut ret,
        );
        CloseHandle(h);
        if status < 0 {
            return None;
        }
        // UNICODE_STRING: Length u16 at 0, MaximumLength u16 at 2, Buffer pointer at offset 8 on x64.
        let len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
        let ptr = usize::from_ne_bytes([buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15]]);
        if len == 0 {
            return Some(String::new());
        }
        if ptr == 0 {
            return None;
        }
        let base = buf.as_ptr() as usize;
        let off = ptr.checked_sub(base)?;
        if off + len > buf.len() {
            return None;
        }
        let words = std::slice::from_raw_parts(buf.as_ptr().add(off).cast::<u16>(), len / 2);
        Some(String::from_utf16_lossy(words))
    }
}
/// Current process table as a pid -> parent pid map; None when the snapshot fails (a failed snapshot never
/// authorizes a cleanup).
fn process_parent_map() -> Option<std::collections::HashMap<u32, u32>> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry) == 0 {
            CloseHandle(snapshot);
            return None;
        }
        let mut parents = std::collections::HashMap::new();
        loop {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            if Process32NextW(snapshot, &mut entry) == 0 {
                break;
            }
        }
        CloseHandle(snapshot);
        Some(parents)
    }
}
/// True when `pid` is `root` or a descendant of `root` in the current process table.
fn pid_in_process_tree(pid: u32, root: u32) -> bool {
    if pid == 0 || root == 0 {
        return false;
    }
    let Some(parents) = process_parent_map() else {
        return false;
    };
    let mut current = pid;
    let mut seen = std::collections::HashSet::new();
    loop {
        if current == root {
            return true;
        }
        if current == 0 || !seen.insert(current) {
            return false;
        }
        let Some(&parent) = parents.get(&current) else {
            return false;
        };
        current = parent;
    }
}
/// Normalize a path prefix for a command-line comparison: lowercase, forward slashes, no trailing slash.
fn normalized_path_text(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}
/// True when `pid` runs `exe_name` (case-insensitive basename) and its command line contains `identity`'s path:
/// the test's own throwaway profile directory. Only such a process may be closed or killed by a test.
fn process_runs_identity(pid: u32, exe_name: &str, identity: &Path) -> bool {
    if pid == 0 || exe_name.is_empty() {
        return false;
    }
    if !process_exe_name(pid).eq_ignore_ascii_case(exe_name) {
        return false;
    }
    let needle = normalized_path_text(identity);
    if needle.is_empty() {
        return false;
    }
    let Some(cmdline) = process_command_line(pid) else {
        return false;
    };
    cmdline.replace('/', "\\").to_ascii_lowercase().contains(&needle)
}
/// The only taskkill argument list a test may use: `/PID <pid> /T /F` for a pid the caller already verified with
/// `process_runs_identity`. There is no form for an image name, so a kill by image name cannot be expressed here.
fn verified_taskkill_args(pid: u32) -> Option<Vec<String>> {
    if pid == 0 {
        return None;
    }
    Some(vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()])
}
/// Kill `pid` (after `process_runs_identity` confirmed it is the test's own process) through taskkill.
fn kill_verified_pid(pid: u32) -> bool {
    let Some(args) = verified_taskkill_args(pid) else {
        return false;
    };
    match Command::new("taskkill")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            eprintln!(
                "taskkill {args:?} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!("taskkill {args:?} could not start: {e}");
            false
        }
    }
}
/// Kill the launched process tree rooted at `root`, but only when `root` passes `process_runs_identity`. When the
/// launched root already exited (a browser or app that relaunched itself), its live children from the process table
/// are checked one by one with the same identity test and only verified children are killed. Returns true when at
/// least one verified target was killed and every verified kill succeeded; touches nothing otherwise.
fn kill_verified_tree(root: u32, exe_name: &str, identity: &Path) -> bool {
    if process_runs_identity(root, exe_name, identity) {
        return kill_verified_pid(root);
    }
    let Some(parents) = process_parent_map() else {
        return false;
    };
    let mut killed_any = false;
    let mut all_ok = true;
    for (&pid, &parent) in &parents {
        if parent == root && pid != root && process_runs_identity(pid, exe_name, identity) {
            killed_any = true;
            all_ok &= kill_verified_pid(pid);
        }
    }
    killed_any && all_ok
}
/// Post WM_CLOSE to `hwnd` only when the window belongs to a process that passes `process_runs_identity` (the
/// test's launched program and throwaway profile). Returns false and posts nothing otherwise.
fn close_window_of_verified_process(hwnd: isize, exe_name: &str, identity: &Path) -> bool {
    let Some(w) = window_state(hwnd) else {
        return false;
    };
    if !process_runs_identity(w.pid, exe_name, identity) {
        return false;
    }
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(hwnd as _, WM_CLOSE, 0, 0) != 0 }
}
/// Process id that owns top-level window `hwnd` (not the thread id `GetWindowThreadProcessId` returns).
fn window_process_id(hwnd: isize) -> Option<u32> {
    window_state(hwnd).map(|w| w.pid).filter(|&p| p != 0)
}

/// #182 guard: a taskkill argument list built by a test can only target one verified pid, never an image name.
#[test]
fn verified_taskkill_arguments_never_name_an_image() {
    assert!(verified_taskkill_args(0).is_none(), "pid 0 is never a valid target");
    let args = verified_taskkill_args(4242).expect("a nonzero pid has arguments");
    assert_eq!(args.first().map(String::as_str), Some("/PID"));
    assert_eq!(args.get(1).map(String::as_str), Some("4242"));
    let image_switch = ["/", "IM"].concat();
    assert!(
        args.iter().all(|a| !a.eq_ignore_ascii_case(&image_switch)),
        "a kill by image name must never be expressible: {args:?}"
    );
}

/// #182 guard: the identity check reads the real command line and requires both the image name and the test's
/// throwaway profile directory; a process that does not carry the profile can never be closed or killed.
#[test]
fn verified_process_identity_requires_the_test_profile() {
    let own_pid = std::process::id();
    let own_line = process_command_line(own_pid).expect("own process command line");
    assert!(
        own_line.to_ascii_lowercase().contains("scn_apps") || own_line.contains(':'),
        "unexpected own command line: {own_line:?}"
    );
    let fake = std::env::temp_dir().join("planor-guard-nonexistent-profile");
    assert!(
        !process_runs_identity(own_pid, "chrome.exe", &fake),
        "the test process must not look like a Chrome with a foreign profile"
    );
    assert!(
        !process_runs_identity(0, "chrome.exe", &fake),
        "pid 0 is never a verified process"
    );
}

/// #182 guard: cleanup kills only a process that carries the test's own image name and throwaway profile; an
/// unverified process stays alive and `kill_verified_tree` returns false.
#[test]
fn verified_kill_refuses_an_unverified_process_and_kills_a_verified_one() {
    let profile = std::env::temp_dir().join(format!(
        "planor-guard-profile-{}",
        std::process::id()
    ));
    // A harmless child whose command line carries a unique identity text (the throwaway profile stand-in).
    let mut child = Command::new("cmd.exe")
        .args([
            "/C",
            &format!(
                "ping -n 25 127.0.0.1 > nul & rem \"{}\"",
                profile.display()
            ),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cmd.exe");
    let pid = child.id();

    // Wrong image name and wrong profile: nothing may be killed.
    assert!(!process_runs_identity(pid, "chrome.exe", &profile));
    let other_profile = std::env::temp_dir().join(format!(
        "planor-guard-other-{}",
        std::process::id()
    ));
    assert!(!process_runs_identity(pid, "cmd.exe", &other_profile));
    assert!(!kill_verified_tree(pid, "cmd.exe", &other_profile));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "the guard must leave an unverified process alive"
    );
    // Right image name and the identity in its command line: allowed.
    assert!(
        eventually(2, || process_runs_identity(pid, "cmd.exe", &profile)),
        "the spawned child must carry the identity text in its command line"
    );
    assert!(
        kill_verified_tree(pid, "cmd.exe", &profile),
        "a verified test process must be killed"
    );
    let _ = child.wait();
}

/// Physical monitor list: (monitor rect, work rect), primary first. Orientation: w>=h landscape.
fn mons() -> Vec<(RECT, RECT)> {
    aware();
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, l: isize) -> i32 {
        let mut i = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as _,
            ..Default::default()
        };
        unsafe { GetMonitorInfoW(m, &mut i) };
        let v = unsafe { &mut *(l as *mut Vec<(RECT, RECT, bool)>) };
        v.push((i.rcMonitor, i.rcWork, i.dwFlags & 1 != 0));
        1
    }
    let mut v: Vec<(RECT, RECT, bool)> = vec![];
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(cb), &mut v as *mut _ as isize) };
    v.sort_by_key(|m| !m.2);
    v.into_iter().map(|m| (m.0, m.1)).collect()
}
fn is_portrait(r: &RECT) -> bool {
    r.bottom - r.top > r.right - r.left
}
fn area(r: &RECT) -> i64 {
    ((r.right - r.left).max(0) as i64) * ((r.bottom - r.top).max(0) as i64)
}
fn overlap(a: &RECT, b: &RECT) -> i64 {
    area(&RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    })
}
/// Fraction (0..=1) of the window's visible frame that lies on any attached monitor.
fn on_screen_fraction(w: &Sentinel) -> f64 {
    let v = w.visible();
    let total = area(&v).max(1);
    let seen: i64 = mons().iter().map(|m| overlap(&v, &m.0)).sum();
    seen as f64 / total as f64
}
/// True if the window is reachable by the user: at least 90% of it is on a monitor.
fn reachable(w: &Sentinel) -> bool {
    on_screen_fraction(w) >= 0.9
}
/// Index of the monitor that contains most of the window, or None when it is off every monitor.
fn monitor_of(w: &Sentinel) -> Option<usize> {
    let v = w.visible();
    mons()
        .iter()
        .enumerate()
        .max_by_key(|(_, m)| overlap(&v, &m.0))
        .filter(|(_, m)| overlap(&v, &m.0) > 0)
        .map(|(i, _)| i)
}
/// Restores the extended multi-display layout when dropped (use around any display-topology test).
///
/// Uses `SetDisplayConfig` with a database topology, not `DisplaySwitch.exe`: DisplaySwitch opens the Win+P "Project"
/// flyout, which stayed on screen after the test and failed every later capture-based test at a constant percentage
/// (#134). The API switches topology with no UI.
struct DisplayGuard;
impl DisplayGuard {
    fn internal_only() -> Self {
        set_topology(Topology::Internal);
        Self
    }
}
impl Drop for DisplayGuard {
    fn drop(&mut self) {
        set_topology(Topology::Extend);
        thread::sleep(Duration::from_secs(4));
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Topology {
    Internal,
    Extend,
}
/// `SetDisplayConfig` flags applying the stored `topology` (what Win+P would pick, with no flyout).
fn topology_flags(topology: Topology) -> u32 {
    use windows_sys::Win32::Devices::Display::{SDC_APPLY, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_INTERNAL};
    SDC_APPLY
        | match topology {
            Topology::Internal => SDC_TOPOLOGY_INTERNAL,
            Topology::Extend => SDC_TOPOLOGY_EXTEND,
        }
}
/// Switch the display topology with no UI; returns the Win32 status (0 = ERROR_SUCCESS).
fn set_topology(topology: Topology) -> i32 {
    unsafe {
        windows_sys::Win32::Devices::Display::SetDisplayConfig(
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            topology_flags(topology),
        )
    }
}
/// Poll until `f` is true or `secs` elapse; returns the final value (never panics).
fn eventually(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(50))
    }
}

/// RGB (0xRRGGBB) of the solid client colour of sentinel `index % 3` as seen in captured pixels.
/// NOTE: sentinels 0 and 3 share a colour, so pixel-based tests must use at most 3 sentinels.
const SENTINEL_RGB: [u32; 3] = [0xff00ff, 0x00ffff, 0xffff00];
/// Bounding box (left, top, right, bottom) in *output* pixels, or None if the colour is absent.
type BBox = Option<(i32, i32, i32, i32)>;
impl Capture {
    /// Grab one desktop-duplication frame and return (LastPresentTime, output width, output height,
    /// bounding box of each sentinel colour). Pure pixel math; no images are produced.
    fn boxes(&self) -> windows::core::Result<(i64, i32, i32, [BBox; 3])> {
        self.boxes_sampled(i32::MAX, 1)
    }
    fn boxes_above(&self, max_y: i32) -> windows::core::Result<(i64, i32, i32, [BBox; 3])> {
        self.boxes_sampled(max_y, 1)
    }
    /// Like `boxes`, but ignores every pixel row at or below `max_y` (output pixels): the taskbar shows each window's
    /// icon in the same colour family, which widens a window's box.
    /// `step` > 1 looks at every step-th pixel in both directions (boxes are then accurate to `step` px): the scan is
    /// the slow part of a capture loop, and a debug-profile test binary otherwise sees only a few frames of a 180 ms
    /// animation.
    fn boxes_sampled(
        &self,
        max_y: i32,
        step: usize,
    ) -> windows::core::Result<(i64, i32, i32, [BBox; 3])> {
        self.boxes_rows(0, max_y, step)
    }
    /// Cheap coverage probe for catching one-frame flashes: counts the pixels of each sentinel colour on a coarse grid
    /// (every `step`-th pixel of every `step`-th row above `max_y`). The debug-build `boxes` scans take ~100 ms a frame
    /// and miss a flash that lasts one or two refreshes; this takes a few ms, so every presented frame is seen.
    /// Returns (LastPresentTime, counts per sentinel colour); a frame with all counts 0 shows no tile at all.
    fn coverage(&self, max_y: i32, step: usize) -> windows::core::Result<(i64, [u32; 3])> {
        let step = step.max(1);
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut counts = [0u32; 3];
                for y in (0..(desc.Height as i32).min(max_y)).step_by(step) {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for px in row.iter().step_by(step) {
                        let c = px & 0xffffff;
                        if let Some(k) = SENTINEL_RGB.iter().position(|&s| c == s) {
                            counts[k] += 1;
                        }
                    }
                }
                self.ctx.Unmap(&copy, 0);
                Ok((info.LastPresentTime, counts))
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
    /// Like `boxes_sampled`, but only the pixel rows in `y0..y1`: a single row gives a window's width along that
    /// line, immune to stray same-coloured pixels elsewhere (a fading window blends into its neighbours).
    fn boxes_rows(
        &self,
        y0: i32,
        y1: i32,
        step: usize,
    ) -> windows::core::Result<(i64, i32, i32, [BBox; 3])> {
        let max_y = y1;
        let step = step.max(1);
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.dupl.AcquireNextFrame(250, &mut info, &mut res)?;
            let result = (|| {
                let tex: ID3D11Texture2D = res.unwrap().cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut copy = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
                let copy = copy.unwrap();
                self.ctx.CopyResource(&copy, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx
                    .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let mut out: [BBox; 3] = [None; 3];
                for y in (y0.max(0)..(desc.Height as i32).min(max_y)).step_by(step) {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for (x, px) in row.iter().enumerate().step_by(step) {
                        let c = px & 0xffffff;
                        // Match the sentinel colour or a darkened shade of it (the focused neighbour's shadow); never
                        // brighter or hue-shifted, so taskbar/app pixels cannot widen the box.
                        let near = |s: u32| {
                            (0..3).all(|i| {
                                let (p, t) = (
                                    ((c >> (8 * i)) & 0xff) as i32,
                                    ((s >> (8 * i)) & 0xff) as i32,
                                );
                                if t == 0 {
                                    p <= 14
                                } else {
                                    p <= t && p * 100 >= t * 78
                                }
                            })
                        };
                        if let Some(k) = SENTINEL_RGB.iter().position(|&s| near(s)) {
                            let x = x as i32;
                            out[k] = Some(match out[k] {
                                None => (x, y, x + 1, y + 1),
                                Some((l, t, r, b)) => {
                                    (l.min(x), t.min(y), r.max(x + 1), b.max(y + 1))
                                }
                            });
                        }
                    }
                }
                self.ctx.Unmap(&copy, 0);
                Ok((
                    info.LastPresentTime,
                    desc.Width as i32,
                    desc.Height as i32,
                    out,
                ))
            })();
            let _ = self.dupl.ReleaseFrame();
            result
        }
    }
}

/// Keeps every core busy while alive, like a video encoder or a busy browser does: the glitches people see happen
/// when the render thread is a frame late, which an idle test machine never causes.
struct CpuLoad {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}
impl CpuLoad {
    fn start() -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let n = thread::available_parallelism().map_or(4, |n| n.get());
        let threads = (0..n)
            .map(|_| {
                let stop = stop.clone();
                thread::spawn(move || {
                    let mut x = 1u64;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for _ in 0..10_000 {
                            x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                        }
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}
impl Drop for CpuLoad {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---- Optional screen recording of a scenario (PLANOR_RECORD=1) ---------------------------------------------
//
// `Recording::start(test, daemon_label)` starts `planor-rec watch` as a child process for the duration of a
// scenario: every checkpoint opens a live contract segment checked pixel-exactly against DXGI frames, and on drop
// `watch` writes `watch.json` + `run.db`. Without PLANOR_RECORD=1 every call is a no-op, so normal runs are unchanged.

/// The directory the test daemon uses as APPDATA/LOCALAPPDATA (and `Daemon::new` creates).
fn daemon_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("planor-live-{label}-{}", std::process::id()))
}

fn recording_enabled() -> bool {
    std::env::var("PLANOR_RECORD").as_deref() == Ok("1")
}

fn replace_section_flag(base: &str, section: &str, from: &str, to: &str) -> String {
    let header = format!("[{section}]");
    let Some(start) = base.find(&header) else {
        return format!("{base}\n{header}\n{to}\n");
    };
    let tail = &base[start..];
    let end = tail[1..].find("\n[").map(|i| i + 1).unwrap_or(tail.len());
    let body = tail[..end].replacen(from, to, 1);
    format!("{}{}{}", &base[..start], body, &tail[end..])
}

/// The Planor test config with diagnostics enabled when recording/artifact-keeping is on, and animation toggled.
fn config_for_test(base: &str, animated: bool) -> String {
    let mut cfg = base.to_string();
    let keep = std::env::var_os("PLANOR_KEEP_ARTIFACTS").is_some_and(|v| !v.is_empty());
    if recording_enabled() || keep {
        cfg = replace_section_flag(&cfg, "diagnostics", "enabled = false", "enabled = true");
    }
    if !animated {
        cfg = replace_section_flag(&cfg, "animation", "enabled = true", "enabled = false");
    } else {
        // An animated scenario measures the animation itself: it must not depend on the machine's Windows "Animation
        // effects" setting (reduced motion would suppress every slide and give a different test per machine).
        cfg = cfg.replace("follow_reduced_motion = true", "follow_reduced_motion = false");
    }
    cfg
}

/// `planor-rec.exe`: `PLANOR_REC_BIN`, else the safe copy in `tools/planor-rec-bin`, else the release build.
fn planor_rec_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PLANOR_REC_BIN") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        root.join("tools/planor-rec-bin/planor-rec.exe"),
        root.join("target/release/planor-rec.exe"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

struct RecCheck {
    kind: String,
    verdict: String,
    monitor: i64,
    time_ms: i64,
    detail: String,
}

struct RecSummary {
    dir: PathBuf,
    checks: usize,
    fail: usize,
    unmeasurable: usize,
    pass: usize,
    failures: Vec<RecCheck>,
}

struct RecInner {
    segments: usize,
    child: Option<Child>,
    exe: PathBuf,
    dir: PathBuf,
    pipe: String,
    name: String,
    summary: Option<Result<RecSummary, String>>,
    /// Solid wallpaper-coloured windows over every monitor's work area, below the test's windows (see `Backdrop`).
    backdrop: Option<Backdrop>,
}

/// Where `recording_mark_global` sends a marker: the active recording's recorder binary and pipe name.
static REC_MARK_TARGET: std::sync::Mutex<Option<(PathBuf, String)>> = std::sync::Mutex::new(None);

/// One command to a recorder's named pipe (`\\.\pipe\planor-rec-<pipe>`); returns its reply.
fn pipe_send(pipe: &str, command: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let path = format!(r"\\.\pipe\planor-rec-{pipe}");
    let mut last = None;
    for _ in 0..50 {
        match fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(mut f) => {
                f.write_all(format!("{command}\n").as_bytes())?;
                // Read the one-line reply. The server disconnects right after it, which a read reports as
                // "pipe not connected" (233) or "broken pipe" (109): that is the end of the reply, not an error.
                let mut reply = Vec::new();
                let mut buf = [0u8; 512];
                loop {
                    match f.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            reply.extend_from_slice(&buf[..n]);
                            if reply.contains(&b'\n') {
                                break;
                            }
                        }
                        Err(e) if matches!(e.raw_os_error(), Some(109 | 233)) => break,
                        Err(e) => return Err(e),
                    }
                }
                return Ok(String::from_utf8_lossy(&reply).trim().to_string());
            }
            // The server re-creates the pipe instance between clients: busy or not found for a moment.
            Err(e) => last = Some(e),
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("pipe unavailable")))
}

/// Add a marker to the active recording from anywhere (a no-op when nothing is being recorded). The daemon
/// helper uses it to mark `daemon-stopped`, after which the analyzer expects no tiles.
fn recording_mark_global(text: &str) {
    let target = REC_MARK_TARGET.lock().ok().and_then(|g| g.clone());
    if let Some((exe, pipe)) = target {
        let _ = Command::new(exe)
            .args(["mark", "--pipe", &pipe, text])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// The recorder's wallpaper colour, RGB(0,0,90), as a COLORREF (0x00BBGGRR).
const BACKDROP_COLORREF: u32 = 0x005A_0000;
static BACKDROP_ALIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe extern "system" fn backdrop_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_DESTROY {
        // The last backdrop to go ends the thread's message loop.
        if BACKDROP_ALIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            unsafe { PostQuitMessage(0) };
        }
        return 0;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// With PLANOR_RECORD=1, one plain window per monitor covering its work area in the recorder's wallpaper colour
/// (solid RGB(0,0,90)). The real desktop has the developer's own windows (a full-screen app, a browser) behind
/// the test's tiles; the pixel analyzer takes any non-wallpaper pixel for the tile, so without this it measures
/// those windows and reports bogus 9 px mismatches and missing borders. The backdrops are created BEFORE the
/// sentinels, so the sentinels (and Planor's tiles and overlay) sit above them and every other window is hidden
/// below them. Planor ignores them: no WS_THICKFRAME (never eligible to be tiled), WS_EX_NOACTIVATE (never
/// "external"/foreground, never carved out), not topmost, shown without activation. Dropped with the recording.
struct Backdrop {
    hwnds: Vec<isize>,
    join: Option<thread::JoinHandle<()>>,
}

impl Backdrop {
    fn cover_work_areas(areas: Vec<RECT>) -> Backdrop {
        let (tx, rx) = std::sync::mpsc::channel();
        BACKDROP_ALIVE.store(areas.len(), std::sync::atomic::Ordering::SeqCst);
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide("ExternalTestBackdrop");
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush(BACKDROP_COLORREF);
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(backdrop_proc),
                hInstance: inst,
                hbrBackground: brush,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            });
            let mut hwnds = vec![];
            for r in &areas {
                let h = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    name.as_ptr(),
                    name.as_ptr(),
                    WS_POPUP,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    null_mut(),
                    null_mut(),
                    inst,
                    null(),
                );
                if !h.is_null() {
                    ShowWindow(h, SW_SHOWNOACTIVATE);
                    UpdateWindow(h);
                    hwnds.push(h as isize);
                } else {
                    BACKDROP_ALIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            tx.send(hwnds).unwrap();
            let mut m = MSG::default();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
            UnregisterClassW(name.as_ptr(), inst);
            DeleteObject(brush);
        });
        Backdrop {
            hwnds: rx.recv().unwrap(),
            join: Some(join),
        }
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        for h in &self.hwnds {
            unsafe { PostMessageW(*h as _, WM_CLOSE, 0, 0) };
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// RAII recording of one scenario. Inert unless PLANOR_RECORD=1.
struct Recording {
    inner: std::cell::RefCell<Option<RecInner>>,
}

impl Recording {
    /// Start live contract checking (`planor-rec watch`) on all monitors. The output folder is
    /// `<temp>/planor-rec-<test>-<pid>` and is kept.
    fn start(test: &str, _daemon_label: &str) -> Recording {
        if !recording_enabled() {
            return Recording {
                inner: std::cell::RefCell::new(None),
            };
        }
        let exe = planor_rec_exe().unwrap_or_else(|| {
            panic!(
                "PLANOR_RECORD=1 but planor-rec.exe was not found; build it (`cargo build --release -p planor-rec`) \
                 or set PLANOR_REC_BIN"
            )
        });
        let safe: String = test
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = std::env::temp_dir().join(format!("planor-rec-{safe}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pipe = format!("t{}-{safe}", std::process::id());
        let log = fs::File::create(dir.join("recorder.log")).unwrap();
        let mut command = Command::new(&exe);
        // Live contract check: every composition inside a checkpoint is compared pixel-exactly as it arrives.
        command
            .args(["watch", "--out"])
            .arg(&dir)
            .args(["--pipe", &pipe, "--max-seconds", "600", "--planor"])
            .arg(EXE);
        let child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start planor-rec");
        // The pipe answers once the recorder is up; the monitors start capturing about a second later.
        let up = eventually(20, || {
            Command::new(&exe)
                .args(["mark", "--pipe", &pipe, "scenario-start"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        assert!(
            up,
            "planor-rec did not come up within 20 s; see {}",
            dir.join("recorder.log").display()
        );
        thread::sleep(Duration::from_millis(1500));
        // Hide every other window of the real desktop below solid wallpaper-coloured backdrops. This must come
        // before the sentinels exist (the callers create the guard first), so the sentinels sit above.
        let backdrop =
            Backdrop::cover_work_areas(mons().into_iter().map(|(_, work)| work).collect());
        thread::sleep(Duration::from_millis(400)); // let the backdrops paint and the recorder see them
        if let Ok(mut g) = REC_MARK_TARGET.lock() {
            *g = Some((exe.clone(), pipe.clone()));
        }
        println!(
            "[recording] {safe}: recording to {} (wallpaper-coloured backdrop over every monitor)",
            dir.display()
        );
        Recording {
            inner: std::cell::RefCell::new(Some(RecInner {
                segments: 0,
                child: Some(child),
                exe,
                dir,
                pipe,
                name: safe,
                summary: None,
                backdrop: Some(backdrop),
            })),
        }
    }

    fn enabled(&self) -> bool {
        self.inner.borrow().is_some()
    }

    /// Add a marker (a step name) to the recording's timeline. Best effort.
    fn mark(&self, text: &str) {
        if let Some(r) = self.inner.borrow().as_ref()
            && r.child.is_some() {
                let text: String = text
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect();
                let _ = Command::new(&r.exe)
                    .args(["mark", "--pipe", &r.pipe, &text])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
    }

    /// Strict mode: open a live contract segment (desktop coordinates) on `planor-rec watch`. Panics when the
    /// recorder refuses it: a contract the checker never saw would certify nothing.
    fn seg_begin(&self, seg: serde_json::Value) {
        if let Some(r) = self.inner.borrow().as_ref().filter(|r| r.child.is_some()) {
            let reply = pipe_send(&r.pipe, &format!("seg-begin {seg}"));
            assert!(
                reply.as_deref().is_ok_and(|t| t.starts_with("ok")),
                "planor-rec watch refused the contract segment: {reply:?}"
            );
        }
    }

    fn seg_end(&self) {
        if let Some(r) = self.inner.borrow().as_ref().filter(|r| r.child.is_some()) {
            let reply = pipe_send(&r.pipe, "seg-end");
            assert!(
                reply.as_deref().is_ok_and(|t| t.starts_with("ok")),
                "planor-rec watch could not close the contract segment: {reply:?}"
            );
        }
    }

    /// `watch.json` in the summary shape `assert_recording_clean` reads. A run with nothing measurable fails.
    fn read_watch(r: &RecInner) -> Result<RecSummary, String> {
        let text = fs::read_to_string(r.dir.join("watch.json")).map_err(|e| {
            format!(
                "watch.json: {e} (see {})",
                r.dir.join("recorder.log").display()
            )
        })?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("watch.json: {e}"))?;
        let s = &v["summary"];
        let count = |k: &str| s[k].as_u64().unwrap_or(0) as usize;
        let failures: Vec<RecCheck> = v["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["verdict"] != "pass")
            .map(|c| RecCheck {
                kind: c["kind"].as_str().unwrap_or("?").to_string(),
                verdict: c["verdict"].as_str().unwrap_or("?").to_string(),
                monitor: c["monitor"].as_i64().unwrap_or(-1),
                time_ms: c["time_ms"].as_i64().unwrap_or(0),
                detail: c["detail"].as_str().unwrap_or("").to_string(),
            })
            .collect();
        let mut fail = count("fail");
        if r.segments > 0 && count("checks") == 0 {
            return Err("planor-rec watch judged no frame of any checkpoint".into());
        }
        // Strict mode is fail-closed: a checkpoint the capture could not fully see does not pass.
        fail += count("unmeasurable");
        Ok(RecSummary {
            dir: r.dir.clone(),
            checks: count("checks"),
            fail,
            unmeasurable: count("unmeasurable"),
            pass: count("pass"),
            failures,
        })
    }

    /// Stop the recorder, analyze the recording, print the summary. Runs once; later calls return the
    /// same result. `None` when recording is not enabled.
    fn finish(&self) -> Option<Result<RecSummary, String>> {
        let mut guard = self.inner.borrow_mut();
        let r = guard.as_mut()?;
        if r.summary.is_none() {
            let result = Self::stop_and_analyze(r);
            if (std::thread::panicking()
                || result.as_ref().is_ok_and(|s| s.fail > 0)
                || result.is_err())
                && (std::thread::panicking() || result.as_ref().is_ok_and(|s| s.fail > 0))
                    && let Some(dest) = artifacts_dir_for(&r.name) {
                        copy_recording_evidence(&r.dir, &dest);
                    }
            r.summary = Some(result);
            match r.summary.as_ref().unwrap() {
                Ok(s) => {
                    println!(
                        "[recording] {}: report {} checks ({} fail, {} unmeasurable, {} pass); {}",
                        r.name,
                        s.checks,
                        s.fail,
                        s.unmeasurable,
                        s.pass,
                        s.dir.join("watch.json").display()
                    );
                    for c in &s.failures {
                        println!(
                            "[recording]   FAIL {} monitor {} at {} ms: {}",
                            c.kind, c.monitor, c.time_ms, c.detail
                        );
                    }
                }
                Err(e) => println!("[recording] {}: analysis not available: {e}", r.name),
            }
        }
        r.summary.as_ref().map(|s| match s {
            Ok(s) => Ok(RecSummary {
                dir: s.dir.clone(),
                checks: s.checks,
                fail: s.fail,
                unmeasurable: s.unmeasurable,
                pass: s.pass,
                failures: s
                    .failures
                    .iter()
                    .map(|c| RecCheck {
                        kind: c.kind.clone(),
                        verdict: c.verdict.clone(),
                        monitor: c.monitor,
                        time_ms: c.time_ms,
                        detail: c.detail.clone(),
                    })
                    .collect(),
            }),
            Err(e) => Err(e.clone()),
        })
    }

    fn stop_and_analyze(r: &mut RecInner) -> Result<RecSummary, String> {
        if let Ok(mut g) = REC_MARK_TARGET.lock() {
            *g = None;
        }
        if let Some(mut child) = r.child.take() {
            let _ = Command::new(&r.exe)
                .args(["stop", "--pipe", &r.pipe])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let until = Instant::now() + Duration::from_secs(60);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(100)),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        // The recorder has stopped: the backdrops stayed up to the last frame; now they can go.
        r.backdrop = None;
        Self::read_watch(r)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Never panic here (a test may already be unwinding); just stop, analyze and print.
        let _ = self.finish();
    }
}

/// Fail the test if the recording has any `fail` finding. `unmeasurable` findings never fail it. A no-op
/// when recording is not enabled. Stops and analyzes the recording at this point.
fn assert_recording_clean(rec: &Recording) {
    if !rec.enabled() {
        return;
    }
    match rec.finish().expect("recording enabled") {
        Err(e) => panic!("recording analysis failed: {e}"),
        Ok(s) => {
            if s.fail > 0 {
                let lines: Vec<String> = s
                    .failures
                    .iter()
                    .map(|c| {
                        format!(
                            "  {} monitor {} at {} ms: {}",
                            c.kind, c.monitor, c.time_ms, c.detail
                        )
                    })
                    .collect();
                panic!(
                    "the recording has {} failing finding(s) (report: {}):\n{}",
                    s.fail,
                    s.dir.join("watch.json").display(),
                    lines.join("\n")
                );
            }
        }
    }
}

/// Pixels of a window edge the Planor border may cover, and the width of the excluded ring around the interior.
const BORDER_INSET: i32 = 4;
const RING: i32 = 96;
/// Height of the stack-peek band the overlay draws above/below the focused member of a group.
const PEEK_BAND: i32 = 150;

fn sentinel_rgb(index: usize) -> [u8; 3] {
    // `Sentinel::at` brushes are COLORREFs 0x00BBGGRR: 0xff00ff magenta, 0xffff00 -> (0,255,255), 0x00ffff -> (255,255,0).
    [[255, 0, 255], [0, 255, 255], [255, 255, 0]][index % 3]
}

impl Sentinel {
    /// Client area in virtual-desktop pixels.
    fn client_world(&self) -> [i32; 4] {
        let mut rc = RECT::default();
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetClientRect(self.hwnd as _, &mut rc);
            ClientToScreen(self.hwnd as _, &mut pt);
        }
        [pt.x, pt.y, rc.right - rc.left, rc.bottom - rc.top]
    }
}

fn rect_isect(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let (x0, y0) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x1, y1) = (
        (a[0] + a[2]).min(b[0] + b[2]),
        (a[1] + a[3]).min(b[1] + b[3]),
    );
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

impl Recording {
    /// Mark the scenario step `name` as settled and record what must be on screen now: every sentinel that is
    /// at least 90% on a monitor shows its solid client area; everything else is the wallpaper (0,0,90). The
    /// interval from this settle marker to `name-end` is certified pixel-exactly; the frame, shadow and Planor
    /// border ring around each window and the taskbars are excluded. Frames between steps (animations) are
    /// excluded explicitly. Nothing here reads the video.
    fn checkpoint(&self, name: &str, ws: &[Sentinel], peek: bool) {
        if !self.enabled() {
            return;
        }
        thread::sleep(Duration::from_millis(700));
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let n = self.inner.borrow().as_ref().map_or(0, |r| r.segments);
        let from = format!("{safe}-{n}-settled");
        let to = format!("{safe}-{n}-end");
        self.mark(&from);
        let mut elements: Vec<([i32; 4], [u8; 3])> = vec![];
        let mut masks: Vec<[i32; 4]> = vec![];
        for (i, w) in ws.iter().enumerate() {
            if !reachable(w) {
                continue;
            }
            let cw = w.client_world();
            // The Planor border is drawn over the window's outermost pixels: certify only the interior.
            let c = [
                cw[0] + BORDER_INSET,
                cw[1] + BORDER_INSET,
                cw[2] - 2 * BORDER_INSET,
                cw[3] - 2 * BORDER_INSET,
            ];
            // Ring around the interior: caption, frame, shadow, Planor border and, when `peek` is set, the strip of
            // a stacked neighbour that the overlay draws above and below the focused member.
            let (above, below) = if peek {
                (PEEK_BAND, PEEK_BAND)
            } else {
                (RING, RING)
            };
            let outer = [
                c[0] - RING,
                c[1] - above,
                c[2] + 2 * RING,
                c[3] + above + below,
            ];
            masks.push([outer[0], outer[1], outer[2], above]);
            masks.push([outer[0], c[1] + c[3], outer[2], below]);
            masks.push([outer[0], c[1], RING, c[3]]);
            masks.push([c[0] + c[2], c[1], RING, c[3]]);
            elements.push((c, sentinel_rgb(i)));
        }
        // The mouse cursor is part of the desktop capture: exclude a box around it.
        let mut cur = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut cur) };
        masks.push([cur.x - 48, cur.y - 48, 96, 96]);
        // Where two elements overlap the stacking order decides the colour: exclude the overlap.
        for a in 0..elements.len() {
            for b in a + 1..elements.len() {
                if let Some(o) = rect_isect(elements[a].0, elements[b].0) {
                    masks.push(o);
                }
            }
        }
        let json_elems: Vec<_> = elements
            .iter()
            .map(|(rect, rgb)| serde_json::json!({"rect": rect, "rgb": rgb}))
            .collect();
        self.seg_begin(serde_json::json!({
            "name": from, "background": [0, 0, 90], "elements": json_elems, "masks": masks
        }));
        thread::sleep(Duration::from_millis(350));
        self.seg_end();
        self.mark(&to);
        if let Some(r) = self.inner.borrow_mut().as_mut() {
            r.segments += 1;
        }
    }

    /// Certify a hover over a drop target. `zone` is the world rect Planor draws its purple drop zone in (the target
    /// tile before the drag, from the OS window state); `under` are the sentinel colours below the zone: the target's
    /// and the dragged window's. The zone is an 18% purple fill (`src/cue.rs`: `CueKind::DropBox`, alpha 0.18) drawn
    /// above everything, so: no pixel of the zone's interior may still show a bare sentinel colour, and the interior
    /// must show purple blended over the target.
    /// The picture inside may also show an inset slot card, so only these predicates run in the interval.
    fn hover_zone(&self, name: &str, zone: [i32; 4], target_rgb: [u8; 3], dragged_rgb: [u8; 3]) {
        if !self.enabled() {
            return;
        }
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let n = self.inner.borrow().as_ref().map_or(0, |r| r.segments);
        let (from, to) = (format!("{safe}-{n}-start"), format!("{safe}-{n}-end"));
        let inset = 24;
        let interior = [
            zone[0] + inset,
            zone[1] + inset,
            zone[2] - 2 * inset,
            zone[3] - 2 * inset,
        ];
        let blend = |under: [u8; 3]| -> [u8; 3] {
            let purple = [168.0f32, 85.0, 247.0];
            [0, 1, 2].map(|i| (purple[i] * 0.18 + under[i] as f32 * 0.82).round() as u8)
        };
        let area = interior[2].max(0) as u64 * interior[3].max(0) as u64;
        self.mark(&from);
        let contain = (interior, blend(target_rgb), 12u8, area / 10);
        self.seg_begin(serde_json::json!({
            "name": from, "mask_all": true,
            "must_contain": [{"rect": contain.0, "rgb": contain.1, "tolerance": contain.2, "min_pixels": contain.3}],
            "must_differ": [
                {"rect": interior, "rgb": target_rgb, "tolerance": 0},
                {"rect": interior, "rgb": dragged_rgb, "tolerance": 0}
            ]
        }));
        thread::sleep(Duration::from_millis(500));
        self.seg_end();
        self.mark(&to);
        if let Some(r) = self.inner.borrow_mut().as_mut() {
            r.segments += 1;
        }
    }
}
