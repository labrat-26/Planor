// Planor parking-method measurement probe.
//
// Standalone Win32 experiment: launches a real Chrome / Edge / Firefox window with a throwaway profile and a
// frame-counting page (requestAnimationFrame + canvas captureStream into a real <video> with
// requestVideoFrameCallback), applies one parking method to that window directly, samples frames per 2 s,
// captures screenshots, checks hit-testing / real clicks, taskbar and Alt+Tab presence (UI Automation),
// restores and compares the window state exactly.
//
// It never touches a browser it did not launch: the profile directory is unique per run, every process it
// reads or kills must run the target browser executable with that profile path in its command line, and the
// helper refuses to run when any visible window of the target browser (or any planor.exe) is present.

#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, c_void},
    fs,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_NO_MORE_FILES, GetLastError, HWND, INVALID_HANDLE_VALUE, LPARAM, POINT,
        RECT, SetLastError,
    },
    Graphics::{
        Dwm::{
            DWMWA_CLOAK, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
            DwmSetWindowAttribute,
        },
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CAPTUREBLT, CombineRgn,
            CreateCompatibleBitmap, CreateCompatibleDC, CreateRectRgn, CreateSolidBrush,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint, FillRect, GetDC, GetDIBits,
            GetRgnBox, GetWindowRgn, PAINTSTRUCT, RGN_DIFF, ReleaseDC, SRCCOPY, SelectObject,
            SetWindowRgn,
        },
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        LibraryLoader::GetModuleHandleW,
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
            SetThreadDpiAwarenessContext,
        },
        Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, keybd_event, mouse_event},
        WindowsAndMessaging::{
            BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
            GetClientRect, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindow,
            GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, GetWindowTextW,
            GetWindowThreadProcessId, HWND_TOP, HWND_TOPMOST, IsIconic, IsWindowVisible, LWA_ALPHA,
            MA_NOACTIVATE, MSG, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
            SW_HIDE, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetCursorPos,
            SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
            ShowWindow, TranslateMessage, WINDOWPLACEMENT, WM_CLOSE, WM_ERASEBKGND, WM_LBUTTONDOWN,
            WM_MOUSEACTIVATE, WM_PAINT, WM_QUIT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
            WindowFromPoint,
        },
    },
};
use windows58::core::GUID as Guid58;

// ---------------------------------------------------------------------------------------------
// Basic geometry / helpers
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
impl Rect {
    fn right(self) -> i32 {
        self.x + self.w
    }
    fn bottom(self) -> i32 {
        self.y + self.h
    }
    fn from_rect(r: RECT) -> Self {
        Rect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        }
    }
    fn to_rect(self) -> RECT {
        RECT {
            left: self.x,
            top: self.y,
            right: self.right(),
            bottom: self.bottom(),
        }
    }
    fn intersect(self, o: Rect) -> Option<Rect> {
        let x1 = self.x.max(o.x);
        let y1 = self.y.max(o.y);
        let x2 = self.right().min(o.right());
        let y2 = self.bottom().min(o.bottom());
        (x2 > x1 && y2 > y1).then_some(Rect {
            x: x1,
            y: y1,
            w: x2 - x1,
            h: y2 - y1,
        })
    }
    fn center(self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    fn to_json(self) -> serde_json::Value {
        serde_json::json!([self.x, self.y, self.w, self.h])
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn aware() {
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

fn hwnd_of(h: isize) -> HWND {
    h as HWND
}

fn class_of(h: isize) -> String {
    let mut c = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd_of(h), c.as_mut_ptr(), 128) }.max(0) as usize;
    String::from_utf16_lossy(&c[..n])
}

fn title_of(h: isize) -> String {
    let mut t = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd_of(h), t.as_mut_ptr(), 256) }.max(0) as usize;
    String::from_utf16_lossy(&t[..n])
}

fn window_process(h: isize) -> Option<u32> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd_of(h), &mut pid) };
    (pid != 0).then_some(pid)
}

fn fg() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

fn take_foreground(h: isize) -> bool {
    for attempt in 0..4 {
        unsafe {
            keybd_event(0x12, 0, 0, 0); // VK_MENU
            keybd_event(0xE8, 0, 0, 0);
            keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0);
            SetForegroundWindow(hwnd_of(h));
            BringWindowToTop(hwnd_of(h));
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

// ---------------------------------------------------------------------------------------------
// Process identity / safe cleanup (same rules as tests/common/helpers.rs and tests/scn_video.rs)
// ---------------------------------------------------------------------------------------------

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
    fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
}
#[repr(C)]
struct OsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}
const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;

fn process_command_line(pid: u32) -> Option<String> {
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
            h as *mut c_void,
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut ret,
        );
        CloseHandle(h);
        if status < 0 {
            return None;
        }
        let len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
        let ptr = usize::from_ne_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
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

fn process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        let p = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&p)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string()
    }
}

fn normalized_path_text(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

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
    cmdline
        .replace('/', "\\")
        .to_ascii_lowercase()
        .contains(&needle)
}

fn process_parents() -> std::io::Result<HashMap<u32, u32>> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry) == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(snapshot);
            return Err(err);
        }
        let mut parents = HashMap::new();
        loop {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            if Process32NextW(snapshot, &mut entry) == 0 {
                let err = GetLastError();
                CloseHandle(snapshot);
                if err != ERROR_NO_MORE_FILES {
                    return Err(std::io::Error::from_raw_os_error(err as i32));
                }
                return Ok(parents);
            }
        }
    }
}

fn process_in_tree(pid: u32, root: u32, parents: &HashMap<u32, u32>) -> bool {
    if pid == 0 || root == 0 {
        return false;
    }
    let mut current = pid;
    let mut seen = HashSet::new();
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

fn tree_children(root: u32) -> Vec<u32> {
    let Ok(parents) = process_parents() else {
        return Vec::new();
    };
    parents
        .iter()
        .filter(|&(&p, &parent)| p != root && parent == root)
        .map(|(&p, _)| p)
        .collect()
}

fn launch_tree_alive(child: &mut Child, root: u32) -> bool {
    if matches!(child.try_wait(), Ok(None)) {
        return true;
    }
    process_parents()
        .is_ok_and(|parents| parents.keys().any(|&p| process_in_tree(p, root, &parents)))
}

fn taskkill_args(pid: u32) -> Option<Vec<String>> {
    (pid != 0).then(|| vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()])
}

fn kill_verified_pid(pid: u32) -> bool {
    let Some(args) = taskkill_args(pid) else {
        return false;
    };
    use std::os::windows::process::CommandExt;
    match Command::new("taskkill")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(0x08000000)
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

/// All visible top-level windows owned by `exe_name` (case-insensitive basename). Never touches them.
fn visible_windows_of_exe(exe_name: &str) -> Vec<(isize, u32, String, String)> {
    struct Q {
        exe: String,
        out: Vec<(isize, u32, String, String)>,
    }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(h) == 0 {
                return 1;
            }
            let q = &mut *(l as *mut Q);
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == 0 {
                return 1;
            }
            if process_exe_name(pid).eq_ignore_ascii_case(&q.exe) {
                q.out
                    .push((h as isize, pid, class_of(h as isize), title_of(h as isize)));
            }
            1
        }
    }
    let mut q = Q {
        exe: exe_name.to_string(),
        out: vec![],
    };
    unsafe { EnumWindows(Some(cb), &mut q as *mut Q as LPARAM) };
    q.out
}

/// Pids of every process running `exe_name` whose command line contains `identity`'s unique profile path.
/// Only such processes (the probe's own throwaway browser) may be closed or killed.
fn processes_running_identity(exe_name: &str, identity: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    let pids: Vec<u32> = process_parents()
        .map(|m| m.keys().copied().collect())
        .unwrap_or_default();
    for pid in pids {
        if process_runs_identity(pid, exe_name, identity) {
            out.push(pid);
        }
    }
    out
}

fn planor_pids() -> Vec<u32> {
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq planor.exe", "/FO", "CSV", "/NH"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split(',').nth(1)?.trim_matches('"').parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn other_windows_of(keep: isize) -> Vec<isize> {
    struct Q {
        pid: u32,
        keep: isize,
        out: Vec<isize>,
    }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> i32 {
        unsafe {
            let q = &mut *(l as *mut Q);
            let mut p = 0u32;
            GetWindowThreadProcessId(h, &mut p);
            let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
            if p == q.pid
                && h as isize != q.keep
                && IsWindowVisible(h) != 0
                && GetWindow(h, GW_OWNER).is_null()
                && style & (windows_sys::Win32::UI::WindowsAndMessaging::WS_THICKFRAME as u32) != 0
            {
                q.out.push(h as isize);
            }
            1
        }
    }
    let mut q = Q {
        pid: 0,
        keep,
        out: vec![],
    };
    unsafe { GetWindowThreadProcessId(hwnd_of(keep), &mut q.pid) };
    unsafe { EnumWindows(Some(cb), &mut q as *mut Q as LPARAM) };
    q.out
}

fn close_other_windows_of(keep: isize, owner: u32, exe_name: &str, profile: &Path) {
    if window_process(keep) != Some(owner) || !process_runs_identity(owner, exe_name, profile) {
        return;
    }
    for h in other_windows_of(keep) {
        if window_process(h) == Some(owner) && process_runs_identity(owner, exe_name, profile) {
            unsafe { PostMessageW(hwnd_of(h), WM_CLOSE, 0, 0) };
        }
    }
    let until = Instant::now() + Duration::from_secs(4);
    while window_process(keep) == Some(owner)
        && !other_windows_of(keep).is_empty()
        && Instant::now() < until
    {
        thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------------------------
// Frame-counting page + browser launcher
// ---------------------------------------------------------------------------------------------

const PAGE_HTML: &str = r#"<!doctype html><html><head><title>P0 V0 C0</title>
<style>html,body{margin:0;height:100%;background:#ff00ff;overflow:hidden}canvas{display:block;width:320px;height:180px}video{display:block;width:320px;height:180px}</style>
</head><body><canvas id="c" width="320" height="180"></canvas><video id="v" muted autoplay playsinline loop></video>
<script>
let p=0,v=0,c=0;
const cv=document.getElementById('c'), ctx=cv.getContext('2d');
const vid=document.getElementById('v');
let videoOk=false;
try { const stream=cv.captureStream(30); vid.srcObject=stream; vid.play().catch(()=>{}); videoOk=true; } catch(e) {}
function upd(){ document.title='P'+p+' V'+v+' C'+c; }
function paint(){
  p++;
  ctx.fillStyle='#ff00ff'; ctx.fillRect(0,0,cv.width,cv.height);
  ctx.fillStyle='#00ffff'; ctx.fillRect((p*7)%(cv.width-60),20,60,60);
  upd();
  requestAnimationFrame(paint);
}
requestAnimationFrame(paint);
if (videoOk && vid.requestVideoFrameCallback) {
  const onframe=()=>{ v++; upd(); vid.requestVideoFrameCallback(onframe); };
  vid.requestVideoFrameCallback(onframe);
}
document.addEventListener('mousedown', ()=>{ c++; upd(); });
</script></body></html>"#;

const FIREFOX_PREFS: &str = r#"user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("startup.homepage_welcome_url", "");
user_pref("startup.homepage_welcome_url.additional", "");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.shell.skipDefaultBrowserCheckOnFirstRun", true);
user_pref("browser.shell.didSkipDefaultBrowserCheckOnFirstRun", true);
user_pref("browser.startup.upgradeDialog.enabled", false);
user_pref("browser.shell.checkDefaultBrowser.taskbarPin", false);
user_pref("browser.taskbarTabs.enabled", false);
user_pref("browser.messaging-system.whatsNewPanel.enabled", false);
user_pref("messaging-system.rsexperimentloader.enabled", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.features", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.addons", false);
user_pref("browser.newtabpage.activity-stream.feeds.asrouterfeed", false);
user_pref("browser.newtabpage.activity-stream.asrouter.providers.onboarding", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.cfr", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.message-groups", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.messaging-experiments", "");
user_pref("browser.startup.upgradeDialog.pinEnabled", false);
"#;

fn parse_probe_title(title: &str) -> Option<(u64, u64, u64)> {
    let rest = title.strip_prefix('P')?;
    let p_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if p_digits.is_empty() {
        return None;
    }
    let rest = rest[p_digits.len()..].strip_prefix(" V")?;
    let v_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if v_digits.is_empty() {
        return None;
    }
    let rest = rest[v_digits.len()..].strip_prefix(" C")?;
    let c_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if c_digits.is_empty() {
        return None;
    }
    Some((
        p_digits.parse().ok()?,
        v_digits.parse().ok()?,
        c_digits.parse().ok()?,
    ))
}

fn is_probe_title(title: &str) -> bool {
    parse_probe_title(title).is_some()
}

struct Browser {
    hwnd: isize,
    pid: u32,
    exe_name: String,
    exe: PathBuf,
    child: Child,
    window_owner: Option<OwnedHandle>,
    profile: PathBuf,
    launch_args: Vec<String>,
}

impl Browser {
    fn exe(name: &str) -> Option<PathBuf> {
        let candidates: &[&str] = match name {
            "chrome" => &[
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            ],
            "firefox" => &[
                r"C:\Program Files\Mozilla Firefox\firefox.exe",
                r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe",
            ],
            _ => &[
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            ],
        };
        candidates.iter().map(PathBuf::from).find(|p| p.exists())
    }

    fn class(name: &str) -> &'static str {
        if name == "firefox" {
            "MozillaWindowClass"
        } else {
            "Chrome_WidgetWin_1"
        }
    }

    fn launch(name: &str, extra_flags: &[&str], tag: &str) -> Result<Self, String> {
        let exe = Self::exe(name).ok_or_else(|| format!("{name}: executable not found"))?;
        let exe_name = exe
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string();
        if exe_name.is_empty() {
            return Err(format!("{name}: browser executable has no file name"));
        }
        let before = probe_browser_windows();
        let profile = std::env::temp_dir().join(format!(
            "planor-parking-probe-{}-{}-{}",
            name,
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&profile);
        fs::create_dir_all(&profile).map_err(|e| format!("profile dir: {e}"))?;
        let page = profile.join("frames.html");
        fs::write(&page, PAGE_HTML).map_err(|e| format!("page write: {e}"))?;
        let mut cmd = Command::new(&exe);
        let mut args: Vec<String> = vec![];
        if name == "firefox" {
            fs::write(profile.join("user.js"), FIREFOX_PREFS).map_err(|e| format!("prefs: {e}"))?;
            args.push("-profile".into());
            args.push(profile.to_string_lossy().to_string());
            args.extend([
                "-no-remote".into(),
                "-new-instance".into(),
                "-new-window".into(),
            ]);
            args.push(format!(
                "file:///{}",
                page.to_string_lossy().replace('\\', "/")
            ));
        } else {
            args.push(format!("--user-data-dir={}", profile.display()));
            args.extend([
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
                "--new-window".into(),
                "--autoplay-policy=no-user-gesture-required".into(),
                "--window-size=900,700".into(),
                "--window-position=100,100".into(),
                format!(
                    "--app=file:///{}",
                    page.to_string_lossy().replace('\\', "/")
                ),
            ]);
            let mut disabled_features: Vec<String> = vec![];
            if name == "edge" {
                // Suppress the Edge first-run / Windows-account sync modal (it is a second, owned
                // top-level window that would cover the probe page and pollute visibility/input).
                args.extend([
                    "--disable-fre".into(),
                    "--no-service-autorun".into(),
                    "--disable-sync".into(),
                ]);
                for f in [
                    "msEdgeFirstRunExperience",
                    "msEdgeSyncPromo",
                    "msEdgeSigninPromo",
                ] {
                    disabled_features.push(f.into());
                }
            }
            for f in extra_flags {
                if let Some(rest) = f.strip_prefix("--disable-features=") {
                    disabled_features.extend(rest.split(',').map(str::to_string));
                } else {
                    args.push((*f).into());
                }
            }
            if !disabled_features.is_empty() {
                args.push(format!(
                    "--disable-features={}",
                    disabled_features.join(",")
                ));
            }
        }
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().map_err(|e| format!("spawn {name}: {e}"))?;
        let mut browser = Self {
            hwnd: 0,
            pid: child.id(),
            exe_name,
            exe,
            child,
            window_owner: None,
            profile,
            launch_args: args,
        };
        let until = Instant::now() + Duration::from_secs(20);
        let mut empty_tree_polls = 0u32;
        while Instant::now() < until {
            let alive = launch_tree_alive(&mut browser.child, browser.pid)
                || !processes_running_identity(&browser.exe_name, &browser.profile).is_empty();
            if alive {
                empty_tree_polls = 0;
            } else {
                empty_tree_polls += 1;
                if empty_tree_polls >= 60 {
                    return Err(format!(
                        "{name}: launched browser tree disappeared before a window appeared"
                    ));
                }
            }
            let new_windows: Vec<isize> = probe_browser_windows()
                .into_iter()
                .filter(|h| !before.contains(h))
                .collect();
            if !new_windows.is_empty() {
                let parents = process_parents().map_err(|e| format!("process table: {e}"))?;
                for h in new_windows {
                    let Some(owner) = window_process(h) else {
                        continue;
                    };
                    if !process_in_tree(owner, browser.pid, &parents) {
                        return Err(format!(
                            "{name}: unrelated browser window {h:#x} from pid {owner} appeared; not touched"
                        ));
                    }
                    if !process_runs_identity(owner, &browser.exe_name, &browser.profile) {
                        return Err(format!(
                            "{name}: window {h:#x} owned by pid {owner} does not run the probe's own profile; not touched"
                        ));
                    }
                    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, owner) };
                    if raw.is_null() {
                        return Err(format!("{name}: cannot retain verified owner pid {owner}"));
                    }
                    let owner_handle = unsafe { OwnedHandle::from_raw_handle(raw as _) };
                    if window_process(h) != Some(owner) {
                        continue;
                    }
                    let parents = process_parents().map_err(|e| format!("process table: {e}"))?;
                    if !process_in_tree(owner, browser.pid, &parents) {
                        return Err(format!(
                            "{name}: browser owner pid {owner} changed before retention"
                        ));
                    }
                    browser.hwnd = h;
                    browser.window_owner = Some(owner_handle);
                    thread::sleep(Duration::from_millis(1200));
                    if !launch_tree_alive(&mut browser.child, browser.pid) {
                        return Err(format!(
                            "{name}: launched browser tree disappeared before cleanup"
                        ));
                    }
                    let parents = process_parents().map_err(|e| format!("process table: {e}"))?;
                    if !process_in_tree(owner, browser.pid, &parents)
                        || !process_runs_identity(owner, &browser.exe_name, &browser.profile)
                    {
                        return Err(format!(
                            "{name}: window owner pid {owner} failed identity recheck"
                        ));
                    }
                    close_other_windows_of(h, owner, &browser.exe_name, &browser.profile);
                    // Safety: any visible window of this exe must belong to the probe's own profile tree.
                    for (w, pid, cls, title) in visible_windows_of_exe(&browser.exe_name) {
                        if w == h {
                            continue;
                        }
                        if !process_runs_identity(pid, &browser.exe_name, &browser.profile) {
                            return Err(format!(
                                "{name}: foreign visible window {w:#x} pid {pid} class {cls} title {title:?} present; aborting"
                            ));
                        }
                    }
                    return Ok(browser);
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(format!(
            "{name}: no frame-counting window appeared within 20 s"
        ))
    }

    fn frames(&self) -> Option<(u64, u64, u64)> {
        parse_probe_title(&title_of(self.hwnd))
    }

    fn sample_ms(&self, ms: u64) -> (u64, u64, u64) {
        let a = self.frames().unwrap_or((0, 0, 0));
        thread::sleep(Duration::from_millis(ms));
        let b = self.frames().unwrap_or(a);
        (
            b.0.saturating_sub(a.0),
            b.1.saturating_sub(a.1),
            b.2.saturating_sub(a.2),
        )
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Kill only processes running this browser exe with this run's unique profile path in their
        // command line. Firefox relaunches through an intermediate launcher, so scan by identity
        // rather than relying only on the spawned root's direct children.
        let root_alive = matches!(self.child.try_wait(), Ok(None));
        let mut targets = processes_running_identity(&self.exe_name, &self.profile);
        if root_alive
            && process_runs_identity(self.pid, &self.exe_name, &self.profile)
            && !targets.contains(&self.pid)
        {
            targets.push(self.pid);
        }
        let mut killed_any = false;
        let mut all_ok = true;
        for &pid in &targets {
            if !process_runs_identity(pid, &self.exe_name, &self.profile) {
                continue; // already gone (killed with its parent tree)
            }
            killed_any = true;
            let ok = kill_verified_pid(pid);
            // A process that vanished between the identity check and taskkill is already gone.
            if !ok && process_runs_identity(pid, &self.exe_name, &self.profile) {
                all_ok = false;
            }
        }
        let mut remaining = processes_running_identity(&self.exe_name, &self.profile);
        for _ in 0..20 {
            if remaining.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(150));
            remaining = processes_running_identity(&self.exe_name, &self.profile);
        }
        if !killed_any || !all_ok || !remaining.is_empty() {
            eprintln!(
                "browser tree of root {} was not safely terminated (remaining pids {remaining:?}); profile {} left alone",
                self.pid,
                self.profile.display()
            );
            return;
        }
        let _ = self.child.wait();
        for _ in 0..20 {
            if fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Visible top-level browser windows whose title is our probe's frame-counting title.
fn probe_browser_windows() -> Vec<isize> {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(h) == 0 {
                return 1;
            }
            let class = class_of(h as isize);
            if class.starts_with("Chrome_WidgetWin") || class == "MozillaWindowClass" {
                if is_probe_title(&title_of(h as isize)) {
                    (*(l as *mut Vec<isize>)).push(h as isize);
                }
            }
            1
        }
    }
    let mut v: Vec<isize> = vec![];
    unsafe { EnumWindows(Some(cb), &mut v as *mut Vec<isize> as LPARAM) };
    v
}

// ---------------------------------------------------------------------------------------------
// Helper UI thread: backdrop sentinel, control window, topmost cover
// ---------------------------------------------------------------------------------------------

static SENTINEL_CLICKS: AtomicU64 = AtomicU64::new(0);
static CONTROL_CLICKS: AtomicU64 = AtomicU64::new(0);
static COVER_CLICKS: AtomicU64 = AtomicU64::new(0);
static CLASS_SENTINEL: OnceLock<String> = OnceLock::new();
static CLASS_CONTROL: OnceLock<String> = OnceLock::new();
static CLASS_COVER: OnceLock<String> = OnceLock::new();

const RGB_SENTINEL: u32 = 0x0000FF00; // COLORREF 0x00BBGGRR = pure green (0,255,0)
const RGB_CONTROL: u32 = 0x00808080;
const RGB_COVER: u32 = 0x00FF0000; // pure blue (0,0,255)

unsafe fn paint_solid(h: HWND, m: u32, w: usize, rgb: u32) -> Option<isize> {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = if m == WM_PAINT {
            BeginPaint(h, &mut ps)
        } else {
            w as _
        };
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetClientRect(h, &mut rc);
        let br = CreateSolidBrush(rgb);
        FillRect(dc, &rc, br);
        DeleteObject(br as _);
        if m == WM_PAINT {
            EndPaint(h, &ps);
            return Some(0);
        }
        Some(1)
    }
}

unsafe extern "system" fn sentinel_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe {
        if m == WM_ERASEBKGND || m == WM_PAINT {
            return paint_solid(h, m, w, RGB_SENTINEL).unwrap();
        }
        if m == WM_LBUTTONDOWN {
            SENTINEL_CLICKS.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        if m == WM_MOUSEACTIVATE {
            return MA_NOACTIVATE as isize;
        }
        DefWindowProcW(h, m, w, l)
    }
}

unsafe extern "system" fn control_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe {
        if m == WM_ERASEBKGND || m == WM_PAINT {
            return paint_solid(h, m, w, RGB_CONTROL).unwrap();
        }
        if m == WM_LBUTTONDOWN {
            CONTROL_CLICKS.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        DefWindowProcW(h, m, w, l)
    }
}

unsafe extern "system" fn cover_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe {
        if m == WM_ERASEBKGND || m == WM_PAINT {
            return paint_solid(h, m, w, RGB_COVER).unwrap();
        }
        if m == WM_LBUTTONDOWN {
            COVER_CLICKS.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        if m == WM_MOUSEACTIVATE {
            return MA_NOACTIVATE as isize;
        }
        DefWindowProcW(h, m, w, l)
    }
}

fn register_class(name: &str, proc_: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize) {
    let name_w = wide(name);
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(proc_),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: name_w.as_ptr(),
    };
    unsafe { RegisterClassW(&wc) };
}

enum UiCmd {
    CreateCover(Rect, u8, mpsc::Sender<isize>),
    DestroyCover,
    RaiseHelpers(mpsc::Sender<()>),
    Quit,
}

struct UiHandles {
    sentinel: isize,
    control: isize,
    tx: mpsc::Sender<UiCmd>,
    join: Option<thread::JoinHandle<()>>,
}

impl UiHandles {
    fn start() -> Result<Self, String> {
        let pid = std::process::id();
        let s_cls = format!("ParkProbeSentinel{pid}");
        let c_cls = format!("ParkProbeControl{pid}");
        let v_cls = format!("ParkProbeCover{pid}");
        let _ = CLASS_SENTINEL.set(s_cls.clone());
        let _ = CLASS_CONTROL.set(c_cls.clone());
        let _ = CLASS_COVER.set(v_cls.clone());
        register_class(&s_cls, sentinel_proc);
        register_class(&c_cls, control_proc);
        register_class(&v_cls, cover_proc);
        let (ready_tx, ready_rx) = mpsc::channel::<(isize, isize)>();
        let (tx, rx) = mpsc::channel::<UiCmd>();
        let join = thread::spawn(move || {
            aware();
            unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                let w = GetSystemMetrics(0);
                let h = GetSystemMetrics(1);
                let sentinel = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    wide(&s_cls).as_ptr(),
                    wide("ParkProbeSentinel").as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    0,
                    0,
                    w,
                    h,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                ) as isize;
                let control = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    wide(&c_cls).as_ptr(),
                    wide("ParkProbe Control").as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    1400,
                    80,
                    160,
                    100,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                ) as isize;
                let _ = ready_tx.send((sentinel, control));
                let mut cover: isize = 0;
                'outer: loop {
                    let mut msg = std::mem::zeroed::<MSG>();
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, 1) != 0 {
                        if msg.message == WM_QUIT {
                            break 'outer;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    match rx.try_recv() {
                        Ok(UiCmd::CreateCover(rect, mode, reply)) => {
                            if cover != 0 {
                                DestroyWindow(hwnd_of(cover));
                            }
                            let ex = match mode {
                                0 => WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                                1 | 3 => WS_EX_TOPMOST,
                                _ => 0,
                            };
                            let style = if mode == 3 {
                                windows_sys::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW
                                    | WS_VISIBLE
                            } else {
                                WS_POPUP | WS_VISIBLE
                            };
                            cover = CreateWindowExW(
                                ex,
                                wide(&v_cls).as_ptr(),
                                wide("ParkProbe Cover").as_ptr(),
                                style,
                                rect.x,
                                rect.y,
                                rect.w,
                                rect.h,
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                hinst,
                                std::ptr::null(),
                            ) as isize;
                            if cover != 0 {
                                let insert_after = if mode == 0 || mode == 1 || mode == 3 {
                                    HWND_TOPMOST
                                } else {
                                    HWND_TOP
                                };
                                SetWindowPos(
                                    hwnd_of(cover),
                                    insert_after,
                                    rect.x,
                                    rect.y,
                                    rect.w,
                                    rect.h,
                                    SWP_NOACTIVATE,
                                );
                                ShowWindow(hwnd_of(cover), SW_SHOWNOACTIVATE);
                                SendMessageW(hwnd_of(cover), WM_PAINT, 0, 0);
                            }
                            let _ = reply.send(cover);
                        }
                        Ok(UiCmd::DestroyCover) => {
                            if cover != 0 {
                                DestroyWindow(hwnd_of(cover));
                                cover = 0;
                            }
                        }
                        Ok(UiCmd::RaiseHelpers(reply)) => {
                            if sentinel != 0 {
                                SetWindowPos(
                                    hwnd_of(sentinel),
                                    HWND_TOP,
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                            }
                            if control != 0 {
                                SetWindowPos(
                                    hwnd_of(control),
                                    HWND_TOP,
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                            }
                            let _ = reply.send(());
                        }
                        Ok(UiCmd::Quit) => break,
                        Err(mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(4)),
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                if cover != 0 {
                    DestroyWindow(hwnd_of(cover));
                }
                DestroyWindow(hwnd_of(control));
                DestroyWindow(hwnd_of(sentinel));
                PostQuitMessage(0);
            }
        });
        let (sentinel, control) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("helper UI thread did not start: {e}"))?;
        if sentinel == 0 || control == 0 {
            return Err("helper windows failed to create".into());
        }
        thread::sleep(Duration::from_millis(250));
        Ok(Self {
            sentinel,
            control,
            tx,
            join: Some(join),
        })
    }

    fn create_cover(&self, rect: Rect, mode: u8) -> Result<isize, String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(UiCmd::CreateCover(rect, mode, tx))
            .map_err(|_| "helper UI thread gone".to_string())?;
        let h = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "cover create timeout".to_string())?;
        if h == 0 {
            return Err("cover window failed to create".into());
        }
        thread::sleep(Duration::from_millis(200));
        Ok(h)
    }

    fn destroy_cover(&self) {
        let _ = self.tx.send(UiCmd::DestroyCover);
        thread::sleep(Duration::from_millis(150));
    }

    fn raise_helpers(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(UiCmd::RaiseHelpers(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        thread::sleep(Duration::from_millis(80));
    }
}

impl Drop for UiHandles {
    fn drop(&mut self) {
        let _ = self.tx.send(UiCmd::Quit);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Screenshots (GDI BitBlt of the composed desktop)
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Img {
    w: i32,
    h: i32,
    rgb: Vec<u8>,
}

impl Img {
    fn pixel(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return None;
        }
        let i = ((y * self.w + x) * 3) as usize;
        Some((self.rgb[i], self.rgb[i + 1], self.rgb[i + 2]))
    }
    fn save_png(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = fs::File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut enc =
            png::Encoder::new(std::io::BufWriter::new(file), self.w as u32, self.h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(&self.rgb)
            .map_err(|e| format!("png data: {e}"))?;
        Ok(())
    }
}

fn capture_screen() -> Result<Img, String> {
    unsafe {
        let w = GetSystemMetrics(0);
        let h = GetSystemMetrics(1);
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return Err("GetDC(NULL) failed".into());
        }
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if mem.is_null() || bmp.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err("capture DC/bitmap failed".into());
        }
        let old = SelectObject(mem, bmp as _);
        let ok = BitBlt(mem, 0, 0, w, h, screen, 0, 0, SRCCOPY | CAPTUREBLT);
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            mem,
            bmp as _,
            0,
            h as u32,
            bgra.as_mut_ptr() as *mut c_void,
            &mut bi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem, old);
        DeleteObject(bmp as _);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        if ok == 0 || lines == 0 {
            return Err("BitBlt/GetDIBits failed".into());
        }
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for i in 0..(w * h) as usize {
            rgb[i * 3] = bgra[i * 4 + 2];
            rgb[i * 3 + 1] = bgra[i * 4 + 1];
            rgb[i * 3 + 2] = bgra[i * 4];
        }
        Ok(Img { w, h, rgb })
    }
}

// ---------------------------------------------------------------------------------------------
// Public IVirtualDesktopManager (raw COM) + winvd for desktop creation/removal
// ---------------------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}
impl Guid {
    fn to_string_braced(self) -> String {
        format!(
            "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7]
        )
    }
}

const CLSID_VIRTUAL_DESKTOP_MANAGER: Guid = Guid {
    data1: 0xaa509086,
    data2: 0x5ca9,
    data3: 0x4c25,
    data4: [0x8f, 0x95, 0x58, 0x9d, 0x3c, 0x07, 0xb4, 0x8a],
};
const IID_IVIRTUAL_DESKTOP_MANAGER: Guid = Guid {
    data1: 0xa5cd92ff,
    data2: 0x29be,
    data3: 0x454c,
    data4: [0x8d, 0x04, 0xd8, 0x28, 0x79, 0xfb, 0x3f, 0x1b],
};

#[repr(C)]
struct IVdmVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    is_window_on_current_virtual_desktop:
        unsafe extern "system" fn(*mut c_void, HWND, *mut i32) -> i32,
    get_window_desktop_id: unsafe extern "system" fn(*mut c_void, HWND, *mut Guid) -> i32,
    move_window_to_desktop: unsafe extern "system" fn(*mut c_void, HWND, *const Guid) -> i32,
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoCreateInstance(
        rclsid: *const Guid,
        punk_outer: *mut c_void,
        clsctx: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
}

fn com_init() {
    unsafe {
        CoInitializeEx(std::ptr::null_mut(), 2); // COINIT_APARTMENTTHREADED
    }
}

struct Vdm {
    ptr: *mut c_void,
}
unsafe impl Send for Vdm {}
impl Vdm {
    fn new() -> Result<Self, String> {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_VIRTUAL_DESKTOP_MANAGER,
                std::ptr::null_mut(),
                23, // CLSCTX_ALL
                &IID_IVIRTUAL_DESKTOP_MANAGER,
                &mut ptr,
            )
        };
        if hr < 0 || ptr.is_null() {
            return Err(format!(
                "CoCreateInstance(VirtualDesktopManager) hr=0x{:08X}",
                hr as u32
            ));
        }
        Ok(Self { ptr })
    }
    fn vtbl(&self) -> &IVdmVtbl {
        unsafe { &**(self.ptr as *mut *const IVdmVtbl) }
    }
    fn is_on_current(&self, h: isize) -> Option<bool> {
        let mut v = 0i32;
        let hr = unsafe {
            (self.vtbl().is_window_on_current_virtual_desktop)(self.ptr, hwnd_of(h), &mut v)
        };
        (hr >= 0).then_some(v != 0)
    }
    fn desktop_id(&self, h: isize) -> Result<Guid, i32> {
        let mut g = Guid {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        };
        let hr = unsafe { (self.vtbl().get_window_desktop_id)(self.ptr, hwnd_of(h), &mut g) };
        if hr >= 0 { Ok(g) } else { Err(hr) }
    }
    fn move_to_desktop(&self, h: isize, g: &Guid) -> i32 {
        unsafe { (self.vtbl().move_window_to_desktop)(self.ptr, hwnd_of(h), g) }
    }
}
impl Drop for Vdm {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.vtbl().release)(self.ptr) };
        }
    }
}

fn guid58_to_ours(g: Guid58) -> Guid {
    Guid {
        data1: g.data1,
        data2: g.data2,
        data3: g.data3,
        data4: g.data4,
    }
}

// ---------------------------------------------------------------------------------------------
// Window state snapshot
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Snapshot {
    outer: Rect,
    ext: Rect,
    ext_valid: bool,
    style: u32,
    exstyle: u32,
    visible: bool,
    iconic: bool,
    cloaked: Option<u32>,
    region_kind: i32,
    region_box: Option<Rect>,
    desktop_id: Option<String>,
    placement_show: u32,
    placement_normal: Rect,
    dpi: u32,
}

fn snapshot(h: isize) -> Snapshot {
    unsafe {
        let mut r = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(hwnd_of(h), &mut r);
        let outer = Rect::from_rect(r);
        let mut ext_r = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let hr = DwmGetWindowAttribute(
            hwnd_of(h),
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut ext_r as *mut _ as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        let ext_valid = hr >= 0 && ext_r.right > ext_r.left && ext_r.bottom > ext_r.top;
        let ext = if ext_valid {
            Rect::from_rect(ext_r)
        } else {
            outer
        };
        let style = GetWindowLongPtrW(hwnd_of(h), GWL_STYLE) as u32;
        let exstyle = GetWindowLongPtrW(hwnd_of(h), GWL_EXSTYLE) as u32;
        let visible = IsWindowVisible(hwnd_of(h)) != 0;
        let iconic = IsIconic(hwnd_of(h)) != 0;
        let mut cloaked_val = 0u32;
        let chr = DwmGetWindowAttribute(
            hwnd_of(h),
            DWMWA_CLOAKED as u32,
            &mut cloaked_val as *mut _ as *mut c_void,
            4,
        );
        let cloaked = (chr >= 0).then_some(cloaked_val);
        let probe = CreateRectRgn(0, 0, 1, 1);
        let region_kind = if probe.is_null() {
            -1
        } else {
            GetWindowRgn(hwnd_of(h), probe)
        };
        let mut region_box = None;
        if !probe.is_null() {
            if region_kind > 0 {
                let mut rb = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetRgnBox(probe, &mut rb) > 0 {
                    region_box = Some(Rect::from_rect(rb));
                }
            }
            DeleteObject(probe as _);
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(hwnd_of(h), &mut wp);
        let desktop_id = Vdm::new()
            .ok()
            .and_then(|v| v.desktop_id(h).ok())
            .map(|g| g.to_string_braced());
        let dpi = GetDpiForWindow(hwnd_of(h));
        Snapshot {
            outer,
            ext,
            ext_valid,
            style,
            exstyle,
            visible,
            iconic,
            cloaked,
            region_kind,
            region_box,
            desktop_id,
            placement_show: wp.showCmd,
            placement_normal: Rect::from_rect(wp.rcNormalPosition),
            dpi,
        }
    }
}

fn snapshot_to_json(s: &Snapshot) -> serde_json::Value {
    serde_json::json!({
        "outer": s.outer.to_json(),
        "ext": s.ext.to_json(),
        "ext_valid": s.ext_valid,
        "style": format!("0x{:08X}", s.style),
        "exstyle": format!("0x{:08X}", s.exstyle),
        "visible": s.visible,
        "iconic": s.iconic,
        "cloaked": s.cloaked,
        "region_kind": s.region_kind,
        "region_box": s.region_box.map(|r| r.to_json()),
        "desktop_id": s.desktop_id,
        "placement_show": s.placement_show,
        "placement_normal": s.placement_normal.to_json(),
        "dpi": s.dpi,
    })
}

fn snapshot_diffs(a: &Snapshot, b: &Snapshot) -> Vec<String> {
    let mut d = vec![];
    if a.outer != b.outer {
        d.push(format!("outer {:?} != {:?}", a.outer, b.outer));
    }
    if a.ext_valid != b.ext_valid || (a.ext_valid && a.ext != b.ext) {
        d.push(format!("ext {:?} != {:?}", a.ext, b.ext));
    }
    if a.style != b.style {
        d.push(format!("style 0x{:08X} != 0x{:08X}", a.style, b.style));
    }
    if a.exstyle != b.exstyle {
        d.push(format!(
            "exstyle 0x{:08X} != 0x{:08X}",
            a.exstyle, b.exstyle
        ));
    }
    if a.visible != b.visible {
        d.push(format!("visible {} != {}", a.visible, b.visible));
    }
    if a.iconic != b.iconic {
        d.push(format!("iconic {} != {}", a.iconic, b.iconic));
    }
    if a.cloaked != b.cloaked {
        d.push(format!("cloaked {:?} != {:?}", a.cloaked, b.cloaked));
    }
    if a.region_kind != b.region_kind || a.region_box != b.region_box {
        d.push(format!(
            "region kind/box {:?}/{:?} != {:?}/{:?}",
            a.region_kind, a.region_box, b.region_kind, b.region_box
        ));
    }
    if a.desktop_id != b.desktop_id {
        d.push(format!(
            "desktop_id {:?} != {:?}",
            a.desktop_id, b.desktop_id
        ));
    }
    if a.placement_show != b.placement_show || a.placement_normal != b.placement_normal {
        d.push(format!(
            "placement show/normal {}/{:?} != {}/{:?}",
            a.placement_show, a.placement_normal, b.placement_show, b.placement_normal
        ));
    }
    d
}

// ---------------------------------------------------------------------------------------------
// Hit test, click test, taskbar/Alt+Tab UIA
// ---------------------------------------------------------------------------------------------

fn root_of(h: isize) -> isize {
    let r = unsafe { GetAncestor(hwnd_of(h), GA_ROOT) };
    if r.is_null() { h } else { r as isize }
}

fn window_at(x: i32, y: i32) -> (isize, String, u32, String) {
    let pt = POINT { x, y };
    let h = unsafe { WindowFromPoint(pt) } as isize;
    if h == 0 {
        return (0, String::new(), 0, String::new());
    }
    let root = root_of(h);
    (
        root,
        class_of(root),
        window_process(root).unwrap_or(0),
        title_of(root),
    )
}

fn click_at(x: i32, y: i32) {
    unsafe {
        SetCursorPos(x, y);
        thread::sleep(Duration::from_millis(40));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        thread::sleep(Duration::from_millis(30));
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
    }
    thread::sleep(Duration::from_millis(220));
}

fn base64_utf16(s: &str) -> String {
    let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(b2 & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

const UIA_SCRIPT: &str = r#"
$ErrorActionPreference='Continue'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$root=[System.Windows.Automation.AutomationElement]::RootElement
$taskbar=@()
try {
 $tray=$root.FindFirst([System.Windows.Automation.TreeScope]::Children,(New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ClassNameProperty,"Shell_TrayWnd")))
 if($tray -ne $null){
  $btns=$tray.FindAll([System.Windows.Automation.TreeScope]::Descendants,(New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty,[System.Windows.Automation.ControlType]::Button)))
  foreach($b in $btns){ try { $n=$b.Current.Name; if($n){$taskbar+=$n} } catch {} }
 }
} catch {}
$alttab=@()
[Console]::Out.Write((@{taskbar=$taskbar;alttab=$alttab} | ConvertTo-Json -Compress))
"#;

fn uia_shell_check(alttab_shot_path: Option<&Path>) -> serde_json::Value {
    use std::os::windows::process::CommandExt;
    let fg_before = fg();
    // Taskbar via UIA (no keys held).
    let enc = base64_utf16(UIA_SCRIPT);
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &enc,
        ])
        .creation_flags(0x08000000)
        .output();
    // Alt+Tab from this process: open, capture the switcher, cancel with Esc before releasing Alt.
    // The modern Win11 Alt+Tab switcher exposes no UIA list items; count the page's magenta pixels in the
    // switcher screenshot to detect the probe window's thumbnail.
    unsafe {
        keybd_event(0x12, 0, 0, 0);
        thread::sleep(Duration::from_millis(80));
        keybd_event(0x09, 0, 0, 0);
        thread::sleep(Duration::from_millis(80));
        keybd_event(0x09, 0, KEYEVENTF_KEYUP, 0);
    }
    thread::sleep(Duration::from_millis(650));
    let alttab_magenta = match capture_screen() {
        Ok(img) => {
            if let Some(p) = alttab_shot_path {
                let _ = img.save_png(p);
            }
            count_magenta(&img, full_monitor())
        }
        Err(_) => -1,
    };
    unsafe {
        keybd_event(0x1B, 0, 0, 0);
        thread::sleep(Duration::from_millis(80));
        keybd_event(0x1B, 0, KEYEVENTF_KEYUP, 0);
        thread::sleep(Duration::from_millis(80));
        keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0);
    }
    thread::sleep(Duration::from_millis(200));
    let fg_after = fg();
    let mut result = match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(mut v) => {
                    let tb = v["taskbar"].as_array().cloned().unwrap_or_default();
                    let at = v["alttab"].as_array().cloned().unwrap_or_default();
                    let tb_names: Vec<String> = tb
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect();
                    let at_names: Vec<String> = at
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect();
                    v["taskbar"] = serde_json::json!(tb_names);
                    v["alttab"] = serde_json::json!(at_names);
                    v["stderr"] = serde_json::json!(String::from_utf8_lossy(&o.stderr).trim());
                    v
                }
                Err(e) => serde_json::json!({
                    "error": format!("UIA JSON parse: {e}"),
                    "raw_stdout": text,
                    "raw_stderr": String::from_utf8_lossy(&o.stderr).to_string(),
                }),
            }
        }
        Err(e) => serde_json::json!({"error": format!("powershell spawn: {e}")}),
    };
    result["fg_before"] = serde_json::json!(format!("{fg_before:#x}"));
    result["fg_after"] = serde_json::json!(format!("{fg_after:#x}"));
    result["fg_unchanged"] = serde_json::json!(fg_before == fg_after);
    result["alttab_magenta_px"] = serde_json::json!(alttab_magenta);
    result
}

// ---------------------------------------------------------------------------------------------
// Region helpers
// ---------------------------------------------------------------------------------------------

fn region_signature(h: isize) -> (i32, Option<Rect>) {
    unsafe {
        let probe = CreateRectRgn(0, 0, 1, 1);
        if probe.is_null() {
            return (-1, None);
        }
        let kind = GetWindowRgn(hwnd_of(h), probe);
        let mut rb = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let box_ = if kind > 0 && GetRgnBox(probe, &mut rb) > 0 {
            Some(Rect::from_rect(rb))
        } else {
            None
        };
        DeleteObject(probe as _);
        (kind, box_)
    }
}

/// Planor's hiding region: full window rect minus every monitor rectangle (FULL outer rect).
fn install_hiding_region(h: isize, outer: Rect, monitors: &[Rect]) -> Result<(), String> {
    unsafe {
        let rgn = CreateRectRgn(0, 0, outer.w.max(1), outer.h.max(1));
        if rgn.is_null() {
            return Err("CreateRectRgn failed".into());
        }
        for m in monitors {
            let cut = CreateRectRgn(
                m.x - outer.x,
                m.y - outer.y,
                m.x + m.w - outer.x,
                m.y + m.h - outer.y,
            );
            if !cut.is_null() {
                CombineRgn(rgn, rgn, cut, RGN_DIFF);
                DeleteObject(cut as _);
            }
        }
        let ok = SetWindowRgn(hwnd_of(h), rgn, 0);
        if ok == 0 {
            DeleteObject(rgn as _);
            return Err(format!("SetWindowRgn returned 0 (err {})", GetLastError()));
        }
        Ok(())
    }
}

fn clear_region(h: isize) -> Result<(), String> {
    let ok = unsafe { SetWindowRgn(hwnd_of(h), std::ptr::null_mut(), 1) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        Err(format!("SetWindowRgn(NULL) returned 0 (err {err})"))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Candidate methods
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Method {
    A,  // bottom 1 px on-monitor + hiding region (Planor baseline)
    A2, // top 1 px on-monitor + hiding region (isolates region from taskbar cover)
    A3, // extra: bottom 1 px at the work-area edge (above the taskbar) + hiding region
    B,  // top 1 px on-monitor, no region (visible strip)
    C,  // fully off-screen far right
    D,  // layered, alpha 0, transparent/noactivate/toolwindow, stays on-monitor
    E,  // moved to a newly created virtual desktop (public IVirtualDesktopManager)
    F,  // stays on-monitor, covered by Planor-owned topmost window
    G1, // browser flags (no occlusion/backgrounding) + off-screen far right
    G2, // browser flags + minimize SW_SHOWMINNOACTIVE
    G0, // minimize SW_SHOWMINNOACTIVE without flags
    H,  // bottom 1 px on-monitor, no region (behind taskbar)
    I,  // DwmSetWindowAttribute(DWMWA_CLOAK) on the foreign window
    J,  // ShowWindow(SW_HIDE)
    E2, // extra: move to a new virtual desktop via winvd private IApplicationView path
    B4, // extra: top 4 px exposed strip, no region (shows how much of the edge actually renders)
    F2, // extra: topmost cover WITHOUT toolwindow/noactivate (plain occluder window)
    F3, // extra: plain cover NON-topmost, raised above the browser in normal Z order
    F4, // extra: ordinary overlapped (caption + thickframe) topmost cover
}
impl Method {
    fn name(self) -> &'static str {
        match self {
            Method::A => "A",
            Method::A2 => "A2",
            Method::A3 => "A3",
            Method::B => "B",
            Method::C => "C",
            Method::D => "D",
            Method::E => "E",
            Method::E2 => "E2",
            Method::B4 => "B4",
            Method::F => "F",
            Method::F2 => "F2",
            Method::F3 => "F3",
            Method::F4 => "F4",
            Method::G1 => "G1",
            Method::G2 => "G2",
            Method::G0 => "G0",
            Method::H => "H",
            Method::I => "I",
            Method::J => "J",
        }
    }
    fn parse(s: &str) -> Option<Method> {
        Some(match s {
            "A" => Method::A,
            "A2" => Method::A2,
            "A3" => Method::A3,
            "B" => Method::B,
            "C" => Method::C,
            "D" => Method::D,
            "E" => Method::E,
            "E2" => Method::E2,
            "B4" => Method::B4,
            "F" => Method::F,
            "F2" => Method::F2,
            "F3" => Method::F3,
            "F4" => Method::F4,
            "G1" | "G" => Method::G1,
            "G2" => Method::G2,
            "G0" => Method::G0,
            "H" => Method::H,
            "I" => Method::I,
            "J" => Method::J,
            _ => return None,
        })
    }
    fn uses_flags(self) -> bool {
        matches!(self, Method::G1 | Method::G2)
    }
}

struct Applied {
    watch: Option<Rect>,
    cover_rect: Option<Rect>,
    foreign_writes: Vec<String>,
    parked_info: serde_json::Value,
    notes: Vec<String>,
    click_point: Option<(i32, i32)>,
    click_skipped: Option<String>,
}

fn move_visible_to(h: isize, target: Rect) -> Result<Rect, String> {
    // Preserve the invisible-border delta: outer = visible + (outer - ext).
    let s = snapshot(h);
    let d = (
        s.outer.x - s.ext.x,
        s.outer.y - s.ext.y,
        s.outer.w - s.ext.w,
        s.outer.h - s.ext.h,
    );
    let outer = Rect {
        x: target.x + d.0,
        y: target.y + d.1,
        w: target.w + d.2,
        h: target.h + d.3,
    };
    let ok = unsafe {
        SetWindowPos(
            hwnd_of(h),
            std::ptr::null_mut(),
            outer.x,
            outer.y,
            outer.w,
            outer.h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    if ok == 0 {
        return Err(format!("SetWindowPos failed (err {})", unsafe {
            GetLastError()
        }));
    }
    thread::sleep(Duration::from_millis(120));
    Ok(outer)
}

fn full_monitor() -> Rect {
    let w = unsafe { GetSystemMetrics(0) };
    let h = unsafe { GetSystemMetrics(1) };
    Rect { x: 0, y: 0, w, h }
}

fn taskbar_rect() -> Option<Rect> {
    let h = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(
            wide("Shell_TrayWnd").as_ptr(),
            std::ptr::null(),
        )
    };
    if h.is_null() {
        return None;
    }
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe { GetWindowRect(h, &mut r) };
    Some(Rect::from_rect(r))
}

// ---------------------------------------------------------------------------------------------
// Command handling
// ---------------------------------------------------------------------------------------------

fn analyze_visibility(
    img: &Img,
    reference: &Img,
    watch: Option<Rect>,
    taskbar: Option<Rect>,
    cover: Option<Rect>,
) -> serde_json::Value {
    let Some(w) = watch else {
        return serde_json::json!({
            "watch_rect": null, "pixels": 0, "taskbar_covered": 0,
            "changed_vs_backdrop": 0, "magenta_pixels": 0, "visible_pixels": 0
        });
    };
    let mon = full_monitor();
    let inter = w.intersect(mon);
    let Some(ir) = inter else {
        return serde_json::json!({
            "watch_rect": w.to_json(), "pixels": 0, "taskbar_covered": 0,
            "changed_vs_backdrop": 0, "magenta_pixels": 0, "visible_pixels": 0
        });
    };
    let mut pixels = 0i64;
    let mut taskbar_cov = 0i64;
    let mut changed = 0i64;
    let mut shadow = 0i64;
    let mut magenta = 0i64;
    for y in ir.y..ir.bottom() {
        for x in ir.x..ir.right() {
            pixels += 1;
            if let Some(tb) = taskbar
                && tb.contains(x, y)
            {
                taskbar_cov += 1;
                continue;
            }
            let got = img.pixel(x, y).unwrap_or((0, 0, 0));
            let expected = if let Some(c) = cover
                && c.contains(x, y)
            {
                (0u8, 0u8, 255u8)
            } else {
                reference.pixel(x, y).unwrap_or((0, 0, 0))
            };
            let diff = (got.0 as i32 - expected.0 as i32)
                .abs()
                .max((got.1 as i32 - expected.1 as i32).abs())
                .max((got.2 as i32 - expected.2 as i32).abs());
            if diff > 16 {
                // A DWM drop shadow over the green sentinel darkens it (R=B, G dominant). It is not a
                // pixel of the window content; count it separately.
                let backdrop_green = expected.0 < 80 && expected.1 > 180 && expected.2 < 80;
                let got_green_dominant =
                    got.1 as i32 > got.0 as i32 + 25 && got.1 as i32 > got.2 as i32 + 25;
                if backdrop_green && got_green_dominant {
                    shadow += 1;
                } else {
                    changed += 1;
                    if got.0 > 200 && got.1 < 80 && got.2 > 200 {
                        magenta += 1;
                    }
                }
            }
        }
    }
    serde_json::json!({
        "watch_rect": w.to_json(),
        "intersect": ir.to_json(),
        "pixels": pixels,
        "taskbar_covered": taskbar_cov,
        "changed_vs_backdrop": changed + shadow,
        "shadow_only_pixels": shadow,
        "magenta_pixels": magenta,
        "visible_pixels": changed,
    })
}

fn apply_method(
    m: Method,
    browser: &Browser,
    ui: &UiHandles,
    initial_vis: Rect,
    mon: Rect,
) -> Result<Applied, String> {
    let h = browser.hwnd;
    let mut applied = Applied {
        watch: Some(initial_vis),
        cover_rect: None,
        foreign_writes: vec![],
        parked_info: serde_json::json!({}),
        notes: vec![],
        click_point: Some(initial_vis.center()),
        click_skipped: None,
    };
    match m {
        Method::A | Method::A2 | Method::A3 | Method::B | Method::B4 | Method::H => {
            let work_bottom = taskbar_rect()
                .filter(|t| t.bottom() == mon.bottom() && t.y > mon.y)
                .map(|t| t.y)
                .unwrap_or(mon.bottom());
            let (target, top_edge) = match m {
                Method::A | Method::H => (
                    Rect {
                        x: mon.x,
                        y: mon.y + mon.h - 1,
                        w: initial_vis.w,
                        h: initial_vis.h,
                    },
                    false,
                ),
                Method::A2 | Method::B => (
                    Rect {
                        x: mon.x,
                        y: mon.y + 1 - initial_vis.h,
                        w: initial_vis.w,
                        h: initial_vis.h,
                    },
                    true,
                ),
                Method::A3 => (
                    Rect {
                        x: mon.x,
                        y: work_bottom - 1,
                        w: initial_vis.w,
                        h: initial_vis.h,
                    },
                    false,
                ),
                Method::B4 => (
                    Rect {
                        x: mon.x,
                        y: mon.y + 4 - initial_vis.h,
                        w: initial_vis.w,
                        h: initial_vis.h,
                    },
                    true,
                ),
                _ => unreachable!(),
            };
            let outer = move_visible_to(h, target)?;
            let s = snapshot(h);
            applied.watch = s.ext.intersect(mon);
            applied.foreign_writes.push("SetWindowPos".into());
            if matches!(m, Method::A | Method::A2 | Method::A3) {
                install_hiding_region(h, outer, &[mon])?;
                applied.foreign_writes.push("SetWindowRgn".into());
                let (kind, box_) = region_signature(h);
                applied.parked_info["region_after_set"] =
                    serde_json::json!({"kind": kind, "box": box_.map(|r| r.to_json())});
            }
            applied.parked_info["planned_visible_rect"] = target.to_json();
            applied.parked_info["top_edge"] = serde_json::json!(top_edge);
            if matches!(m, Method::A3) {
                let pt = (200, work_bottom - 1);
                let (root, cls, pid, _) = window_at(pt.0, pt.1);
                applied.click_point = Some(pt);
                applied.parked_info["window_at_strip"] = serde_json::json!({"x": pt.0, "y": pt.1, "class": cls, "pid": pid, "root": format!("{root:#x}")});
            } else if !top_edge {
                // Bottom strip lies inside the taskbar: never click the taskbar.
                let pt = (200, mon.y + mon.h - 1);
                let (root, cls, pid, _) = window_at(pt.0, pt.1);
                applied.click_skipped = Some(format!(
                    "bottom strip under taskbar; WindowFromPoint -> class={cls} pid={pid} root={root:#x}"
                ));
                applied.parked_info["window_at_strip"] =
                    serde_json::json!({"x": pt.0, "y": pt.1, "class": cls, "pid": pid});
            } else {
                applied.click_point = Some((200, 0));
            }
            Ok(applied)
        }
        Method::C | Method::G1 => {
            let target = Rect {
                x: mon.x + mon.w + 1022,
                y: 100,
                w: initial_vis.w,
                h: initial_vis.h,
            };
            let outer = move_visible_to(h, target)?;
            applied.watch = None;
            applied.foreign_writes.push("SetWindowPos".into());
            applied.parked_info["planned_visible_rect"] = target.to_json();
            applied.parked_info["outer_rect_requested"] = outer.to_json();
            Ok(applied)
        }
        Method::D => {
            let old = unsafe { GetWindowLongPtrW(hwnd_of(h), GWL_EXSTYLE) } as u32;
            let add =
                (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as u32;
            let new = old | add;
            unsafe { SetLastError(0) };
            let prev = unsafe { SetWindowLongPtrW(hwnd_of(h), GWL_EXSTYLE, new as isize) } as u32;
            let set_err = unsafe { GetLastError() };
            let sp = unsafe {
                SetWindowPos(
                    hwnd_of(h),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )
            };
            let lwa = unsafe { SetLayeredWindowAttributes(hwnd_of(h), 0, 0, LWA_ALPHA) };
            applied
                .foreign_writes
                .push("SetWindowLongPtrW(GWL_EXSTYLE)".into());
            applied
                .foreign_writes
                .push("SetLayeredWindowAttributes(LWA_ALPHA=0)".into());
            applied.parked_info["exstyle_old"] = serde_json::json!(format!("0x{old:08X}"));
            applied.parked_info["exstyle_new"] = serde_json::json!(format!("0x{new:08X}"));
            applied.parked_info["set_window_long_prev"] =
                serde_json::json!(format!("0x{prev:08X}"));
            applied.parked_info["set_window_long_getlasterror"] = serde_json::json!(set_err);
            applied.parked_info["set_window_pos_ok"] = serde_json::json!(sp != 0);
            applied.parked_info["set_layered_ok"] = serde_json::json!(lwa != 0);
            applied.parked_info["set_layered_err"] = serde_json::json!(unsafe { GetLastError() });
            applied.watch = Some(initial_vis);
            Ok(applied)
        }
        Method::E | Method::E2 => {
            let private = matches!(m, Method::E2);
            let vdm = Vdm::new()?;
            let orig_guid = vdm
                .desktop_id(h)
                .map_err(|hr| format!("GetWindowDesktopId original hr=0x{:08X}", hr as u32))?;
            let before_id = orig_guid.to_string_braced();
            let count_before = winvd::get_desktop_count().ok();
            let current =
                winvd::get_current_desktop().map_err(|e| format!("get_current_desktop: {e:?}"))?;
            let created = winvd::create_desktop().map_err(|e| format!("create_desktop: {e:?}"))?;
            let new_guid_win = created
                .get_id()
                .map_err(|e| format!("created.get_id: {e:?}"))?;
            let new_guid = guid58_to_ours(new_guid_win);
            let (hr, move_desc) = if private {
                let h58 = windows58::Win32::Foundation::HWND(h as _);
                match winvd::move_window_to_desktop(created, &h58) {
                    Ok(()) => (
                        0i32,
                        "winvd::move_window_to_desktop (IApplicationView private)".to_string(),
                    ),
                    Err(e) => (
                        -1i32,
                        format!("winvd::move_window_to_desktop failed: {e:?}"),
                    ),
                }
            } else {
                let hr = vdm.move_to_desktop(h, &new_guid);
                (
                    hr,
                    "IVirtualDesktopManager::MoveWindowToDesktop (public)".to_string(),
                )
            };
            let moved = if private { hr == 0 } else { hr >= 0 };
            let id_now = vdm.desktop_id(h).ok().map(|g| g.to_string_braced());
            applied.foreign_writes.push(move_desc.clone());
            applied.parked_info["move_api"] = serde_json::json!(move_desc);
            applied.parked_info["desktop_id_original"] = serde_json::json!(before_id);
            applied.parked_info["desktop_id_created"] =
                serde_json::json!(new_guid.to_string_braced());
            applied.parked_info["move_hr"] = serde_json::json!(format!("0x{:08X}", hr as u32));
            applied.parked_info["desktop_id_after_move"] = serde_json::json!(id_now);
            applied.parked_info["desktop_count_before"] = serde_json::json!(count_before);
            applied.parked_info["desktop_count_after_create"] =
                serde_json::json!(winvd::get_desktop_count().ok());
            VD_SLOT.lock().unwrap().replace(VdRuntime {
                vdm,
                hwnd: h,
                orig_guid,
                original_desktop: current,
                created: Some(created),
                private,
                moved,
            });
            applied.watch = Some(initial_vis);
            if !moved {
                applied.notes.push(format!(
                    "move to new virtual desktop rejected ({move_desc})"
                ));
            }
            Ok(applied)
        }
        Method::F | Method::F2 | Method::F3 | Method::F4 => {
            // Cover the whole outer window rect (Chromium judges occlusion on the window bounds, and
            // the invisible-border margins are part of the outer rect), plus a margin.
            let mode = match m {
                Method::F => 0u8,
                Method::F2 => 1u8,
                Method::F3 => 2u8,
                _ => 3u8,
            };
            let s = snapshot(h);
            let cover = Rect {
                x: s.outer.x - 8,
                y: s.outer.y - 8,
                w: s.outer.w + 16,
                h: s.outer.h + 16,
            };
            let _ch = ui.create_cover(cover, mode)?;
            applied.cover_rect = Some(cover);
            applied.watch = Some(initial_vis);
            applied.parked_info["cover_rect"] = cover.to_json();
            applied.parked_info["cover_state"] = snapshot_to_json(&snapshot(_ch));
            applied.parked_info["browser_outer_rect"] = s.outer.to_json();
            applied.click_point = Some(initial_vis.center());
            Ok(applied)
        }
        Method::G2 | Method::G0 => {
            let ok = unsafe { ShowWindow(hwnd_of(h), SW_SHOWMINNOACTIVE) };
            applied
                .foreign_writes
                .push("ShowWindow(SW_SHOWMINNOACTIVE)".into());
            applied.parked_info["show_window_prev"] = serde_json::json!(ok != 0);
            applied.watch = Some(initial_vis);
            Ok(applied)
        }
        Method::I => {
            // Control: cloak our own control window first to prove the API path works.
            let mut own = 1i32;
            let own_hr = unsafe {
                DwmSetWindowAttribute(
                    hwnd_of(ui.control),
                    DWMWA_CLOAK as u32,
                    &own as *const i32 as *const c_void,
                    4,
                )
            };
            let mut own_cloaked = 0u32;
            let own_get = unsafe {
                DwmGetWindowAttribute(
                    hwnd_of(ui.control),
                    DWMWA_CLOAKED as u32,
                    &mut own_cloaked as *mut u32 as *mut c_void,
                    4,
                )
            };
            own = 0;
            let own_restore = unsafe {
                DwmSetWindowAttribute(
                    hwnd_of(ui.control),
                    DWMWA_CLOAK as u32,
                    &own as *const i32 as *const c_void,
                    4,
                )
            };
            let v = 1i32;
            let hr = unsafe {
                DwmSetWindowAttribute(
                    hwnd_of(h),
                    DWMWA_CLOAK as u32,
                    &v as *const i32 as *const c_void,
                    4,
                )
            };
            let s = snapshot(h);
            applied
                .foreign_writes
                .push("DwmSetWindowAttribute(DWMWA_CLOAK)".into());
            applied.parked_info["own_control_set_hr"] =
                serde_json::json!(format!("0x{:08X}", own_hr as u32));
            applied.parked_info["own_control_get_hr"] =
                serde_json::json!(format!("0x{:08X}", own_get as u32));
            applied.parked_info["own_control_cloaked"] = serde_json::json!(own_cloaked);
            applied.parked_info["own_control_restore_hr"] =
                serde_json::json!(format!("0x{:08X}", own_restore as u32));
            applied.parked_info["foreign_set_hr"] =
                serde_json::json!(format!("0x{:08X}", hr as u32));
            applied.parked_info["cloaked_after_set"] = serde_json::json!(s.cloaked);
            applied.watch = Some(initial_vis);
            if hr < 0 {
                applied.notes.push(format!(
                    "foreign DWMWA_CLOAK rejected hr=0x{:08X}",
                    hr as u32
                ));
            }
            Ok(applied)
        }
        Method::J => {
            let ok = unsafe { ShowWindow(hwnd_of(h), SW_HIDE) };
            applied.foreign_writes.push("ShowWindow(SW_HIDE)".into());
            applied.parked_info["show_window_prev"] = serde_json::json!(ok != 0);
            applied.watch = Some(initial_vis);
            Ok(applied)
        }
    }
}

// Virtual desktop runtime state for restore
struct VdRuntime {
    vdm: Vdm,
    hwnd: isize,
    orig_guid: Guid,
    original_desktop: winvd::Desktop,
    created: Option<winvd::Desktop>,
    private: bool,
    moved: bool,
}
static VD_SLOT: Mutex<Option<VdRuntime>> = Mutex::new(None);

fn restore_method(
    m: Method,
    browser: &Browser,
    ui: &UiHandles,
    initial_vis: Rect,
    pre: &Snapshot,
) -> Result<serde_json::Value, String> {
    let h = browser.hwnd;
    let mut info = serde_json::json!({});
    match m {
        Method::A
        | Method::A2
        | Method::A3
        | Method::H
        | Method::B
        | Method::B4
        | Method::C
        | Method::G1 => {
            if matches!(m, Method::A | Method::A2 | Method::A3) {
                clear_region(h)?;
            }
            move_visible_to(h, initial_vis)?;
        }
        Method::D => {
            unsafe { SetLastError(0) };
            let prev =
                unsafe { SetWindowLongPtrW(hwnd_of(h), GWL_EXSTYLE, pre.exstyle as isize) } as u32;
            let err = unsafe { GetLastError() };
            let sp = unsafe {
                SetWindowPos(
                    hwnd_of(h),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )
            };
            info["restore_set_window_long_prev"] = serde_json::json!(format!("0x{prev:08X}"));
            info["restore_set_window_long_err"] = serde_json::json!(err);
            info["restore_set_window_pos_ok"] = serde_json::json!(sp != 0);
        }
        Method::E | Method::E2 => {
            if let Some(mut rt) = VD_SLOT.lock().unwrap().take() {
                let mut move_back: i32 = -1;
                if rt.moved {
                    if rt.private {
                        let h58 = windows58::Win32::Foundation::HWND(rt.hwnd as _);
                        move_back = match winvd::move_window_to_desktop(rt.original_desktop, &h58) {
                            Ok(()) => 0,
                            Err(_) => -1,
                        };
                    } else {
                        move_back = rt.vdm.move_to_desktop(rt.hwnd, &rt.orig_guid);
                    }
                }
                let id_after = rt
                    .vdm
                    .desktop_id(rt.hwnd)
                    .ok()
                    .map(|g| g.to_string_braced());
                let remove_res = if let Some(d) = rt.created.take() {
                    let fb = winvd::get_current_desktop().unwrap_or(rt.original_desktop);
                    winvd::remove_desktop(d, fb).map_err(|e| format!("{e:?}"))
                } else {
                    Ok(())
                };
                thread::sleep(Duration::from_millis(400));
                let count_after = winvd::get_desktop_count().ok();
                info["vd_restore"] = serde_json::json!({
                    "move_back_hr": format!("0x{:08X}", move_back as u32),
                    "desktop_id_after": id_after,
                    "remove_desktop": format!("{:?}", remove_res),
                    "desktop_count_after": count_after,
                });
            }
        }
        Method::F | Method::F2 | Method::F3 | Method::F4 => {
            ui.destroy_cover();
        }
        Method::G2 | Method::G0 => {
            unsafe { ShowWindow(hwnd_of(h), SW_RESTORE) };
            thread::sleep(Duration::from_millis(300));
            move_visible_to(h, initial_vis)?;
        }
        Method::I => {
            let v = 0i32;
            let hr = unsafe {
                DwmSetWindowAttribute(
                    hwnd_of(h),
                    DWMWA_CLOAK as u32,
                    &v as *const i32 as *const c_void,
                    4,
                )
            };
            info["cloak_restore_hr"] = serde_json::json!(format!("0x{:08X}", hr as u32));
        }
        Method::J => {
            unsafe { ShowWindow(hwnd_of(h), SW_SHOWNOACTIVATE) };
            thread::sleep(Duration::from_millis(200));
            move_visible_to(h, initial_vis)?;
        }
    }
    Ok(info)
}

fn run_one(args: &RunArgs) -> Result<serde_json::Value, String> {
    let method =
        Method::parse(&args.method).ok_or_else(|| format!("unknown method {}", args.method))?;
    let browser_name = args.browser.as_str();
    if browser_name != "chrome" && browser_name != "edge" && browser_name != "firefox" {
        return Err(format!("unknown browser {}", args.browser));
    }
    if method.uses_flags() && browser_name == "firefox" {
        return Err("method G needs Chromium flags; not applicable to Firefox".into());
    }
    let exe_name = match browser_name {
        "chrome" => "chrome.exe",
        "edge" => "msedge.exe",
        _ => "firefox.exe",
    };
    // Preflight: no visible window of the target browser may exist, and no planor.exe may run.
    let visible_others = visible_windows_of_exe(exe_name);
    if !visible_others.is_empty() {
        return Err(format!(
            "preflight: {exe_name} already has visible window(s): {:?}; refusing to run",
            visible_others
        ));
    }
    let planors = planor_pids();
    if !planors.is_empty() {
        return Err(format!(
            "preflight: planor.exe is running (pids {planors:?}); stop it before running the probe"
        ));
    }
    let monitors = vec![full_monitor()];
    let mon = monitors[0];
    let taskbar = taskbar_rect();

    // Helper windows + reference screenshot (before the browser exists).
    let ui = UiHandles::start()?;
    if !take_foreground(ui.control) {
        return Err("could not focus helper control window".into());
    }
    ui.raise_helpers();
    // Baseline taskbar / Alt+Tab contents before the probe browser exists.
    let shell_before = uia_shell_check(None);
    thread::sleep(Duration::from_millis(200));
    if fg() != ui.control {
        let _ = take_foreground(ui.control);
        thread::sleep(Duration::from_millis(150));
    }
    ui.raise_helpers();
    let reference = capture_screen()?;
    let _ = fs::create_dir_all(&args.out_dir);
    let shot_prefix = format!("{}-{}-r{}", method.name(), browser_name, args.repeat);

    let extra_flags: &[&str] = if method.uses_flags() {
        &[
            "--disable-backgrounding-occluded-windows",
            "--disable-features=CalculateNativeWinOcclusion",
        ]
    } else {
        &[]
    };
    let tag = format!("{}-{}-r{}", method.name(), browser_name, args.repeat);
    let browser = Browser::launch(browser_name, extra_flags, &tag)?;

    // Wait for the page to animate and the video callback to tick.
    let until = Instant::now() + Duration::from_secs(10);
    let mut video_ticked = false;
    while Instant::now() < until {
        if let Some((p, v, _)) = browser.frames() {
            if p > 5 && v > 0 {
                video_ticked = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    if !video_ticked {
        // Keep going even if the video callback never ticks (e.g. browser without rVFC); record it.
        thread::sleep(Duration::from_millis(500));
    }

    // Place the browser at a fixed on-monitor visible rect.
    let initial_vis = Rect {
        x: 100,
        y: 100,
        w: 900,
        h: 700,
    };
    move_visible_to(browser.hwnd, initial_vis)?;
    thread::sleep(Duration::from_millis(300));
    let actual_initial = snapshot(browser.hwnd).ext;
    if !parse_probe_title(&title_of(browser.hwnd)).is_some() {
        return Err("probe title vanished after initial placement".into());
    }
    // On-screen baseline with the browser foregrounded.
    take_foreground(browser.hwnd);
    thread::sleep(Duration::from_millis(300));
    let baseline = browser.sample_ms(2000);
    let baseline_shot = capture_screen()?;
    let baseline_magenta = count_magenta(
        &baseline_shot,
        actual_initial.intersect(mon).unwrap_or(actual_initial),
    );
    if args.keep_baseline_shot {
        let _ = baseline_shot.save_png(&args.out_dir.join(format!("{shot_prefix}-baseline.png")));
    }

    // Parked state must be measured with the browser not foreground: focus our control window.
    if !take_foreground(ui.control) {
        return Err("could not focus helper control window before parking".into());
    }
    thread::sleep(Duration::from_millis(400));
    let pre = snapshot(browser.hwnd);

    let applied = apply_method(method, &browser, &ui, actual_initial, mon)?;
    thread::sleep(Duration::from_millis(1600));

    let parked_snap = snapshot(browser.hwnd);
    let parked_shot = capture_screen()?;
    if args.save_shots {
        let _ = parked_shot.save_png(&args.out_dir.join(format!("{shot_prefix}-parked.png")));
    }
    let visibility = analyze_visibility(
        &parked_shot,
        &reference,
        applied.watch,
        taskbar,
        applied.cover_rect,
    );

    let samples: Vec<(u64, u64, u64)> = (0..3).map(|_| browser.sample_ms(2000)).collect();
    let parked_snap_end = snapshot(browser.hwnd);
    let persisted = parked_snap_end.exstyle == parked_snap.exstyle
        && parked_snap.style == parked_snap_end.style;

    // Hit test + real click test.
    let click_point = applied.click_point;
    let mut input_info = serde_json::json!({});
    if let Some((cx, cy)) = click_point {
        let (root, cls, pid, _t) = window_at(cx, cy);
        let s0 = SENTINEL_CLICKS.load(Ordering::SeqCst);
        let c0 = COVER_CLICKS.load(Ordering::SeqCst);
        let ctrl0 = CONTROL_CLICKS.load(Ordering::SeqCst);
        let page0 = browser.frames().map(|f| f.2).unwrap_or(0);
        let fg0 = fg();
        let mut saved = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut saved) };
        click_at(cx, cy);
        unsafe { SetCursorPos(saved.x, saved.y) };
        thread::sleep(Duration::from_millis(150));
        let s1 = SENTINEL_CLICKS.load(Ordering::SeqCst);
        let c1 = COVER_CLICKS.load(Ordering::SeqCst);
        let ctrl1 = CONTROL_CLICKS.load(Ordering::SeqCst);
        let page1 = browser.frames().map(|f| f.2).unwrap_or(page0);
        let fg1 = fg();
        let root_class_probe = cls.starts_with("ParkProbe");
        // Browser took input when the page saw the click or the browser became foreground. A click
        // landing on the sentinel / cover / control window is pass-through (not browser input).
        let took = page1 > page0 || fg1 == browser.hwnd;
        input_info = serde_json::json!({
            "click_point": [cx, cy],
            "window_at_point": {"root": format!("{root:#x}"), "class": cls, "pid": pid},
            "window_at_point_is_probe": root_class_probe,
            "sentinel_click_delta": s1 - s0,
            "cover_click_delta": c1 - c0,
            "control_click_delta": ctrl1 - ctrl0,
            "page_click_delta": page1.saturating_sub(page0),
            "foreground_before": format!("{fg0:#x}"),
            "foreground_after": format!("{fg1:#x}"),
            "foreground_before_is_control": fg0 == ui.control,
            "foreground_after_is_browser": fg1 == browser.hwnd,
            "browser_took_input": took,
        });
        if fg1 == browser.hwnd {
            let _ = take_foreground(ui.control);
            thread::sleep(Duration::from_millis(150));
        }
    }
    if let Some(reason) = &applied.click_skipped {
        input_info["click_note"] = serde_json::json!(reason);
    }

    // Taskbar / Alt+Tab presence. Done after the click test and before restore: the Alt+Tab probe may
    // activate the window (raising it, or restoring a minimized one), which must not disturb the parked
    // frame samples or the click test.
    let fg_before_uia = fg();
    let alttab_shot = (args.save_shots && args.repeat == 1)
        .then(|| args.out_dir.join(format!("{shot_prefix}-alttab.png")));
    let mut shell = uia_shell_check(alttab_shot.as_deref());
    let fg_after_uia = fg();
    if fg_after_uia != fg_before_uia {
        let _ = take_foreground(ui.control);
        thread::sleep(Duration::from_millis(150));
    }
    let names = |v: &serde_json::Value, key: &str| -> Vec<String> {
        v[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let tb_before = names(&shell_before, "taskbar");
    let tb_now = names(&shell, "taskbar");
    let at_before = names(&shell_before, "alttab");
    let at_now = names(&shell, "alttab");
    let new_tb: Vec<String> = tb_now
        .iter()
        .filter(|n| !tb_before.contains(n))
        .cloned()
        .collect();
    let new_at: Vec<String> = at_now
        .iter()
        .filter(|n| !at_before.contains(n))
        .cloned()
        .collect();
    let token_matches = |n: &str| -> bool {
        let l = n.to_ascii_lowercase();
        is_probe_title(n)
            || match browser_name {
                "chrome" => l.contains("google chrome"),
                "edge" => l.contains("microsoft edge") || l.contains("edge"),
                _ => l.contains("firefox"),
            }
    };
    let taskbar_has_browser = new_tb.iter().any(|n| token_matches(n));
    // Alt+Tab presence: magenta pixels in the modern thumbnail switcher. For a parked-visible browser the
    // magenta may also be its own on-screen pixels; compare with the parked screenshot's magenta count.
    let alttab_magenta = shell["alttab_magenta_px"].as_i64().unwrap_or(-1);
    let parked_magenta = visibility["magenta_pixels"].as_i64().unwrap_or(0);
    let alttab_has_browser = at_now.iter().any(|n| is_probe_title(n))
        || new_at.iter().any(|n| token_matches(n))
        || (alttab_magenta > parked_magenta + 2000)
        || (parked_magenta > 2000 && alttab_magenta >= parked_magenta / 2);
    if let Some(obj) = shell.as_object_mut() {
        obj.insert("taskbar_before".into(), serde_json::json!(tb_before));
        obj.insert("taskbar_new".into(), serde_json::json!(new_tb));
        obj.insert("alttab_before".into(), serde_json::json!(at_before));
        obj.insert("alttab_new".into(), serde_json::json!(new_at));
        obj.insert(
            "taskbar_has_browser".into(),
            serde_json::json!(taskbar_has_browser),
        );
        obj.insert(
            "alttab_has_browser".into(),
            serde_json::json!(alttab_has_browser),
        );
        obj.insert(
            "alttab_magenta_px".into(),
            serde_json::json!(alttab_magenta),
        );
        obj.insert(
            "parked_magenta_px".into(),
            serde_json::json!(parked_magenta),
        );
    }
    let shell_fg_unchanged = fg_before_uia == fg_after_uia;

    // Restore and verify exact restore + frames after return.
    let restore_info = restore_method(method, &browser, &ui, actual_initial, &pre)?;
    thread::sleep(Duration::from_millis(1000));
    let post = snapshot(browser.hwnd);
    let post_diffs = snapshot_diffs(&pre, &post);
    let restore_shot = capture_screen()?;
    let post_visible_magenta = count_magenta(
        &restore_shot,
        actual_initial.intersect(mon).unwrap_or(actual_initial),
    );
    if args.save_shots && args.repeat == 1 {
        let _ = restore_shot.save_png(&args.out_dir.join(format!("{shot_prefix}-restored.png")));
    }
    take_foreground(browser.hwnd);
    thread::sleep(Duration::from_millis(300));
    let post_frames = browser.sample_ms(2000);

    // Summary numbers.
    let min_median = |idx: usize| -> (u64, u64) {
        let mut vals: Vec<u64> = samples
            .iter()
            .map(|s| match idx {
                0 => s.0,
                1 => s.1,
                _ => s.2,
            })
            .collect();
        vals.sort_unstable();
        (vals[0], vals[vals.len() / 2])
    };
    let (min_p, med_p) = min_median(0);
    let (min_v, med_v) = min_median(1);

    let result = serde_json::json!({
        "ok": true,
        "browser": browser_name,
        "method": method.name(),
        "repeat": args.repeat,
        "timestamp": format!("{:?}", std::time::SystemTime::now()),
        "os_version": os_version_string(),
        "dpi": pre.dpi,
        "scale_pct": pre.dpi * 100 / 96,
        "screen": {"monitor": mon.to_json(), "taskbar": taskbar.map(|r| r.to_json())},
        "launch_args": browser.launch_args,
        "initial_rect": actual_initial.to_json(),
        "initial_rect_matches_request": actual_initial == initial_vis,
        "video_ticked": video_ticked,
        "baseline": {"p": baseline.0, "v": baseline.1, "c": baseline.2, "magenta_px": baseline_magenta},
        "parked": {
            "samples": samples.iter().map(|s| serde_json::json!({"p": s.0, "v": s.1, "c": s.2})).collect::<Vec<_>>(),
            "min_p": min_p, "median_p": med_p,
            "min_v": min_v, "median_v": med_v,
            "desktop_id_after_park": parked_snap.desktop_id,
            "venue_visible": parked_snap.visible,
            "venue_iconic": parked_snap.iconic,
            "venue_cloaked": parked_snap.cloaked,
            "venue_exstyle": format!("0x{:08X}", parked_snap.exstyle),
            "venue_rect": parked_snap.outer.to_json(),
            "venue_ext": parked_snap.ext.to_json(),
            "style_exstyle_persisted_over_6s": persisted,
            "end_exstyle": format!("0x{:08X}", parked_snap_end.exstyle),
            "end_rect": parked_snap_end.outer.to_json(),
        },
        "visibility": visibility,
        "input": input_info,
        "shell": shell,
        "shell_foreground_unchanged": shell_fg_unchanged,
        "control_hwnd": format!("{:#x}", ui.control),
        "applied": {
            "foreign_writes": applied.foreign_writes,
            "info": applied.parked_info,
            "notes": applied.notes,
            "cover_rect": applied.cover_rect.map(|r| r.to_json()),
            "watch_rect": applied.watch.map(|r| r.to_json()),
        },
        "restore": {
            "exact": post_diffs.is_empty(),
            "diffs": post_diffs,
            "post_visible_magenta_px": post_visible_magenta,
            "post_frames": {"p": post_frames.0, "v": post_frames.1, "c": post_frames.2},
            "pre": snapshot_to_json(&pre),
            "post": snapshot_to_json(&post),
            "info": restore_info,
        },
        "error": null,
    });
    // Browser cleanup happens in Drop; cover cleanup too (in case restore failed).
    Ok(result)
}

fn count_magenta(img: &Img, r: Rect) -> i64 {
    let mon = full_monitor();
    let Some(ir) = r.intersect(mon) else { return 0 };
    let mut n = 0i64;
    for y in ir.y..ir.bottom() {
        for x in ir.x..ir.right() {
            if let Some((rr, gg, bb)) = img.pixel(x, y)
                && rr > 200
                && gg < 80
                && bb > 200
            {
                n += 1;
            }
        }
    }
    n
}

fn os_version_string() -> String {
    unsafe {
        let mut info: OsVersionInfoW = std::mem::zeroed();
        info.dw_os_version_info_size = std::mem::size_of::<OsVersionInfoW>() as u32;
        if RtlGetVersion(&mut info) == 0 {
            return format!(
                "Windows {}.{}.{}",
                info.dw_major_version, info.dw_minor_version, info.dw_build_number
            );
        }
    }
    "Windows (unknown)".into()
}

struct RunArgs {
    browser: String,
    method: String,
    repeat: u32,
    out_dir: PathBuf,
    save_shots: bool,
    keep_baseline_shot: bool,
}

fn parse_args() -> Result<RunArgs, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        return Err("usage: parking-probe --browser chrome|edge|firefox --method A|A2|A3|B|B4|C|D|E|E2|F|F2|F3|F4|G0|G1|G2|H|I|J --repeat N [--out DIR] [--no-shots]".into());
    }
    let get = |name: &str| -> Result<String, String> {
        argv.iter()
            .position(|a| a == name)
            .and_then(|p| argv.get(p + 1).cloned())
            .ok_or_else(|| format!("missing {name}"))
    };
    let browser = get("--browser")?;
    let method = get("--method")?;
    let repeat = get("--repeat")?
        .parse::<u32>()
        .map_err(|e| format!("--repeat: {e}"))?;
    let out_dir = argv
        .iter()
        .position(|a| a == "--out")
        .and_then(|p| argv.get(p + 1).cloned())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("planor-exp").join("shots"));
    Ok(RunArgs {
        browser,
        method,
        repeat,
        out_dir,
        save_shots: !argv.iter().any(|a| a == "--no-shots"),
        keep_baseline_shot: argv.iter().any(|a| a == "--baseline-shot"),
    })
}

fn vd_check() -> serde_json::Value {
    let vdm = match Vdm::new() {
        Ok(v) => v,
        Err(e) => return serde_json::json!({"error": e}),
    };
    let count_before = winvd::get_desktop_count().ok();
    let current = match winvd::get_current_desktop() {
        Ok(c) => c,
        Err(e) => {
            return serde_json::json!({"error": format!("get_current_desktop {e:?}"), "count_before": count_before});
        }
    };
    let cur_id = current
        .get_id()
        .ok()
        .map(guid58_to_ours)
        .map(|g| g.to_string_braced());
    let created = match winvd::create_desktop() {
        Ok(c) => c,
        Err(e) => {
            return serde_json::json!({"error": format!("create_desktop {e:?}"), "count_before": count_before});
        }
    };
    let new_id = created
        .get_id()
        .ok()
        .map(guid58_to_ours)
        .map(|g| g.to_string_braced());
    let count_after_create = winvd::get_desktop_count().ok();
    let remove = winvd::remove_desktop(created, current);
    let count_after_remove = winvd::get_desktop_count().ok();
    let fg = fg();
    let fg_id = if fg != 0 {
        vdm.desktop_id(fg).ok().map(|g| g.to_string_braced())
    } else {
        None
    };
    serde_json::json!({
        "count_before": count_before,
        "current_id": cur_id,
        "foreground_id": fg_id,
        "created_id": new_id,
        "count_after_create": count_after_create,
        "remove_result": format!("{remove:?}"),
        "count_after_remove": count_after_remove,
    })
}

fn main() {
    aware();
    com_init();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.get(0).map(String::as_str) == Some("vdcheck") {
        let v = vd_check();
        println!("{}", v);
        return;
    }
    if argv.get(0).map(String::as_str) == Some("uia") {
        println!("{}", uia_shell_check(None));
        return;
    }
    if argv.get(0).map(String::as_str) == Some("look") {
        // Quick diagnostic: screenshot to a path and print top windows (no browser launch).
        if let Some(path) = argv.get(1) {
            match capture_screen() {
                Ok(img) => match img.save_png(Path::new(path)) {
                    Ok(()) => println!(
                        "{}",
                        serde_json::json!({"saved": path, "size": [img.w, img.h], "monitor": full_monitor().to_json(), "taskbar": taskbar_rect().map(|r| r.to_json()), "planor_pids": planor_pids()})
                    ),
                    Err(e) => println!("{}", serde_json::json!({"error": e})),
                },
                Err(e) => println!("{}", serde_json::json!({"error": e})),
            }
            return;
        }
    }
    if argv.get(0).map(String::as_str) == Some("--help") || argv.is_empty() {
        println!(
            "usage: parking-probe --browser <chrome|edge|firefox> --method <A|A2|B|C|D|E|F|G1|G2|G0|H|I|J> --repeat <N> [--out DIR]"
        );
        println!("       parking-probe vdcheck");
        println!("       parking-probe look <path.png>");
        return;
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    match run_one(&args) {
        Ok(v) => {
            println!("{}", v);
        }
        Err(e) => {
            // Best-effort restore for virtual-desktop state left in the global slot.
            if let Some(mut rt) = VD_SLOT.lock().unwrap().take() {
                if rt.moved {
                    if rt.private {
                        let h58 = windows58::Win32::Foundation::HWND(rt.hwnd as _);
                        let _ = winvd::move_window_to_desktop(rt.original_desktop, &h58);
                    } else {
                        let _ = rt.vdm.move_to_desktop(rt.hwnd, &rt.orig_guid);
                    }
                }
                if let Some(d) = rt.created.take() {
                    let fb = winvd::get_current_desktop().unwrap_or(rt.original_desktop);
                    let _ = winvd::remove_desktop(d, fb);
                }
            }
            println!(
                "{}",
                serde_json::json!({"ok": false, "browser": args.browser, "method": args.method, "repeat": args.repeat, "error": e})
            );
            std::process::exit(1);
        }
    }
}
