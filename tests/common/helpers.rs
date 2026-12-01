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
unsafe extern "system" fn proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_PAINT || m == WM_PRINTCLIENT {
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
            if m == WM_PAINT {
                EndPaint(h, &ps);
            }
            return 0;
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
    /// Create a sentinel with its top-left at physical virtual-desktop coordinates (x, y).
    fn at(index: usize, owner: isize, x: i32, y: i32) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide(&format!("PlanorSentinel_p{}", std::process::id()));
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush([0xff00ff, 0xffff00, 0x00ffff][index % 3]);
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
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                360,
                240,
                owner as _,
                null_mut(),
                inst,
                null(),
            );
            SetPropW(h, wide("Planor.Test.Brush").as_ptr(), brush as HANDLE);
            UpdateWindow(h);
            tx.send(h as isize).unwrap();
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
    if let Ok(mut g) = ACTIVE_DAEMON.lock() {
        if g.as_ref().is_some_and(|a| a.inst == inst) {
            *g = None;
        }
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

fn copy_daemon_evidence(planor_dir: &Path, dest_dir: &Path) {
    let _ = fs::create_dir_all(dest_dir);
    for name in [
        "trace.log",
        "trace.prev.log",
        "crash.log",
        "frames.0.log",
        "recovery.json",
        "planor.toml",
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
        "report.md",
        "report.json",
        "watch.json",
        "recorder.log",
        "events.jsonl",
        "meta.json",
        "trace.log",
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
    copy_dir_recursive(&rec_dir.join("suspects"), &dst.join("suspects"));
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
        if let Some(p) = self.p.as_mut() {
            if p.try_wait().unwrap().is_none() {
                recording_mark_global("daemon-stopped");
                let _ = self.call("stop");
                let _ = self.p.as_mut().unwrap().wait();
            }
        }
        if std::thread::panicking() {
            if let Some(dest) = artifacts_dir_for(&self.label) {
                copy_daemon_evidence(&self.dir.join("planor"), &dest);
            }
        }
        if !self.dir.join("planor/recovery.json").exists() {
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
impl Capture {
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
    if let Some(active) = active_daemon() {
        if active.test_mode {
            if let Some(action) = planor_action_for_chord(mods, vk) {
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
        }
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
/// Restores the extended multi-display layout when dropped (use around any DisplaySwitch test).
struct DisplayGuard;
impl DisplayGuard {
    fn internal_only() -> Self {
        let _ = Command::new("DisplaySwitch.exe").arg("/internal").status();
        Self
    }
}
impl Drop for DisplayGuard {
    fn drop(&mut self) {
        let _ = Command::new("DisplaySwitch.exe").arg("/extend").status();
        thread::sleep(Duration::from_secs(4));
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
                for y in 0..desc.Height as i32 {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for (x, px) in row.iter().enumerate() {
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

// ---- Optional screen recording of a scenario (PLANOR_RECORD=1) ---------------------------------------------
//
// `Recording::start(test, daemon_label)` starts `planor-rec record` as a child process for the duration of a
// scenario and, on drop, stops it and runs `planor-rec analyze`, printing the report summary. Without
// PLANOR_RECORD=1 every call is a no-op, so normal runs are unchanged. `assert_recording_clean` fails the test
// on any `fail` finding (never on `unmeasurable`). See docs/TEST_PLAN.md ("Recording a scenario").

/// The directory the test daemon uses as APPDATA/LOCALAPPDATA (and `Daemon::new` creates).
fn daemon_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("planor-live-{label}-{}", std::process::id()))
}

/// Where a test daemon started with `Daemon::new(label)` writes its diagnostics trace.
fn daemon_trace_path(label: &str) -> PathBuf {
    daemon_dir(label).join("planor").join("trace.log")
}

fn recording_enabled() -> bool {
    std::env::var("PLANOR_RECORD").as_deref() == Ok("1")
}

fn strict_recording_enabled() -> bool {
    recording_enabled() && std::env::var("PLANOR_STRICT_FRAMES").as_deref() == Ok("1")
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
    steps: Vec<ContractStep>,
    child: Option<Child>,
    exe: PathBuf,
    dir: PathBuf,
    pipe: String,
    trace: PathBuf,
    name: String,
    summary: Option<Result<RecSummary, String>>,
    /// Solid wallpaper-coloured windows over every monitor's work area, below the test's windows (see `Backdrop`).
    backdrop: Option<Backdrop>,
    /// Strict mode: the recorder is `planor-rec watch`, which checks each contract segment live (no video, no
    /// `analyze`); its result is `watch.json`.
    watch: bool,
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
    /// Start recording all monitors. `daemon_label` is the label the scenario passes to `Daemon::new`
    /// (its trace file is what the analyzer compares the pixels with). The recording folder is
    /// `<temp>/planor-rec-<test>-<pid>` and is kept.
    fn start(test: &str, daemon_label: &str) -> Recording {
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
        let strict = strict_recording_enabled();
        if strict {
            let mut config = String::from(
                "strict_frames = true\nstrict_ignore_pacing = true\nposition_tolerance_px = 0\n",
            );
            if let Some(expected) = std::env::var_os("PLANOR_EXPECTED_FRAMES_DIR") {
                let quoted =
                    toml::Value::String(PathBuf::from(expected).display().to_string()).to_string();
                config.push_str(&format!("expected_frames_dir = {quoted}\n"));
            }
            fs::write(dir.join("planor-rec.toml"), config).unwrap();
        }
        let pipe = format!("t{}-{safe}", std::process::id());
        let trace = daemon_trace_path(daemon_label);
        let log = fs::File::create(dir.join("recorder.log")).unwrap();
        let mut command = Command::new(&exe);
        if strict {
            // Live contract check: every composition inside a checkpoint is compared pixel-exactly as it arrives.
            command
                .args(["watch", "--out"])
                .arg(&dir)
                .args(["--pipe", &pipe, "--max-seconds", "600", "--planor"])
                .arg(EXE);
        } else {
            command
                .args(["record", "--out"])
                .arg(&dir)
                .args([
                    "--pipe",
                    &pipe,
                    "--no-hotkeys",
                    "--mark",
                    &safe,
                    "--max-minutes",
                    "10",
                    "--trace",
                ])
                .arg(&trace);
        }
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
                child: Some(child),
                exe,
                dir,
                pipe,
                trace,
                name: safe,
                summary: None,
                backdrop: Some(backdrop),
                watch: strict,
                steps: Vec::new(),
            })),
        }
    }

    fn enabled(&self) -> bool {
        self.inner.borrow().is_some()
    }

    /// Add a marker (a step name) to the recording's timeline. Best effort.
    fn mark(&self, text: &str) {
        if let Some(r) = self.inner.borrow().as_ref() {
            if r.child.is_some() {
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
    }

    /// Strict mode: open a live contract segment (desktop coordinates) on `planor-rec watch`. Panics when the
    /// recorder refuses it: a contract the checker never saw would certify nothing.
    fn seg_begin(&self, seg: serde_json::Value) {
        if let Some(r) = self.inner.borrow().as_ref().filter(|r| r.watch && r.child.is_some()) {
            let reply = pipe_send(&r.pipe, &format!("seg-begin {seg}"));
            assert!(
                reply.as_deref().is_ok_and(|t| t.starts_with("ok")),
                "planor-rec watch refused the contract segment: {reply:?}"
            );
        }
    }

    fn seg_end(&self) {
        if let Some(r) = self.inner.borrow().as_ref().filter(|r| r.watch && r.child.is_some()) {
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
        if !r.steps.is_empty() && count("checks") == 0 {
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
            if std::thread::panicking()
                || result.as_ref().is_ok_and(|s| s.fail > 0)
                || result.is_err()
            {
                if std::thread::panicking() || result.as_ref().is_ok_and(|s| s.fail > 0) {
                    if let Some(dest) = artifacts_dir_for(&r.name) {
                        copy_recording_evidence(&r.dir, &dest);
                    }
                }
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
                        s.dir
                            .join(if r.watch { "watch.json" } else { "report.md" })
                            .display()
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
        if r.watch {
            return Self::read_watch(r);
        }
        if strict_recording_enabled() && !r.steps.is_empty() {
            Self::write_contract(r)?;
        }
        let mut analyze = Command::new(&r.exe);
        analyze.arg("analyze").arg(&r.dir);
        // The daemon's folder may be gone already; the recorder kept its own copy of the trace.
        if r.trace.is_file() {
            analyze.arg("--trace").arg(&r.trace);
        }
        let out = analyze
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("could not run planor-rec analyze: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "planor-rec analyze failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = fs::read_to_string(r.dir.join("report.json"))
            .map_err(|e| format!("report.json: {e}"))?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("report.json: {e}"))?;
        let s = &v["summary"];
        let count = |k: &str| s[k].as_u64().unwrap_or(0) as usize;
        let failures = v["checks"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|c| c["verdict"] == "fail")
                    .map(|c| RecCheck {
                        kind: c["kind"].as_str().unwrap_or("?").to_string(),
                        verdict: "fail".into(),
                        monitor: c["monitor"].as_i64().unwrap_or(-1),
                        time_ms: c["time_ms"].as_i64().unwrap_or(0),
                        detail: c["detail"].as_str().unwrap_or("").to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(RecSummary {
            dir: r.dir.clone(),
            checks: count("checks"),
            fail: count("fail"),
            unmeasurable: count("unmeasurable"),
            pass: count("pass"),
            failures,
        })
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
                    s.dir.join("report.md").display(),
                    lines.join("\n")
                );
            }
        }
    }
}
/// One settled interval of a scenario for the visual contract: the intended on-screen content (the sentinels'
/// client areas, read from the OS window state, never from the video) between two recorder markers.
struct ContractStep {
    from_mark: String,
    to_mark: String,
    /// (world rect = [x, y, w, h], rgb) of every visible solid element, and the world rects around them
    /// (title bar, frame, shadow, Planor border) that the author excludes.
    elements: Vec<([i32; 4], [u8; 3])>,
    masks: Vec<[i32; 4]>,
    /// A hover/drag interval: the picture is animated, so it is excluded wholesale and only the predicates run.
    mask_all: bool,
    /// (world rect, rgb, tolerance, min pixels): at least that many pixels of the rect are within tolerance of rgb.
    must_contain: Vec<([i32; 4], [u8; 3], u8, u64)>,
    /// (world rect, rgb, tolerance): no pixel of the rect may be within tolerance of rgb.
    must_differ: Vec<([i32; 4], [u8; 3], u8)>,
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
        if !strict_recording_enabled() || !self.enabled() {
            return;
        }
        thread::sleep(Duration::from_millis(700));
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let n = self.inner.borrow().as_ref().map_or(0, |r| r.steps.len());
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
            r.steps.push(ContractStep {
                from_mark: from,
                to_mark: to,
                elements,
                masks,
                mask_all: false,
                must_contain: vec![],
                must_differ: vec![],
            });
        }
    }

    /// Certify a hover over a drop target. `zone` is the world rect Planor draws its purple drop zone in (the target
    /// tile before the drag, from the OS window state); `under` are the sentinel colours below the zone: the target's
    /// and the dragged window's. The zone is an 18% purple fill (`src/cue.rs`: `CueKind::DropBox`, alpha 0.18) drawn
    /// above everything, so: no pixel of the zone's interior may still show a bare sentinel colour, and the interior
    /// must show purple blended over the target.
    /// The picture inside may also show an inset slot card, so only these predicates run in the interval.
    fn hover_zone(&self, name: &str, zone: [i32; 4], target_rgb: [u8; 3], dragged_rgb: [u8; 3]) {
        if !strict_recording_enabled() || !self.enabled() {
            return;
        }
        let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let n = self.inner.borrow().as_ref().map_or(0, |r| r.steps.len());
        let (from, to) = (format!("{safe}-{n}-start"), format!("{safe}-{n}-end"));
        let inset = 24;
        let interior = [zone[0] + inset, zone[1] + inset, zone[2] - 2 * inset, zone[3] - 2 * inset];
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
            r.steps.push(ContractStep {
                from_mark: from,
                to_mark: to,
                elements: vec![],
                masks: vec![],
                mask_all: true,
                must_contain: vec![
                    (interior, blend(target_rgb), 12, area / 10),
                ],
                must_differ: vec![(interior, target_rgb, 0), (interior, dragged_rgb, 0)],
            });
        }
    }

    /// Write `contract.json` from the recorded steps and the monitor layout in `meta.json`.
    fn write_contract(r: &RecInner) -> Result<(), String> {
        let meta: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(r.dir.join("meta.json")).map_err(|e| format!("meta.json: {e}"))?,
        )
        .map_err(|e| format!("meta.json: {e}"))?;
        let mut monitors = serde_json::Map::new();
        let taskbars: Vec<[i32; 4]> = meta["taskbars"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| ["x", "y", "w", "h"].map(|k| t[k].as_i64().unwrap_or(0) as i32))
                    .collect()
            })
            .unwrap_or_default();
        for m in meta["monitors"].as_array().cloned().unwrap_or_default() {
            let mr = ["x", "y", "w", "h"].map(|k| m["rect"][k].as_i64().unwrap_or(0) as i32);
            let local =
                |w: [i32; 4]| rect_isect(w, mr).map(|i| [i[0] - mr[0], i[1] - mr[1], i[2], i[3]]);
            let mut segs: Vec<serde_json::Value> = vec![];
            let mut prev_end: Option<&str> = None;
            for s in &r.steps {
                let mut gap = serde_json::json!({"mask_all": true, "to_mark": s.from_mark});
                if let Some(p) = prev_end {
                    gap["from_mark"] = p.into();
                }
                segs.push(gap);
                let elements: Vec<_> = s
                    .elements
                    .iter()
                    .filter_map(|(w, rgb)| {
                        local(*w).map(|l| serde_json::json!({"rect": l, "rgb": rgb}))
                    })
                    .collect();
                let masks: Vec<_> = s
                    .masks
                    .iter()
                    .chain(taskbars.iter())
                    .filter_map(|w| local(*w))
                    .collect();
                let contain: Vec<_> = s
                    .must_contain
                    .iter()
                    .filter_map(|(w, rgb, tol, min)| {
                        local(*w).map(|l| serde_json::json!({"rect": l, "rgb": rgb, "tolerance": tol, "min_pixels": min}))
                    })
                    .collect();
                let differ: Vec<_> = s
                    .must_differ
                    .iter()
                    .filter_map(|(w, rgb, tol)| local(*w).map(|l| serde_json::json!({"rect": l, "rgb": rgb, "tolerance": tol})))
                    .collect();
                if s.mask_all {
                    segs.push(serde_json::json!({
                        "from_mark": s.from_mark, "to_mark": s.to_mark, "mask_all": true,
                        "must_contain": contain, "must_differ": differ
                    }));
                } else {
                    segs.push(serde_json::json!({
                        "from_mark": s.from_mark, "to_mark": s.to_mark, "background": [0, 0, 90],
                        "elements": elements, "masks": masks
                    }));
                }
                prev_end = Some(&s.to_mark);
            }
            let mut tail = serde_json::json!({"mask_all": true});
            if let Some(p) = prev_end {
                tail["from_mark"] = p.into();
            }
            segs.push(tail);
            monitors.insert(m["index"].as_i64().unwrap_or(0).to_string(), segs.into());
        }
        let text =
            serde_json::to_string_pretty(&serde_json::json!({ "monitors": monitors })).unwrap();
        fs::write(r.dir.join("contract.json"), text).map_err(|e| format!("contract.json: {e}"))
    }
}
