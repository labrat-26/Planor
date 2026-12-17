use super::*;
use crossbeam_channel::Sender;
use planor::Rect;
use std::sync::OnceLock;
use windows_sys::Win32::{
    Graphics::{Dwm::*, Gdi::*},
    System::{Console::*, LibraryLoader::*, RemoteDesktop::*},
    UI::{Accessibility::*, Input::*, WindowsAndMessaging::*},
};
impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Event::Rejected(..) => "rejected",
            Event::Peek(_) => "peek",
            Event::Frame(_) => "frame",
            Event::Window(..) => "window",
            Event::Key(_) => "key",
            Event::Contacts(_) => "contacts",
            Event::Wheel { .. } => "wheel",
            Event::Maximize(_) => "maximize",
            Event::MiddleClicks(_) => "middle_clicks",
            Event::Button { .. } => "button",
            Event::Suspend(_) => "suspend",
            Event::Topology => "topology",
            Event::Stop => "stop",
        }
    }
}
pub enum Event {
    Rejected(u64, Vec<(isize, Rect)>),
    Peek(isize),
    Frame(diag::Frame),
    Window(u32, isize),
    Key(String),
    Contacts(Vec<(f64, f64)>),
    /// Mouse wheel turned over a taskbar (`delta` in 120ths of a notch; `tilt`: the horizontal wheel), at screen
    /// point `x`, `y`.
    Wheel {
        delta: i32,
        tilt: bool,
        shift: bool,
        x: i32,
        y: i32,
    },
    /// The user asked to maximize (or unmaximize) a managed tile through a trigger the hooks intercepted before
    /// Windows did it natively: maximize button, title-bar double-click, Win+Up. Planor animates it itself (N-039).
    Maximize(isize),
    /// The wheel button was pressed 2 (three-finger wheel mode) or 3+ times (four-finger mode) in quick succession.
    MiddleClicks(u32),
    /// A mouse button went down or up (only reported while a gesture recording runs). `button`: left, right, middle.
    Button {
        button: &'static str,
        down: bool,
        x: i32,
        y: i32,
    },
    Suspend(bool),
    Topology,
    Stop,
}
static BUS: OnceLock<Sender<Event>> = OnceLock::new();
pub fn emit(e: Event) {
    if let Some(tx) = BUS.get() {
        let _ = tx.send(e);
    }
}
/// Screen rectangles of the visible peeks (parked windows shown as DWM thumbnails) and the window each
/// one reveals. Published by the render thread, read by the low-level mouse hook.
static PEEKS: std::sync::Mutex<Vec<(Rect, isize)>> = std::sync::Mutex::new(Vec::new());
static SWALLOW_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Screen rectangles of the taskbars (monitor bounds minus work area). A mouse wheel turned over one scrolls the
/// strip of that monitor. Published by the daemon, read by the low-level mouse hook.
static TASKBARS: std::sync::Mutex<Vec<Rect>> = std::sync::Mutex::new(Vec::new());
/// Resizable borders (a strip of pixels around each outer edge) of every strip's active window: a wheel turned over
/// one resizes that border. Published by the daemon, read by the low-level mouse hook.
static EDGE_ZONES: std::sync::Mutex<Vec<Rect>> = std::sync::Mutex::new(Vec::new());
pub fn set_edge_zones(zones: Vec<Rect>) {
    if let Ok(mut z) = EDGE_ZONES.lock() {
        *z = zones
    }
}
/// Top-level windows Planor manages as tiles, published by the daemon on every layout. The low-level mouse and
/// keyboard hooks only pre-empt a user maximize (maximize button click, title-bar double-click, Win+Up) on these:
/// an unmanaged window keeps Windows' own maximize.
static MANAGED: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());
pub fn set_managed(ids: Vec<isize>) {
    if let Ok(mut m) = MANAGED.lock() {
        *m = ids
    }
}
fn managed_contains(id: isize) -> bool {
    MANAGED.try_lock().is_ok_and(|m| m.contains(&id))
}
/// While a double / triple wheel click mode is active every wheel event is the daemon's, wherever it is.
pub static WHEEL_CAPTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// While a window is being moved, the app underneath must not see wheel, right/middle button or plain typing.
pub static MOVE_CAPTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether the hooks should swallow this input: pure so it is unit-testable.
pub fn move_swallows(capturing: bool, msg: u32) -> bool {
    capturing
        && matches!(
            msg,
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_RBUTTONDOWN | WM_RBUTTONUP
        )
}
/// A plain key (no Ctrl / Alt / Shift / Win held, not a modifier or Escape) typed while a window is being moved
/// belongs to nobody: the app underneath must not receive it.
pub fn move_swallows_key(capturing: bool, vk: u32, modifier_down: bool) -> bool {
    capturing
        && !modifier_down
        && !matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5 | 0x1B)
}
static MID_LAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static MID_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SWALLOW_MID_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Longest gap between wheel clicks that still counts as "in succession".
const MID_CLICK_GAP_MS: u32 = 400;
pub fn set_taskbars(bars: Vec<Rect>) {
    if let Ok(mut b) = TASKBARS.lock() {
        *b = bars
    }
}
pub fn set_peeks(peeks: Vec<(Rect, isize)>) {
    if let Ok(mut p) = PEEKS.lock() {
        *p = peeks
    }
}
/// #67: where a mouse button was last released, with a sequence number that grows on every release. Written by the
/// low-level mouse hook from the WM_xBUTTONUP point, read by the drag code so the drop lands where the button came
/// up, not where the cursor drifted to before the next tick (up to ~32 ms later). Left and right share one slot: a
/// low-level hook's button naming under swapped buttons is not worth depending on, and the OS move loop ends on the
/// first primary release anyway.
static RELEASE: std::sync::Mutex<(u64, (i32, i32))> = std::sync::Mutex::new((0, (0, 0)));
fn record_release(p: (i32, i32)) {
    // try_lock: a low-level hook must never block; a missed sample only falls back to the tick's cursor.
    if let Ok(mut r) = RELEASE.try_lock() {
        *r = (r.0 + 1, p);
    }
}
/// Last button release as `(sequence, point)`; sequence 0 = none seen (hooks off, e.g. test mode).
pub fn last_release() -> (u64, (i32, i32)) {
    RELEASE.lock().map(|r| *r).unwrap_or((0, (0, 0)))
}
/// What the low-level mouse hook does with a left-button down on a Planor-managed tile window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManagedClick {
    /// Not a maximize trigger: the click goes to the app as usual.
    Pass,
    /// Maximize button or title-bar double-click: swallow the click and animate the maximize ourselves, before
    /// Windows maximizes the window natively (N-039).
    Maximize,
}
/// Non-client hit test code of a window's maximize button.
pub(crate) const HTMAXBUTTON: i32 = 9;
/// Non-client hit test code of a window's caption (title bar).
pub(crate) const HTCAPTION: i32 = 2;
/// Last left click on a managed window's caption: `(time ms, x, y, hwnd)` for the double-click test.
static LAST_CAPTION_CLICK: std::sync::Mutex<Option<(u32, i32, i32, isize)>> =
    std::sync::Mutex::new(None);

/// Action for a left-button down on a managed window, from the window's own non-client hit test at the point:
/// `HTMAXBUTTON` maximizes at once; a second caption click inside the system double-click time and box on the same
/// window maximizes too. The first caption click passes through so the app selects/activates the window as usual.
/// Returns the action and the caption click to remember for the next one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn managed_click_action(
    hit: i32,
    id: isize,
    x: i32,
    y: i32,
    now_ms: u32,
    last_caption: Option<(u32, i32, i32, isize)>,
    double_click_ms: u32,
    double_click_w: i32,
    double_click_h: i32,
) -> (ManagedClick, Option<(u32, i32, i32, isize)>) {
    if hit == HTMAXBUTTON {
        return (ManagedClick::Maximize, None);
    }
    if hit != HTCAPTION {
        return (ManagedClick::Pass, None);
    }
    if let Some((t, lx, ly, lid)) = last_caption
        && lid == id
        && now_ms.wrapping_sub(t) <= double_click_ms
        && (x - lx).abs() <= double_click_w / 2 + 1
        && (y - ly).abs() <= double_click_h / 2 + 1
    {
        return (ManagedClick::Maximize, None);
    }
    (ManagedClick::Pass, Some((now_ms, x, y, id)))
}

/// The Planor-managed tile window under the screen point `(x, y)`, if any.
fn managed_window_at(x: i32, y: i32) -> Option<isize> {
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        if h.is_null() {
            return None;
        }
        let root = GetAncestor(h, GA_ROOT);
        let id = if root.is_null() {
            h as isize
        } else {
            root as isize
        };
        managed_contains(id).then_some(id)
    }
}
/// The managed tile window in the foreground (the window a Win+Up shortcut applies to), if any.
fn managed_foreground() -> Option<isize> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return None;
        }
        let root = GetAncestor(fg, GA_ROOT);
        let id = if root.is_null() {
            fg as isize
        } else {
            root as isize
        };
        managed_contains(id).then_some(id)
    }
}
/// The window's own non-client hit test code for screen point `(x, y)` (`HTMAXBUTTON`, `HTCAPTION`, ...), or 0 when
/// it does not answer in time (a hung app: the click then passes through untouched).
fn nc_hit_test(id: isize, x: i32, y: i32) -> i32 {
    unsafe {
        let mut result = 0usize;
        let lparam = (((y as u32 & 0xffff) << 16) | (x as u32 & 0xffff)) as isize;
        let ok = SendMessageTimeoutW(
            id as _,
            WM_NCHITTEST,
            0,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            15,
            &mut result,
        );
        if ok == 0 { 0 } else { result as i32 }
    }
}
/// The overlay is click-through, so a click on a peek never reaches it. This hook sees every left
/// click first; one that lands on a peek is consumed and turned into a Peek event.
unsafe extern "system" fn mouse(code: i32, w: usize, l: isize) -> isize {
    let _span = crate::perf::SpanGuard::new(crate::perf::SpanKind::HookMouse);
    use std::sync::atomic::Ordering::*;
    if code >= 0 {
        if w == WM_LBUTTONUP as usize || w == WM_RBUTTONUP as usize {
            let p = unsafe { (*(l as *const MSLLHOOKSTRUCT)).pt };
            record_release((p.x, p.y));
        }
        if crate::input::RECORD_ALL.load(Relaxed) {
            let button = match w as u32 {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Some("left"),
                WM_RBUTTONDOWN | WM_RBUTTONUP => Some("right"),
                WM_MBUTTONDOWN | WM_MBUTTONUP => Some("middle"),
                _ => None,
            };
            if let Some(button) = button {
                let p = unsafe { (*(l as *const MSLLHOOKSTRUCT)).pt };
                let down = matches!(w as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN);
                emit(Event::Button {
                    button,
                    down,
                    x: p.x,
                    y: p.y,
                });
            }
        }
        if w == WM_MBUTTONDOWN as usize {
            let t = unsafe { (*(l as *const MSLLHOOKSTRUCT)).time };
            let last = MID_LAST.swap(t, AcqRel);
            let n = if t.wrapping_sub(last) <= MID_CLICK_GAP_MS {
                MID_COUNT.fetch_add(1, AcqRel) + 1
            } else {
                MID_COUNT.store(1, Release);
                1
            };
            // The first click is the app's (close a tab, autoscroll); the repeats belong to the mode.
            if n >= 2 {
                SWALLOW_MID_UP.store(true, Release);
                emit(Event::MiddleClicks(n));
                return 1;
            }
        } else if w == WM_MBUTTONUP as usize && SWALLOW_MID_UP.swap(false, AcqRel) {
            return 1;
        }
        if w == WM_LBUTTONDOWN as usize {
            let info = unsafe { &*(l as *const MSLLHOOKSTRUCT) };
            let p = info.pt;
            let hit = PEEKS.try_lock().ok().and_then(|v| {
                v.iter()
                    .find(|(r, _)| p.x >= r.x && p.y >= r.y && p.x < r.x + r.w && p.y < r.y + r.h)
                    .map(|e| e.1)
            });
            if let Some(id) = hit {
                SWALLOW_UP.store(true, Release);
                emit(Event::Peek(id));
                return 1;
            }
            // Maximize button or title-bar double-click on a managed tile: swallow the click and animate the
            // maximize ourselves, before Windows maximizes the window natively (N-039).
            if let Some(id) = managed_window_at(p.x, p.y) {
                let hit = nc_hit_test(id, p.x, p.y);
                let dbl_ms = unsafe { KeyboardAndMouse::GetDoubleClickTime() };
                let dbl_w = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) };
                let dbl_h = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) };
                if let Ok(mut last) = LAST_CAPTION_CLICK.try_lock() {
                    let (action, next) = managed_click_action(
                        hit, id, p.x, p.y, info.time, *last, dbl_ms, dbl_w, dbl_h,
                    );
                    *last = next;
                    drop(last);
                    if action == ManagedClick::Maximize {
                        SWALLOW_UP.store(true, Release);
                        emit(Event::Maximize(id));
                        return 1;
                    }
                }
            }
        } else if w == WM_LBUTTONUP as usize && SWALLOW_UP.swap(false, AcqRel) {
            return 1;
        } else if w == WM_MOUSEWHEEL as usize || w == WM_MOUSEHWHEEL as usize {
            // A wheel (vertical or tilt, mouse or precision touchpad) turned over a taskbar scrolls the strip of
            // that monitor along its axis. The taskbar itself gets nothing.
            let info = unsafe { &*(l as *const MSLLHOOKSTRUCT) };
            let delta = (info.mouseData >> 16) as u16 as i16 as i32;
            let (px, py) = (info.pt.x, info.pt.y);
            let over_taskbar = delta != 0
                && TASKBARS.try_lock().ok().is_some_and(|v| {
                    v.iter()
                        .any(|r| px >= r.x && py >= r.y && px < r.x + r.w && py < r.y + r.h)
                });
            let captured = delta != 0
                && (WHEEL_CAPTURE.load(Relaxed)
                    || EDGE_ZONES.try_lock().ok().is_some_and(|v| {
                        v.iter()
                            .any(|r| px >= r.x && py >= r.y && px < r.x + r.w && py < r.y + r.h)
                    }));
            if over_taskbar || captured {
                emit(Event::Wheel {
                    delta,
                    tilt: w == WM_MOUSEHWHEEL as usize,
                    shift: false,
                    x: px,
                    y: py,
                });
                return 1;
            }
        }
    }
    if code >= 0
        && move_swallows(
            MOVE_CAPTURE.load(std::sync::atomic::Ordering::Relaxed),
            w as u32,
        )
    {
        return 1;
    }
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}
/// LLKHF_INJECTED (0x10) or LLKHF_LOWER_IL_INJECTED (0x02): the key press was synthesised, not typed.
pub(crate) fn is_injected_key(flags: u32) -> bool {
    flags & 0x12 != 0
}
#[cfg(test)]
mod injected_key_tests {
    use super::is_injected_key;
    #[test]
    fn injected_flags_are_recognised() {
        assert!(is_injected_key(0x10));
        assert!(is_injected_key(0x02));
        assert!(!is_injected_key(0));
        assert!(!is_injected_key(0x01 | 0x20));
    }
}
/// Win+W (diagnostics builds only): open the note box instead of the Widgets panel. Runs in a low-level
/// hook, so it only spawns a thread and returns.
/// Whether the Win+W note hotkey is enabled (`diagnostics.enabled` and `diagnostics.win_w_enabled`): the keyboard
/// hook is always installed for Win+Up and move-capture, the note hotkey only when both switches are on.
static NOTE_HOTKEY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn note_hotkey_enabled(cfg: &toml::Value) -> bool {
    let d = cfg.get("diagnostics");
    let flag = |k: &str| d.and_then(|d| d.get(k)).and_then(|v| v.as_bool());
    flag("enabled") == Some(true) && flag("win_w_enabled") != Some(false)
}
unsafe extern "system" fn keyboard(code: i32, w: usize, l: isize) -> isize {
    let _span = crate::perf::SpanGuard::new(crate::perf::SpanKind::HookKeyboard);
    if code >= 0 && (w == WM_KEYDOWN as usize || w == WM_SYSKEYDOWN as usize) {
        let k = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        if is_injected_key(k.flags) {
            // #71: Planor's own synthetic Alt / 0xE8 taps (win32::activate) must never act as hotkeys.
            return unsafe { CallNextHookEx(null_mut(), code, w, l) };
        }
        if move_swallows_key(
            MOVE_CAPTURE.load(std::sync::atomic::Ordering::Relaxed),
            k.vkCode,
            unsafe {
                [0x10u32, 0x11, 0x12, 0x5B, 0x5C]
                    .iter()
                    .any(|v| KeyboardAndMouse::GetAsyncKeyState(*v as i32) < 0)
            },
        ) {
            return 1;
        }
        let win = unsafe {
            KeyboardAndMouse::GetAsyncKeyState(0x5B) < 0
                || KeyboardAndMouse::GetAsyncKeyState(0x5C) < 0
        };
        // Win+Up: maximize the managed tile in the foreground, animated by Planor instead of Windows (N-039).
        if k.vkCode == 0x26
            && win
            && let Some(id) = managed_foreground()
        {
            emit(Event::Maximize(id));
            return 1;
        }
        if k.vkCode == 0x57 && win && NOTE_HOTKEY.load(std::sync::atomic::Ordering::Relaxed) {
            diag::trace("Win+W seen by the keyboard hook");
            crate::note::open();
            // Pressing Win and releasing it with nothing in between opens the Start menu; a keystroke
            // that maps to nothing in between cancels that.
            unsafe {
                KeyboardAndMouse::keybd_event(0xE8, 0, 0, 0);
                KeyboardAndMouse::keybd_event(0xE8, 0, KeyboardAndMouse::KEYEVENTF_KEYUP, 0);
            }
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}
/// Set by the daemon once every window has been restored and the journal removed.
pub static SHUTDOWN_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "system" fn ctrl(_: u32) -> i32 {
    emit(Event::Stop);
    // For CTRL_CLOSE/LOGOFF/SHUTDOWN Windows kills the process as soon as this handler returns (or
    // after ~5s). Returning early would strand every window parked off-screen, so block until the
    // daemon has finished restoring them.
    let until = std::time::Instant::now() + std::time::Duration::from_millis(4500);
    while !SHUTDOWN_DONE.load(std::sync::atomic::Ordering::Acquire)
        && std::time::Instant::now() < until
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    1
}
extern "system" fn hook(_: HWINEVENTHOOK, e: u32, h: HWND, obj: i32, child: i32, _: u32, _: u32) {
    if obj == 0 && child == 0 && !h.is_null() {
        emit(Event::Window(e, h as isize))
    }
}
unsafe extern "system" fn proc(h: HWND, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_INPUT => {
            for pts in input::contacts(l) {
                emit(Event::Contacts(pts))
            }
        }
        WM_DISPLAYCHANGE => emit(Event::Topology),
        WM_POWERBROADCAST => match w {
            4 => emit(Event::Suspend(true)),
            7 | 18 => emit(Event::Suspend(false)),
            _ => (),
        },
        WM_WTSSESSION_CHANGE => match w {
            7 => emit(Event::Suspend(true)),
            8 => emit(Event::Suspend(false)),
            _ => (),
        },
        _ => (),
    }
    unsafe { DefWindowProcW(h, msg, w, l) }
}
pub fn events(
    tx: Sender<Event>,
    cfg: toml::Value,
    reload: crossbeam_channel::Receiver<toml::Value>,
) {
    let _ = BUS.set(tx);
    let note_hotkey = note_hotkey_enabled(&cfg);
    NOTE_HOTKEY.store(note_hotkey, std::sync::atomic::Ordering::Relaxed);
    let test_mode = crate::test_mode();
    std::thread::spawn(move || unsafe {
        crate::perf::register_thread("events");
        SetConsoleCtrlHandler(Some(ctrl), 1);
        let name = wide("Planor.Events");
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            lpszClassName: name.as_ptr(),
            hInstance: inst,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            name.as_ptr(),
            name.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if h.is_null() {
            emit(Event::Stop);
            return;
        }
        WTSRegisterSessionNotification(h, 0);
        if !test_mode {
            let raw = RAWINPUTDEVICE {
                usUsagePage: 13,
                usUsage: 5,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: h,
            };
            RegisterRawInputDevices(&raw, 1, size_of::<RAWINPUTDEVICE>() as _);
        }
        let mut keys = if test_mode {
            Vec::new()
        } else {
            input::bindings(h, &cfg)
        };
        let taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let hooks = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_UNCLOAKED, EVENT_OBJECT_UNCLOAKED),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
        ]
        .map(|(a, b)| {
            SetWinEventHook(
                a,
                b,
                null_mut(),
                Some(hook),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        });
        if test_mode {
            if note_hotkey {
                diag::trace("test mode: skipping global hotkeys and low-level input hooks");
            }
        } else {
            // The mouse hook gets a thread of its own: a low-level hook must answer within a few
            // milliseconds or all system input lags, so it must never share a thread with anything that
            // can block (touchpad parsing, window events).
            std::thread::spawn(move || {
                crate::perf::register_thread("hooks");
                let install = || {
                    let hook =
                        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), GetModuleHandleW(null()), 0);
                    // Always installed: Win+Up pre-emption and move-capture swallowing need it; the note hotkey itself is gated by NOTE_HOTKEY.
                    let keys = SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(keyboard),
                        GetModuleHandleW(null()),
                        0,
                    );
                    (hook, keys)
                };
                let (mut hook, mut keys) = install();
                diag::trace(format!(
                    "input hooks installed: mouse={} keyboard={}",
                    !hook.is_null(),
                    !keys.is_null()
                ));
                // Windows silently removes a low-level hook that ever answers too slowly (and after some session
                // changes), which is how Win+W and peek clicks would stop working with nothing logged. Put the
                // hooks back every few seconds.
                SetTimer(null_mut(), 1, 4000, None);
                let mut m = MSG::default();
                while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                    if m.message == WM_TIMER {
                        if !hook.is_null() {
                            UnhookWindowsHookEx(hook);
                        }
                        if !keys.is_null() {
                            UnhookWindowsHookEx(keys);
                        }
                        (hook, keys) = install();
                        continue;
                    }
                    TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
                if !hook.is_null() {
                    UnhookWindowsHookEx(hook);
                }
                if !keys.is_null() {
                    UnhookWindowsHookEx(keys);
                }
            });
        }
        SetTimer(h, 1, 200, None);
        let mut m = MSG::default();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if m.message == WM_HOTKEY {
                if let Some(key) = keys.get(m.wParam.wrapping_sub(1)) {
                    emit(Event::Key(key.clone()))
                }
            } else if m.message == taskbar {
                emit(Event::Topology)
            } else if m.message == WM_TIMER
                && let Ok(cfg) = reload.try_recv()
            {
                NOTE_HOTKEY.store(
                    note_hotkey_enabled(&cfg),
                    std::sync::atomic::Ordering::Relaxed,
                );
                if !test_mode {
                    for id in 1..=keys.len() {
                        KeyboardAndMouse::UnregisterHotKey(h, id as _);
                    }
                    keys = input::bindings(h, &cfg);
                }
            }
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        for hook in hooks {
            UnhookWinEvent(hook);
        }
        DestroyWindow(h);
    });
}
pub fn rect(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        w: r.right - r.left,
        h: r.bottom - r.top,
    }
}
fn raw_frame(id: isize) -> Option<Rect> {
    unsafe {
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            id as _,
            DWMWA_EXTENDED_FRAME_BOUNDS as _,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as _,
        ) >= 0
            || GetWindowRect(id as _, &mut r) != 0
        {
            Some(rect(r))
        } else {
            None
        }
    }
}
/// Offset of the visible frame inside the full window rectangle (the invisible resize borders): left, top.
pub fn insets(id: isize) -> Option<(i32, i32)> {
    // A parked window reports its logical park position from `frame`, and DWM collapses its frame bounds while the
    // window region is set: use the insets measured before it was parked.
    if let Some(d) = DELTAS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|x| x.0 == id && x.2)
    {
        // DELTAS stores `full - actual`, which is negative on the left/top invisible borders (#79).
        return Some(((-d.1.0).max(0), (-d.1.1).max(0)));
    }
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(id as _, &mut r) == 0 {
            return None;
        }
        let v = raw_frame(id)?;
        Some(((v.x - r.left).max(0), (v.y - r.top).max(0)))
    }
}
/// Full outer window size from `GetWindowRect` (including any invisible DWM resize borders).
pub fn outer_size(id: isize) -> Option<(i32, i32)> {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(id as _, &mut r) == 0 {
            return None;
        }
        Some(((r.right - r.left).max(0), (r.bottom - r.top).max(0)))
    }
}
pub fn monitors() -> Vec<(String, Rect, Rect)> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, l: isize) -> i32 {
        unsafe {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as _;
            if GetMonitorInfoW(m, &mut info.monitorInfo) != 0 {
                let mut dev = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as _,
                    ..Default::default()
                };
                EnumDisplayDevicesW(info.szDevice.as_ptr(), 0, &mut dev, 1);
                let text = |s: &[u16]| {
                    String::from_utf16_lossy(
                        &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())],
                    )
                };
                let mut key = text(&dev.DeviceID);
                if key.is_empty() {
                    key = text(&info.szDevice)
                }
                let v = &mut *(l as *mut Vec<(String, Rect, Rect)>);
                let item = (
                    key,
                    rect(info.monitorInfo.rcWork),
                    rect(info.monitorInfo.rcMonitor),
                );
                if info.monitorInfo.dwFlags & 1 != 0 {
                    v.insert(0, item)
                } else {
                    v.push(item)
                }
            }
            1
        }
    }
    let mut v: Vec<(String, Rect, Rect)> = vec![];
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(cb), &mut v as *mut _ as isize) };
    {
        // A changed monitor layout invalidates every physical park spot (a window parked on a monitor that went away
        // was moved by Windows, and a moved/resized/auto-hidden taskbar changes the work-area park edge): forget
        // the parked bookkeeping and the hiding regions so the daemon re-places them.
        let new: Vec<MonitorArea> = v
            .iter()
            .map(|m| MonitorArea {
                work: m.1,
                bounds: m.2,
            })
            .collect();
        let changed = MONITOR_CACHE
            .lock()
            .map(|c| c.as_ref().is_some_and(|(_, old)| *old != new))
            .unwrap_or(false);
        if changed {
            *TOPO_CHANGED.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::time::Instant::now());
            unpark_all();
        }
    }
    if let Ok(mut c) = MONITOR_CACHE.lock() {
        *c = Some((
            std::time::Instant::now(),
            v.iter()
                .map(|m| MonitorArea {
                    work: m.1,
                    bounds: m.2,
                })
                .collect(),
        ));
    }
    v
}
pub fn windows() -> Vec<isize> {
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe { (*(l as *mut Vec<isize>)).push(h as isize) };
        1
    }
    let mut v = vec![];
    unsafe { EnumWindows(Some(cb), &mut v as *mut _ as isize) };
    v
}
static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
fn self_elevated() -> bool {
    *SELF_ELEVATED.get_or_init(|| elevated(unsafe { GetCurrentProcess() }) == Some(true))
}
fn elevated(process: HANDLE) -> Option<bool> {
    unsafe {
        let mut t = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut t) == 0 {
            return None;
        }
        let _guard = File::from_raw_handle(t);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut n = 0;
        (GetTokenInformation(
            t,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as _,
            &mut n,
        ) != 0)
            .then_some(elevation.TokenIsElevated != 0)
    }
}
pub fn class_of(id: isize) -> String {
    let mut class = [0u16; 128];
    let n = unsafe { GetClassNameW(id as HWND, class.as_mut_ptr(), 128) }.max(0) as usize;
    String::from_utf16_lossy(&class[..n])
}
/// Lowercase executable file name of the window's process (`code.exe`); empty when it cannot be opened.
pub fn process_name(id: isize) -> String {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(id as HWND, &mut pid);
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let _process = File::from_raw_handle(handle);
        let mut path = [0u16; 1024];
        let mut len = 1024;
        if QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&path[..len as usize])
            .rsplit('\\')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}
/// The desktop background colour (`COLOR_DESKTOP`): what a solid-colour wallpaper shows wherever no window covers it.
pub fn desktop_background_rgb() -> [u8; 3] {
    let c = unsafe { GetSysColor(COLOR_DESKTOP) };
    [c as u8, (c >> 8) as u8, (c >> 16) as u8]
}
/// A window that is on screen: it exists, is visible, not minimised and not cloaked.
pub fn is_shown_window(id: isize) -> bool {
    let h = id as HWND;
    let visible = unsafe { IsWindow(h) != 0 && IsWindowVisible(h) != 0 && IsIconic(h) == 0 };
    visible && !is_cloaked(id)
}
pub fn is_cloaked(id: isize) -> bool {
    unsafe {
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(
            id as HWND,
            DWMWA_CLOAKED as _,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as _,
        ) >= 0
            && cloaked != 0
    }
}
#[cfg(test)]
static RESPONDED_IDS: OnceLock<std::sync::Mutex<std::collections::HashSet<isize>>> =
    OnceLock::new();

#[cfg(test)]
fn note_responded_call(id: isize) {
    let m = RESPONDED_IDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    m.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
}

/// Test-only: whether `responds_within` (the blocking bounded probe) was ever called for `id`.
#[cfg(test)]
pub(crate) fn responds_within_recorded(id: isize) -> bool {
    let m = RESPONDED_IDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    m.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
}

/// Whether the window's UI thread answers a WM_NULL within `timeout_ms`. A starting app can be
/// visible for hundreds of ms before its loop pumps; synchronous cross-thread calls (SetWindowRgn,
/// SetWindowPos) then block the caller. false means use the non-blocking path.
pub fn responds_within(id: isize, timeout_ms: u32) -> bool {
    #[cfg(test)]
    note_responded_call(id);
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            id as HWND,
            0,
            0,
            0,
            0x0002 | 0x0001, // SMTO_ABORTIFHUNG | SMTO_BLOCK
            timeout_ms,
            &mut result,
        ) != 0
    }
}
pub fn is_hung(id: isize) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsHungAppWindow(hwnd: HWND) -> i32;
    }
    unsafe { IsHungAppWindow(id as HWND) != 0 }
}
/// Returns `Some(true)` if the window's UI thread is responsive and currently in a move/size modal
/// loop (`GUI_INMOVESIZE`), `Some(false)` if responsive and not in move/size, or `None` if the
/// thread is hung/unresponsive or cannot be queried.
pub fn in_movesize(id: isize) -> Option<bool> {
    if is_hung(id) {
        return None;
    }
    unsafe {
        let tid = GetWindowThreadProcessId(id as HWND, null_mut());
        if tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info) == 0 {
            return None;
        }
        Some((info.flags & GUI_INMOVESIZE) != 0)
    }
}
/// Set when Planor's own floating UI (Win+W note box) opens or closes: those windows are same-process, so the
/// WinEvent hook skips their events and the daemon would otherwise keep drawing borders over the box until the
/// next 200 ms hole poll.
static HOLES_REFRESH_REQUEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub fn request_holes_refresh() {
    HOLES_REFRESH_REQUEST.store(true, std::sync::atomic::Ordering::Release);
}
pub fn take_holes_refresh_request() -> bool {
    HOLES_REFRESH_REQUEST.swap(false, std::sync::atomic::Ordering::AcqRel)
}
/// Classes of top-level system flyouts and Planor's own floating UI that the focus-border overlay
/// must never paint over when visible and uncloaked (Start menu, Search, Quick Settings, tray
/// overflow, Win+W note box, Settings, Gesture Guide).
pub fn is_overlay_occluder_class(class: &str) -> bool {
    matches!(
        class,
        "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Shell_InputSwitchTopLevelWindow"
            | "NotifyIconOverflowWindow"
            | "#32768"
            | "Planor.Note"
            | "PlanorSettings"
            | "Planor.Guide"
            | "Planor.GestureGuide"
    )
}
/// An always-on-top floating window the overlay must not paint over: a browser or player
/// Picture-in-Picture window, a PowerToys "Always On Top" app (#106). Only affects overlay holes;
/// tiling already skips every `WS_EX_TOPMOST` window (`eligible`). Excluded: the taskbars and the
/// desktop (topmost or full-screen shell surfaces that would hole whole monitors), every Planor
/// window (its own `Planor.Composition` overlay hosts are topmost and monitor-sized; its floating UI
/// is listed by class above), and click-through (`WS_EX_TRANSPARENT`) visual overlays such as game
/// or recording HUDs, which the user cannot interact with.
pub fn topmost_overlay_occluder(class: &str, ex_style: u32, fills_monitor: bool) -> bool {
    ex_style & WS_EX_TOPMOST != 0
        && ex_style & WS_EX_TRANSPARENT == 0
        // Tooltips and monitor-filling topmost windows (borderless fullscreen games, the Snipping
        // Tool full-screen frame) would hole the whole screen or flicker on hover (#102 review).
        && !fills_monitor
        && !class.eq_ignore_ascii_case("tooltips_class32")
        && !class.starts_with("Planor")
        && !matches!(class, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW")
}
/// True if `id` is an unmanaged window, system flyout, or Planor floating UI window that the
/// overlay must stay clear of when it sits above managed tiles in Z-order.
pub fn overlay_occluder(id: isize) -> bool {
    if external(id) {
        return true;
    }
    unsafe {
        let h = id as HWND;
        if h.is_null() || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED as _, (&mut cloaked as *mut u32).cast(), 4);
        if cloaked != 0 {
            return false;
        }
        let mut size = RECT::default();
        if GetWindowRect(h, &mut size) == 0
            || size.right - size.left < 40
            || size.bottom - size.top < 40
        {
            return false;
        }
        let class = class_of(id);
        if is_overlay_occluder_class(&class) {
            return true;
        }
        // A topmost window covering (nearly) all of its monitor is a fullscreen game/screenshot
        // frame, not a floating app window: holing it would blank the overlay for that monitor.
        let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let fills_monitor = GetMonitorInfoW(mon, &mut info) != 0
            && size.left <= info.rcMonitor.left + 2
            && size.top <= info.rcMonitor.top + 2
            && size.right >= info.rcMonitor.right - 2
            && size.bottom >= info.rcMonitor.bottom - 2;
        topmost_overlay_occluder(&class, GetWindowLongW(h, GWL_EXSTYLE) as u32, fills_monitor)
    }
}
/// A normal top-level app window Planor does not manage (an elevated Task Manager, a rule-ignored app).
/// The overlay must sit below it and the focus border must not stay on the previously focused tile.
pub fn external(id: isize) -> bool {
    unsafe {
        let h = id as HWND;
        if h.is_null()
            || IsWindowVisible(h) == 0
            || IsIconic(h) != 0
            || !GetWindow(h, GW_OWNER).is_null()
            || GetWindowLongW(h, GWL_EXSTYLE) as u32 & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0
        {
            return false;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED as _, (&mut cloaked as *mut u32).cast(), 4);
        let mut size = RECT::default();
        GetWindowRect(h, &mut size);
        if cloaked != 0 || size.right - size.left < 100 || size.bottom - size.top < 100 {
            return false;
        }
        let mut class = [0u16; 128];
        let n = GetClassNameW(h, class.as_mut_ptr(), 128).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        !matches!(
            class.as_str(),
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Progman"
                | "WorkerW"
                | "XamlExplorerHostIslandWindow"
                | "Windows.UI.Core.CoreWindow"
                | "TopLevelWindowForOverflowXamlIsland"
        ) && !planor_ui_class(&class)
    }
}
/// Whether a window class is Planor's own overlay host or floating UI (which is never an overlay occluder). A live
/// test run's sentinel or video window carries a Planor name but is an ordinary foreign window to the user's real
/// daemon (the same rule that keeps it out of the strip in `never_tiled_class`), so the daemon cuts an overlay hole
/// for it and its pixels stay visible while the tests run beside it.
pub(crate) fn planor_ui_class(class: &str) -> bool {
    class.starts_with("Planor")
        && !class.starts_with("PlanorSentinel")
        && class != "PlanorVideoTest"
}
pub fn eligible(id: isize, cfg: &toml::Value) -> bool {
    unsafe {
        let h = id as HWND;
        if IsWindowVisible(h) == 0
            || IsIconic(h) != 0
            || !GetWindow(h, GW_OWNER).is_null()
            || GetWindowLongW(h, GWL_EXSTYLE) as u32
                & (WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE)
                != 0
            || GetWindowLongW(h, GWL_STYLE) as u32 & WS_THICKFRAME == 0
        {
            return false;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED as _, (&mut cloaked as *mut u32).cast(), 4);
        if cloaked != 0 {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(h, &mut pid);
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let _process = File::from_raw_handle(handle);
        if !self_elevated() && elevated(handle) != Some(false) {
            return false;
        }
        let mut path = [0; 1024];
        let mut len = 1024;
        let process = if QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) != 0 {
            String::from_utf16_lossy(&path[..len as usize])
        } else {
            String::new()
        };
        let mut class = [0; 256];
        let n = GetClassNameW(h, class.as_mut_ptr(), 256);
        let class = String::from_utf16_lossy(&class[..n as usize]);
        // Never let a user's real daemon hijack sentinel windows owned by isolated test runs, or tile Explorer's
        // copy dialog. Planor's own settings window is tiled like any app.
        if never_tiled_class(&class, instance().is_empty()) {
            return false;
        }
        for rule in cfg["rules"].as_array().unwrap() {
            if rule
                .get("class")
                .and_then(|v| v.as_str())
                .is_none_or(|s| s == "*" || s.eq_ignore_ascii_case(&class))
                && rule
                    .get("process")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| {
                        s.eq_ignore_ascii_case(process.rsplit('\\').next().unwrap_or(""))
                    })
            {
                return rule["action"].as_str() == Some("tile");
            }
        }
        true
    }
}
pub fn minimum(id: isize, horizontal: bool) -> i32 {
    let (w, h) = minimum_size(id);
    if horizontal { w } else { h }
}
/// Learned minimum window sizes per app: key → `(min_w, min_h)`.
type LearnedMin = std::collections::HashMap<MinSizeKey, (i32, i32)>;
static LEARNED_MIN: OnceLock<std::sync::Mutex<LearnedMin>> = OnceLock::new();
fn learned_min_lock() -> &'static std::sync::Mutex<LearnedMin> {
    LEARNED_MIN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
/// Seed the learned minimum-size cache from `app_min_sizes` rows `(process_name, window_class, min_w, min_h)`.
pub fn load_learned_min_sizes(rows: Vec<(String, String, i32, i32)>) {
    let mut g = learned_min_lock().lock().unwrap_or_else(|e| e.into_inner());
    g.clear();
    for (process, class, w, h) in rows {
        g.insert((process, class), (w, h));
    }
}
/// Key of an app window in the learned minimum-size table: lowercase process (exe file) name and window class.
pub(crate) type MinSizeKey = (String, String);
pub(crate) fn min_size_key(process_name: &str, class: &str) -> MinSizeKey {
    (process_name.to_ascii_lowercase(), class.to_string())
}
/// Update the in-memory learned minimum for an app; true when the value is new or changed. A 1 px answer means the
/// app reported no real minimum and is ignored.
pub(crate) fn remember_min_size(process_name: &str, class: &str, min_w: i32, min_h: i32) -> bool {
    if min_w <= 1 && min_h <= 1 {
        return false;
    }
    let key = min_size_key(process_name, class);
    let mut g = learned_min_lock().lock().unwrap_or_else(|e| e.into_inner());
    if g.get(&key) == Some(&(min_w, min_h)) {
        false
    } else {
        g.insert(key, (min_w, min_h));
        true
    }
}
/// Learn an app's minimum window size from a `WM_GETMINMAXINFO` answer: update the in-memory cache and, when the
/// value is new or changed, persist it into `planor.db`.
pub(crate) fn learn_min_size(process_name: &str, class: &str, min_w: i32, min_h: i32) {
    if remember_min_size(process_name, class, min_w, min_h)
        && let Ok(path) = crate::db::resolve_db_path()
    {
        let key = min_size_key(process_name, class);
        crate::db::save_app_min_size(&path, &key.0, &key.1, min_w, min_h);
    }
}
/// The learned minimum window size for an app window key, when one was learned.
pub(crate) fn learned_min_size(process_name: &str, class: &str) -> Option<(i32, i32)> {
    let key = min_size_key(process_name, class);
    learned_min_lock()
        .lock()
        .ok()
        .and_then(|g| g.get(&key).copied())
}
/// What `minimum_size` answers: the queried size when the app answered (`Some`); otherwise the size learned for its
/// app from an earlier answer; otherwise the 1 px fallback.
pub(crate) fn min_size_or_learned(
    queried: Option<(i32, i32)>,
    learned: Option<(i32, i32)>,
) -> (i32, i32) {
    match queried {
        Some(v) => v,
        None => learned.unwrap_or((1, 1)),
    }
}
/// Query both minimum width and minimum height in a single `WM_GETMINMAXINFO` round-trip. An app that does not
/// answer (hung or still starting) falls back to the minimum learned for it earlier, so its column keeps a real
/// minimum instead of collapsing to 1 px; an answer is learned and persisted per app and window class.
pub fn minimum_size(id: isize) -> (i32, i32) {
    let queried = unsafe {
        let mut info = MINMAXINFO::default();
        let mut result = 0;
        let ok = SendMessageTimeoutW(
            id as _,
            WM_GETMINMAXINFO,
            0,
            &mut info as *mut _ as _,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            40,
            &mut result,
        );
        if ok == 0 {
            None
        } else {
            let mut r = RECT::default();
            GetWindowRect(id as _, &mut r);
            let outer = rect(r);
            let visible = frame(id).unwrap_or(outer);
            Some((
                (info.ptMinTrackSize.x - outer.w + visible.w).max(1),
                (info.ptMinTrackSize.y - outer.h + visible.h).max(1),
            ))
        }
    };
    let key = min_size_key(&process_name(id), &class_of(id));
    if let Some((w, h)) = queried {
        learn_min_size(&key.0, &key.1, w, h);
    }
    let learned = learned_min_size(&key.0, &key.1);
    min_size_or_learned(queried, learned)
}
/// The window's maximum width / height from `WM_GETMINMAXINFO` (`ptMaxTrackSize`), in visible-frame pixels;
/// `i32::MAX` when the app reports no real limit or does not answer.
pub fn maximum_size(id: isize) -> (i32, i32) {
    unsafe {
        let mut info = MINMAXINFO::default();
        let mut result = 0;
        let ok = SendMessageTimeoutW(
            id as _,
            WM_GETMINMAXINFO,
            0,
            &mut info as *mut _ as _,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            40,
            &mut result,
        );
        if ok == 0 {
            return (i32::MAX, i32::MAX);
        }
        let mut r = RECT::default();
        GetWindowRect(id as _, &mut r);
        let outer = rect(r);
        let visible = frame(id).unwrap_or(outer);
        let cap = |track: i32, o: i32, v: i32| {
            // The system default is the virtual screen: no real limit.
            if track <= 0 || track >= 16_000 {
                i32::MAX
            } else {
                (track - o + v).max(1)
            }
        };
        (
            cap(info.ptMaxTrackSize.x, outer.w, visible.w),
            cap(info.ptMaxTrackSize.y, outer.h, visible.h),
        )
    }
}
/// How far the visible top-level windows owned by `id` (tool palettes such as the Android
/// emulator's side toolbar) extend past `main`'s right and bottom edges, in pixels. Only visible,
/// non-minimized owned windows count; zero when there is none or they stay inside the frame.
pub fn owned_extent(id: isize, main: Rect) -> (i32, i32) {
    struct Scan {
        owner: isize,
        right: i32,
        bottom: i32,
    }
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe {
            let scan = &mut *(l as *mut Scan);
            if h as isize == scan.owner || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
                return 1;
            }
            if GetWindow(h, GW_OWNER) as isize != scan.owner {
                return 1;
            }
            let mut r = RECT::default();
            if DwmGetWindowAttribute(
                h,
                DWMWA_EXTENDED_FRAME_BOUNDS as _,
                (&mut r as *mut RECT).cast(),
                size_of::<RECT>() as _,
            ) < 0
                && GetWindowRect(h, &mut r) == 0
            {
                return 1;
            }
            scan.right = scan.right.max(r.right);
            scan.bottom = scan.bottom.max(r.bottom);
        }
        1
    }
    let mut scan = Scan {
        owner: id,
        right: main.x + main.w,
        bottom: main.y + main.h,
    };
    unsafe { EnumWindows(Some(cb), &mut scan as *mut Scan as isize) };
    (
        (scan.right - (main.x + main.w)).max(0),
        (scan.bottom - (main.y + main.h)).max(0),
    )
}
/// DWORD settings Planor forces to 0 while it runs: Snap assist / layouts / bar / joint resize, and the
/// precision-touchpad three- and four-finger gestures (Planor reads the raw touchpad contacts itself).
// The touchpad gesture values are deliberately NOT managed any more: writing them from outside the
// Settings app does not reliably take effect, and the only mode that worked (the media preset) makes
// swipes change the volume. See docs/BUG_TRACKPAD_SYSTEM_GESTURES.md. Set the gestures to "Nothing"
// in Settings > Bluetooth & devices > Touchpad > Advanced gestures.
const SYSTEM_DWORDS: [(&str, &str); 4] = [
    (
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        "SnapAssist",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        "EnableSnapAssistFlyout",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        "EnableSnapBar",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        "JointResize",
    ),
];
fn reg_get(key: &str, name: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut v = 0u32;
        let mut len = 4;
        (RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut len,
        ) == 0)
            .then_some(v)
    }
}
fn reg_set(key: &str, name: &str, v: Option<u32>) {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        match v {
            Some(v) => {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(key).as_ptr(),
                    wide(name).as_ptr(),
                    REG_DWORD,
                    (&v as *const u32).cast(),
                    4,
                );
            }
            None => {
                let mut k = null_mut();
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    wide(key).as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut k,
                ) == 0
                {
                    RegDeleteValueW(k, wide(name).as_ptr());
                    RegCloseKey(k);
                }
            }
        }
    }
}
fn snap_active() -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut data = [0u16; 8];
        let mut len = 16;
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Control Panel\Desktop").as_ptr(),
            wide("WindowArrangementActive").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut len,
        ) == 0
            && data[0] == 49
    }
}
fn set_snap(on: bool) {
    // SPI_SETWINDOWARRANGEMENTACTIVE, persisted to the profile and broadcast.
    unsafe { SystemParametersInfoW(0x0083, on as u32, on as usize as *mut _, 3) };
}
// ---- Native window animations -------------------------------------------------------------------
// Planor draws open, close, minimize and full-screen animations itself (`[animation] native_replacement`).
// The native ones are switched off per window first (`DWMWA_TRANSITIONS_FORCEDISABLED`, no admin needed for
// a window of the same integrity level). A window that refuses (elevated, or another user's) makes the daemon
// fall back to the global per-user setting below, which is backed up and put back like the snap settings.
/// Whether Windows has "Animation effects" on (Settings > Accessibility > Visual effects). Reduced motion
/// means off. Unknown reads as on.
pub fn os_animations_enabled() -> bool {
    user_motion(raw_os_animations_enabled(), read_animation_backup())
}
fn raw_os_animations_enabled() -> bool {
    let mut on = 1i32;
    // SPI_GETCLIENTAREAANIMATION
    let ok = unsafe { SystemParametersInfoW(0x1042, 0, (&mut on as *mut i32).cast(), 0) };
    ok == 0 || on != 0
}
/// Whether the USER has Windows' animation effects on. While a Planor daemon runs with the fallback applied, the
/// system setting itself is off (Planor switched it off), so the value Windows reports is not the user's: the one
/// saved in the backup is. Without a backup what Windows reports is the user's own choice. This also keeps a second
/// daemon (a test daemon next to the real one) from reading the first one's fallback as reduced motion.
pub(crate) fn user_motion(current: bool, backup: Option<AnimationBackup>) -> bool {
    match backup {
        Some(b) => b.client_area,
        None => current,
    }
}
/// The animation backup of the signed-in user's real %LOCALAPPDATA% (not the per-test override of that variable).
fn read_animation_backup() -> Option<AnimationBackup> {
    let home = std::env::var_os("USERPROFILE")?;
    let path = std::path::Path::new(&home)
        .join("AppData")
        .join("Local")
        .join("animation-settings.json");
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
/// Switch the native show/hide/minimize/restore transition of one window off (or back on). Returns false when
/// DWM refuses (the window belongs to a higher integrity level or is gone).
pub fn set_window_transitions_disabled(id: isize, disabled: bool) -> bool {
    let v: i32 = disabled.into();
    unsafe {
        DwmSetWindowAttribute(
            id as _,
            DWMWA_TRANSITIONS_FORCEDISABLED as _,
            (&v as *const i32).cast(),
            4,
        ) >= 0
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) struct AnimationBackup {
    /// `SPI_GETANIMATION` minimize/restore flag and `SPI_GETCLIENTAREAANIMATION` before Planor changed them.
    min_animate: bool,
    client_area: bool,
}
fn animation_backup_path(system_backup: &std::path::Path) -> std::path::PathBuf {
    system_backup.with_file_name("animation-settings.json")
}
fn min_animate() -> bool {
    // ANIMATIONINFO { cbSize: 8, iMinAnimate }
    let mut info = [8u32, 1u32];
    let ok = unsafe { SystemParametersInfoW(0x0048, 8, info.as_mut_ptr().cast(), 0) };
    ok == 0 || info[1] != 0
}
fn set_min_animate(on: bool) {
    let mut info = [8u32, on as u32];
    // SPI_SETANIMATION, persisted and broadcast
    unsafe { SystemParametersInfoW(0x0049, 8, info.as_mut_ptr().cast(), 3) };
}
fn set_client_area_animation(on: bool) {
    // SPI_SETCLIENTAREAANIMATION, persisted and broadcast
    unsafe { SystemParametersInfoW(0x1043, 0, on as usize as *mut _, 3) };
}
/// Global fallback for windows that refuse the per-window switch: turn the system-wide minimize/restore and
/// client-area animations off. The values found are saved to `animation-settings.json` next to `system_backup`
/// the first time (a crashed session keeps its backup) and put back by `restore_system`.
static GLOBAL_ANIM_WORKER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);
fn join_global_animation_worker() {
    let worker = GLOBAL_ANIM_WORKER
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}
/// Run the global native-animation switch on a worker thread so the daemon event loop never waits
/// on the synchronous `WM_SETTINGCHANGE` broadcast (~330 ms, #221/#185). Restore waits for this
/// worker before putting the user's settings back, so a quick stop cannot leave them switched off.
pub fn disable_native_animations_globally_async(system_backup: &std::path::Path) {
    join_global_animation_worker();
    let path = system_backup.to_path_buf();
    match std::thread::Builder::new()
        .name("planor-anim-fallback".into())
        .spawn(move || disable_native_animations_globally(&path))
    {
        Ok(worker) => {
            if let Ok(mut slot) = GLOBAL_ANIM_WORKER.lock() {
                *slot = Some(worker);
            } else {
                let _ = worker.join();
            }
        }
        Err(_) => disable_native_animations_globally(system_backup),
    }
}
pub fn disable_native_animations_globally(system_backup: &std::path::Path) {
    if !instance().is_empty() {
        return; // isolated test daemons must not touch the user's settings
    }
    let is_db = system_backup.extension().and_then(|e| e.to_str()) == Some("db");
    let has_backup = if is_db {
        crate::db::system_backup_get(system_backup, "animations")
            .ok()
            .flatten()
            .is_some()
    } else {
        animation_backup_path(system_backup).exists()
    };
    if !has_backup {
        let saved = AnimationBackup {
            min_animate: min_animate(),
            client_area: raw_os_animations_enabled(),
        };
        if let Ok(json) = serde_json::to_string(&saved) {
            if is_db {
                let _ = crate::db::system_backup_set(system_backup, "animations", &json);
            } else {
                let _ = std::fs::write(animation_backup_path(system_backup), json);
            }
        }
    }
    set_min_animate(false);
    set_client_area_animation(false);
}
/// Put back what `disable_native_animations_globally` changed. False when nothing was saved.
pub fn restore_native_animations(system_backup: &std::path::Path) -> bool {
    join_global_animation_worker();
    let is_db = system_backup.extension().and_then(|e| e.to_str()) == Some("db");
    let raw = if is_db {
        crate::db::system_backup_get(system_backup, "animations")
            .ok()
            .flatten()
    } else {
        std::fs::read_to_string(animation_backup_path(system_backup)).ok()
    };
    let Some(saved) = raw.and_then(|s| serde_json::from_str::<AnimationBackup>(&s).ok()) else {
        return false;
    };
    set_min_animate(saved.min_animate);
    set_client_area_animation(saved.client_area);
    if is_db {
        let _ = crate::db::system_backup_delete(system_backup, "animations");
    } else {
        let _ = std::fs::remove_file(animation_backup_path(system_backup));
    }
    true
}
/// The gesture values live in the registry, but Windows only re-reads them when the touchpad settings
/// are re-applied. Read the parameter block (SPI_GETTOUCHPADPARAMETERS; its size varies by Windows
/// build, so probe for it) and write it straight back, then announce the change.
fn refresh_touchpad() {
    unsafe {
        for size in (8..=512usize).step_by(4) {
            let mut buf = vec![0u32; size / 4];
            buf[0] = 1;
            if SystemParametersInfoW(0xAE, size as u32, buf.as_mut_ptr().cast(), 0) != 0 {
                SystemParametersInfoW(0xAF, size as u32, buf.as_mut_ptr().cast(), 2);
                break;
            }
        }
        let mut result = 0usize;
        SendMessageTimeoutW(
            0xffff as HWND,
            WM_SETTINGCHANGE,
            0,
            wide("PrecisionTouchPad").as_ptr() as isize,
            2,
            1000,
            &mut result,
        );
    }
}
const SPI_GETDROPSHADOW: u32 = 0x1024;
const SPI_SETDROPSHADOW: u32 = 0x1025;
fn dropshadow_active() -> bool {
    let mut on: i32 = 1;
    unsafe { SystemParametersInfoW(SPI_GETDROPSHADOW, 0, (&mut on as *mut i32).cast(), 0) };
    on != 0
}
fn set_dropshadow(on: bool) {
    unsafe {
        SystemParametersInfoW(
            SPI_SETDROPSHADOW,
            0,
            usize::from(on) as *mut _,
            0x02, // SPIF_SENDCHANGE (no permanent profile write so crashes/reboots stay clean)
        );
    }
}
#[derive(Serialize, Deserialize)]
struct SystemBackup {
    snap: bool,
    values: Vec<(String, String, Option<u32>)>,
    #[serde(default)]
    dropshadow: Option<bool>,
}
/// Disable Windows Snap / tiling assist and the touchpad system gestures. The original values are
/// saved in `backup` the first time (a crashed session keeps its backup), and put back by
/// `restore_system`.
pub fn tweak_system(backup: &std::path::Path) {
    if !instance().is_empty() {
        return; // isolated test daemons must not touch the user's settings
    }
    let is_db = backup.extension().and_then(|e| e.to_str()) == Some("db");
    let has_backup = if is_db {
        crate::db::system_backup_get(backup, "system")
            .ok()
            .flatten()
            .is_some()
    } else {
        backup.exists()
    };
    if !has_backup {
        let mut values: Vec<(String, String, Option<u32>)> = vec![];
        for (k, n) in SYSTEM_DWORDS {
            if !values.iter().any(|(a, b, _)| a == k && b == n) {
                values.push((k.into(), n.into(), reg_get(k, n)));
            }
        }
        let saved = SystemBackup {
            snap: snap_active(),
            dropshadow: Some(dropshadow_active()),
            values,
        };
        if let Ok(json) = serde_json::to_string(&saved) {
            if is_db {
                let _ = crate::db::system_backup_set(backup, "system", &json);
            } else {
                let _ = std::fs::write(backup, json);
            }
        }
    }
    set_snap(false);
    set_dropshadow(false);
    for (k, n) in SYSTEM_DWORDS {
        reg_set(k, n, Some(0));
    }
}
/// Put back what `tweak_system` changed. Returns false when there was nothing to restore.
pub fn restore_system(backup: &std::path::Path) -> bool {
    // The animation fallback has its own backup key; it is restored whether or not the snap backup exists.
    let animations = restore_native_animations(backup);
    let is_db = backup.extension().and_then(|e| e.to_str()) == Some("db");
    let raw = if is_db {
        crate::db::system_backup_get(backup, "system")
            .ok()
            .flatten()
    } else {
        std::fs::read_to_string(backup).ok()
    };
    let Some(saved) = raw.and_then(|s| serde_json::from_str::<SystemBackup>(&s).ok()) else {
        return animations;
    };
    set_snap(saved.snap);
    if let Some(was) = saved.dropshadow {
        set_dropshadow(was);
    }
    for (k, n, v) in &saved.values {
        reg_set(k, n, *v);
    }
    if is_db {
        let _ = crate::db::system_backup_delete(backup, "system");
    } else {
        let _ = std::fs::remove_file(backup);
    }
    refresh_touchpad();
    true
}
/// Toggle Windows window drop shadows at runtime (#86), respecting the backed-up original
/// value when re-enabling. Isolated test instances never touch user system settings.
pub fn apply_window_shadows(backup: &std::path::Path, disable: bool) {
    if !instance().is_empty() {
        return;
    }
    if disable {
        set_dropshadow(false);
    } else {
        let is_db = backup.extension().and_then(|e| e.to_str()) == Some("db");
        let raw = if is_db {
            crate::db::system_backup_get(backup, "system")
                .ok()
                .flatten()
        } else {
            std::fs::read_to_string(backup).ok()
        };
        let restore_to = raw
            .and_then(|s| serde_json::from_str::<SystemBackup>(&s).ok())
            .and_then(|b| b.dropshadow)
            .unwrap_or(true);
        set_dropshadow(restore_to);
    }
}
pub fn activate(id: isize) {
    unsafe {
        let fg_hwnd = GetForegroundWindow();
        let fg = GetWindowThreadProcessId(fg_hwnd, null_mut());
        let target = GetWindowThreadProcessId(id as _, null_mut());
        let own = GetCurrentThreadId();
        let att_fg = fg != 0 && fg != own && AttachThreadInput(own, fg, 1) != 0;
        let att_target =
            target != 0 && target != own && target != fg && AttachThreadInput(own, target, 1) != 0;
        let mut ret = SetForegroundWindow(id as _);
        if ret == 0 {
            // Unassigned VK 0xE8 satisfies Windows' foreground-lock input check without triggering
            // app menus or shortcuts (same technique used for Win+W / Win+Wheel).
            KeyboardAndMouse::keybd_event(0xE8, 0, 0, 0);
            KeyboardAndMouse::keybd_event(0xE8, 0, KeyboardAndMouse::KEYEVENTF_KEYUP, 0);
            ret = SetForegroundWindow(id as _);
        }
        if ret == 0 {
            // Fallback: Alt tap with 0xE8 in between so menu bars do not open.
            KeyboardAndMouse::keybd_event(
                KeyboardAndMouse::VK_MENU as u8,
                0,
                KeyboardAndMouse::KEYEVENTF_EXTENDEDKEY,
                0,
            );
            KeyboardAndMouse::keybd_event(0xE8, 0, 0, 0);
            KeyboardAndMouse::keybd_event(0xE8, 0, KeyboardAndMouse::KEYEVENTF_KEYUP, 0);
            KeyboardAndMouse::keybd_event(
                KeyboardAndMouse::VK_MENU as u8,
                0,
                KeyboardAndMouse::KEYEVENTF_EXTENDEDKEY | KeyboardAndMouse::KEYEVENTF_KEYUP,
                0,
            );
            let _ = SetForegroundWindow(id as _);
        }
        if att_target {
            AttachThreadInput(own, target, 0);
        }
        if att_fg {
            AttachThreadInput(own, fg, 0);
        }
    }
}
/// Move windows without waiting for their apps. Parking happens behind a stand-in, and the open/close
/// animation's last frame is held until the asynchronous move reaches its target (or a bounded handoff
/// timeout), then verified again after settling. A synchronous move waited up to 68 ms for apps still starting.
/// Run `apply` for every item in `items` without short-circuiting on failure, returning the first
/// error encountered (if any) once all items have been attempted.
fn place_batch_continue(
    items: &[(isize, Rect)],
    mut apply: impl FnMut(isize, Rect) -> Result<()>,
) -> Result<()> {
    let mut first_err = None;
    for &(id, r) in items {
        if let Err(e) = apply(id, r)
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
/// A parked browser/video-class window keeps its rectangle on a monitor: apps (Chromium, Edge, Firefox,
/// video players) stop painting a window whose rectangle touches no monitor, so the default park overlaps
/// its own monitor's work area by 1 px (on an exposed edge, not the taskbar edge), with a hardened window
/// region that hides every on-monitor pixel (invisible, click-through). The hidden opt-out
/// `PLANOR_REGION_PARK=0` forces far-away parking for every window (browsers may then stop painting; not
/// the default).
///
/// Residual risk accepted by the owner: an app can install its own region in the microsecond gap between
/// our `GetWindowRgn` check and `SetWindowRgn`, or install an identical region shape. Win32 has no atomic
/// check-and-set for another process's window region; probe/hash/token checks narrow the race only.
///
/// `frame` keeps reporting the logical park position, so everything above this layer still sees "parked".
struct ParkedWin {
    /// Outer rectangle minus visible frame (left, top, width, height), measured before the region hid the borders.
    delta: (i32, i32, i32, i32),
    since: std::time::Instant,
    logical: Rect,
    physical: Rect,
    /// Ownership token of the Planor hiding region requested for this park, or `None` when no
    /// region was requested. A clear for this park carries the token so a newer repark is safe.
    region_seq: Option<crate::region::RegionToken>,
    /// Geometry of the requested hiding region, so an unchanged repark reuses its token.
    region_shape: Option<crate::region::RegionShape>,
}
static PARKED: std::sync::Mutex<Vec<(isize, ParkedWin)>> = std::sync::Mutex::new(Vec::new());
/// Last measured invisible-border insets per window (left, top, width, height) and whether the window was parked since:
/// while a window region is set DWM reports frame bounds equal to the window rectangle, so a tainted window keeps the
/// insets measured before it was parked.
/// When the monitor layout last changed: windows park far away (not on a monitor) for a while after it.
static TOPO_CHANGED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// Measured invisible-border insets of a window: id, `full - actual` (left, top, width, height), parked since,
/// and the DPI they were measured at.
type DeltaRecord = (isize, (i32, i32, i32, i32), bool, u32);
static DELTAS: std::sync::Mutex<Vec<DeltaRecord>> = std::sync::Mutex::new(Vec::new());
/// One display's park geometry: its work area (the monitor minus the taskbar and app bars) and its full
/// monitor bounds. Park edges are chosen on the work area; neighbour-collision checks use monitor bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MonitorArea {
    pub work: Rect,
    pub bounds: Rect,
}
static MONITOR_CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<MonitorArea>)>> =
    std::sync::Mutex::new(None);
fn monitor_areas_cached() -> Vec<MonitorArea> {
    {
        let g = MONITOR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = g.as_ref()
            && at.elapsed() < std::time::Duration::from_millis(800)
        {
            return v.clone();
        }
    }
    // `monitors()` refreshes the cache itself (and drops stale park state on a layout change): it must run
    // without the cache lock held.
    monitors()
        .into_iter()
        .map(|(_, work, bounds)| MonitorArea { work, bounds })
        .collect()
}
/// Monitor bounds only, for tests and non-park geometry callers.
#[cfg(test)]
fn monitor_bounds_cached() -> Vec<Rect> {
    monitor_areas_cached()
        .into_iter()
        .map(|m| m.bounds)
        .collect()
}
/// First x of the park column: right of every monitor, plus the daemon's margin.
pub(crate) fn park_threshold(bounds: &[Rect]) -> i32 {
    bounds.iter().map(|m| m.x + m.w).max().unwrap_or(0) + 1024 - 2
}
/// Hidden opt-out switch: region parking is ON by default; `PLANOR_REGION_PARK=0` in the environment
/// forces far-away parking for every window (no settings UI, no toml key, no DB key). Read once.
static REGION_PARK_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);
static REGION_PARK_ENV_INIT: std::sync::Once = std::sync::Once::new();

/// Whether region parking (on-monitor 1 px park behind a hardened hiding region) is enabled.
pub(crate) fn region_park_enabled() -> bool {
    REGION_PARK_ENV_INIT.call_once(|| {
        let on = !std::env::var("PLANOR_REGION_PARK").is_ok_and(|v| v.trim() == "0");
        REGION_PARK_ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
    });
    REGION_PARK_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Test-only: override the opt-out switch under a test lock (the env var is read once).
#[cfg(test)]
pub(crate) fn set_region_park_for_test(enabled: bool) {
    REGION_PARK_ENV_INIT.call_once(|| {
        let on = !std::env::var("PLANOR_REGION_PARK").is_ok_and(|v| v.trim() == "0");
        REGION_PARK_ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
    });
    REGION_PARK_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
static REGION_PARK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
struct RegionParkReset;

#[cfg(test)]
impl Drop for RegionParkReset {
    fn drop(&mut self) {
        set_region_park_for_test(true);
    }
}

/// Test-only: run `f` with the region-park switch set, serialized with every other test that
/// reads or toggles the switch.
#[cfg(test)]
pub(crate) fn with_region_park<R>(enabled: bool, f: impl FnOnce() -> R) -> R {
    let _lock = REGION_PARK_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    set_region_park_for_test(enabled);
    let _reset = RegionParkReset;
    f()
}

/// Where a parked window really sits in region-park mode: overlapping its own monitor's work area (the one
/// nearest to its logical park rectangle, which the daemon chose to be its own) by a 1 px strip, on an edge
/// where no other monitor lies, so it keeps its DPI and touches no other screen. The park edges are relative
/// to the work area (monitor minus taskbar and app bars): a 1 px strip on the taskbar edge is hidden by the
/// taskbar and Chromium stops painting the window (measured on Windows 11 26H2 at 125 %; see
/// `docs/PARKING_EXPERIMENTS.md`). None when every edge has a neighbour, when the opt-out disables region
/// parking, or when no monitor exists: the window then parks far away.
pub(crate) fn physical_park_rect(logical: Rect, monitors: &[MonitorArea]) -> Option<Rect> {
    let own_index = monitors
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| crate::render::rect_dist_sq(logical, m.bounds))
        .map(|(i, _)| i)?;
    let own = monitors[own_index];
    let work = if own.work.w > 0 && own.work.h > 0 {
        own.work
    } else {
        own.bounds
    };
    let (w, h) = (logical.w, logical.h);
    // Bottom and top first: a Chromium window parked on the right edge intermittently stopped painting (Edge, about 1
    // run in 6 to 10) and painted again once moved to the bottom edge (see `a_parked_window_prefers_a_horizontal_edge`).
    // Each candidate is relative to the work area: bottom edge y = work.bottom - 1, then top edge
    // y = work.top + 1 - h, then right and left edges as before.
    let candidates = [
        (work.x, work.y + work.h - 1),
        (work.x, work.y + 1 - h),
        (work.x + work.w - 1, work.y),
        (work.x + 1 - w, work.y),
    ];
    let touches = |c: Rect, m: &Rect| {
        c.x < m.x + m.w && c.x + c.w > m.x && c.y < m.y + m.h && c.y + c.h > m.y
    };
    candidates.into_iter().find_map(|(x, y)| {
        let c = Rect { x, y, w, h };
        let only_own = monitors
            .iter()
            .enumerate()
            .all(|(i, m)| i == own_index || !touches(c, &m.bounds));
        only_own.then_some(c)
    })
}
/// Queue a region clear on the off-thread region workers for a park owned by this process.
/// `token` is the ownership token of the removed `PARKED` entry. There is deliberately no
/// token-less form: a marker this process did not install is never cleared automatically.
/// Never calls `SetWindowRgn` or waits for a worker on the caller thread.
fn queue_region_clear(id: isize, token: crate::region::RegionToken) {
    let _ = crate::region::request_clear(id, token, false);
}

/// Clear a window region owned by this process and wait (bounded) for confirmation. Used only by
/// single-window restore tests; placement/frame/unpark never wait.
#[cfg(test)]
fn clear_region_confirmed(
    id: isize,
    token: crate::region::RegionToken,
    timeout: std::time::Duration,
) -> bool {
    if crate::region::install_pending(id) {
        // An install for this HWND is still queued or running, even if its marker is not visible
        // yet: restoration must not report success while a region may still be installed.
        return false;
    }
    match crate::region::request_clear(id, token, true) {
        Some(ticket) => {
            crate::region::wait_clear(ticket, timeout) && !crate::region::has_parked_region(id)
        }
        None => !crate::region::has_parked_region(id),
    }
}

/// Wait at most this long for a region clear to be confirmed before restoring a window. A timeout
/// keeps the recovery journal entry so a later stop/start retries; it never drops the entry while
/// a clipped window is still marked.
#[cfg(test)]
pub(crate) const RESTORE_REGION_CONFIRM_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(250);
/// Drop every parked window's bookkeeping and hiding region (after a monitor layout change).
pub fn unpark_all() {
    // The saved border insets stay: DWM reports collapsed frame bounds for a moment after a hiding region is cleared,
    // and the insets only change when a window moves to a monitor of another DPI (then they are measured again).
    let ids: Vec<(isize, Option<crate::region::RegionToken>)> = {
        let mut g = PARKED.lock().unwrap_or_else(|e| e.into_inner());
        g.drain(..).map(|(id, p)| (id, p.region_seq)).collect()
    };
    for (id, token) in ids {
        note_unparked(id);
        if let Some(token) = token {
            queue_region_clear(id, token);
        }
    }
}
/// When a window's hiding region was last cleared: DWM can keep reporting collapsed frame bounds for a moment
/// after `SetWindowRgn(null)`, so `frame` treats a raw frame equal to the outer rect as collapsed during this grace.
static UNPARKED_AT: std::sync::Mutex<Vec<(isize, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());
const COLLAPSED_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);
fn note_unparked(id: isize) {
    let now = std::time::Instant::now();
    let mut u = UNPARKED_AT.lock().unwrap_or_else(|e| e.into_inner());
    u.retain(|(i, at)| *i != id && at.elapsed() < COLLAPSED_GRACE);
    u.push((id, now));
}
/// Rescale stored invisible-border insets from the DPI they were measured at to `dpi`.
pub(crate) fn rescaled_insets(
    delta: (i32, i32, i32, i32),
    from_dpi: u32,
    dpi: u32,
) -> (i32, i32, i32, i32) {
    if from_dpi == 0 || dpi == 0 || from_dpi == dpi {
        return delta;
    }
    let s = |v: i32| (v as i64 * dpi.max(1) as i64 / from_dpi.max(1) as i64) as i32;
    (s(delta.0), s(delta.1), s(delta.2), s(delta.3))
}
/// Visible frame for raw DWM bounds that collapsed to the outer window rectangle (DWM does this while a hiding
/// region is set and for a moment after it is cleared). A collapsed raw frame has the full outer size; subtracting
/// the stored insets restores the real visible frame so placement checks do not see a phantom 7 px growth.
pub(crate) fn collapsed_frame_visible(
    raw: Rect,
    outer: Rect,
    delta: (i32, i32, i32, i32),
    collapsed_possible: bool,
) -> Rect {
    if collapsed_possible && delta != (0, 0, 0, 0) && raw == outer {
        Rect {
            x: raw.x - delta.0,
            y: raw.y - delta.1,
            w: raw.w - delta.2,
            h: raw.h - delta.3,
        }
    } else {
        raw
    }
}
fn collapsed_correction(id: isize, raw: Rect) -> Option<Rect> {
    let mut outer_rect = RECT::default();
    if unsafe { GetWindowRect(id as _, &mut outer_rect) } == 0 {
        return None;
    }
    let outer = rect(outer_rect);
    if raw != outer {
        return None;
    }
    let (delta, parked_since, stored_dpi) = {
        let d = DELTAS.lock().unwrap_or_else(|e| e.into_inner());
        let rec = d.iter().find(|x| x.0 == id)?;
        (rec.1, rec.2, rec.3)
    };
    if delta == (0, 0, 0, 0) {
        return None;
    }
    let recently_unparked = UNPARKED_AT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(i, at)| *i == id && at.elapsed() < COLLAPSED_GRACE);
    let possible = parked_since || recently_unparked;
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(id as _) };
    let delta = rescaled_insets(delta, stored_dpi, dpi);
    Some(collapsed_frame_visible(raw, outer, delta, possible))
}
/// Give the window its normal shape back and forget that it was parked. Only an in-process park
/// token can queue a region clear; a marker left by another Planor process is never cleared
/// automatically (the startup sweep reports it and `planor repair-regions --confirm` clears it).
fn take_parked(id: isize) -> Option<ParkedWin> {
    let mut g = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    let i = g.iter().position(|p| p.0 == id)?;
    Some(g.swap_remove(i).1)
}

pub fn unpark(id: isize) {
    if let Some(p) = take_parked(id) {
        note_unparked(id);
        // Carry this park's ownership token: a clear for an old park cannot remove a newer park's
        // hiding region that was installed while this clear waited. Never clear the region
        // synchronously here: the render path calls unpark, and SetWindowRgn blocks on a hung
        // window.
        if let Some(token) = p.region_seq {
            queue_region_clear(id, token);
        } else {
            let _ = crate::region::request_owned_clear(id, false);
        }
    } else {
        // Far-away parking adds no PARKED entry. If the coordinator still owns a region for this
        // HWND (for example after a failed/retried clear or a repark), ask for its owned clear.
        let _ = crate::region::request_owned_clear(id, false);
    }
}

/// Unpark and wait (bounded) until the owned hiding region is confirmed cleared and the window's
/// marker is absent. Restoration uses this before reporting success and deleting the recovery
/// journal entry; a timeout keeps the entry so a later stop/start can retry. Never blocks
/// indefinitely on a hung window, never clears a marker this process did not install, and returns
/// false while an install for this HWND is queued or running.
#[cfg(test)]
pub(crate) fn unpark_confirmed(id: isize, timeout: std::time::Duration) -> bool {
    if crate::region::install_pending(id) {
        return false;
    }
    let parked = take_parked(id);
    if parked.is_some() {
        note_unparked(id);
    }
    if region_park_enabled()
        && let Some(token) = parked.and_then(|p| p.region_seq)
        && !clear_region_confirmed(id, token, timeout)
    {
        return false;
    }
    crate::region::restore_quiescent(id) && !crate::region::has_parked_region(id)
}

/// Restore batch fence: block new installs for `id` and return its in-process park token (if
/// any) for a batched clear request. The `PARKED` entry stays until restore commits, so a failed
/// restore can retry the owned clear with the same token.
pub(crate) fn restore_fence_start(id: isize) -> Option<crate::region::RegionToken> {
    crate::region::fence(id);
    let parked_token = PARKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|p| p.0 == id)
        .and_then(|p| p.1.region_seq);
    // Clear from the coordinator's last confirmed owner/newest requested token, not only from the
    // in-memory PARKED map (a failed repark/fence can leave a confirmed owner whose token differs
    // from the PARKED entry).
    crate::region::restore_clear_token(id).or(parked_token)
}

/// Restore committed for `id`: forget its park entry, drop its fence after placement succeeded.
pub(crate) fn restore_commit(id: isize) {
    let parked = take_parked(id);
    if parked.is_some() {
        note_unparked(id);
    }
    crate::region::unfence(id);
}

/// Bounded restore attempt failed: lift the fence so the window can park normally during this
/// session (journal entry/cookie stay for the next restore or user repair).
pub(crate) fn restore_unfence(id: isize) {
    crate::region::unfence(id);
}

/// Restore batch confirmation: no install pending/running, coordinator quiescent, marker absent.
/// Fencing already blocks new installs; the caller removes the fence only after placement succeeds.
pub(crate) fn restore_confirmed(id: isize) -> bool {
    !crate::region::install_pending(id)
        && crate::region::restore_quiescent(id)
        && !crate::region::has_parked_region(id)
}
pub fn frame(id: isize) -> Option<Rect> {
    let a = raw_frame(id)?;
    let mut stale_removed = false;
    let mut stale_token: Option<crate::region::RegionToken> = None;
    {
        let mut g = PARKED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = g.iter().position(|p| p.0 == id) {
            let p = &g[i].1;
            let mut outer = RECT::default();
            unsafe { GetWindowRect(id as _, &mut outer) };
            // While the hiding region is set DWM may report frame bounds equal to the window rectangle (collapsed): then
            // the visible frame is the window rectangle minus the insets measured before it was parked.
            let collapsed = (outer.right - outer.left) == a.w && p.delta.2 != 0;
            let (fx, fy, fw, fh) = if collapsed {
                (
                    a.x - p.delta.0,
                    a.y - p.delta.1,
                    a.w - p.delta.2,
                    a.h - p.delta.3,
                )
            } else {
                (a.x, a.y, a.w, a.h)
            };
            if (fx - p.physical.x).abs() <= 2 && (fy - p.physical.y).abs() <= 2 {
                return Some(Rect {
                    x: p.logical.x,
                    y: p.logical.y,
                    w: fw,
                    h: fh,
                });
            }
            // An asynchronous park may not have landed yet; only an entry that stayed put for a while and still
            // disagrees means the app moved itself.
            let expired = p.since.elapsed() > std::time::Duration::from_millis(1500);
            if expired {
                let removed = g.swap_remove(i).1;
                stale_removed = true;
                stale_token = removed.region_seq;
            }
        }
    }
    if stale_removed {
        note_unparked(id);
        if let Some(token) = stale_token {
            // `frame` runs on the render thread: queue the owned region clear off it, never
            // SetWindowRgn here. A stale entry with no token leaves the window untouched.
            queue_region_clear(id, token);
        }
    }
    if let Some(visible) = collapsed_correction(id, a) {
        return Some(visible);
    }
    Some(a)
}
/// A top-level window that carries Planor's legacy parked-hiding-region marker property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MarkedWindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub class: String,
    pub title: String,
    pub rect: Option<Rect>,
}
impl MarkedWindowInfo {
    pub(crate) fn describe(&self) -> String {
        let rect = self
            .rect
            .map(|r| format!("{},{} {}x{}", r.x, r.y, r.w, r.h))
            .unwrap_or_else(|| "?".into());
        format!(
            "hwnd={:#x} pid={} process={} class={} title={:?} rect={rect}",
            self.hwnd, self.pid, self.process, self.class, self.title
        )
    }
}

/// Top-level window title (cached title for another process's window; no cross-thread wait).
pub(crate) fn window_title(id: isize) -> String {
    let mut buf = [0u16; 512];
    let n =
        unsafe { GetWindowTextW(id as HWND, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Report-only sweep: enumerate top-level windows with `EnumWindows` and read `GetPropW(marker)`
/// (non-blocking). Never clears, moves or calls a region syscall.
pub(crate) fn marked_windows() -> Vec<MarkedWindowInfo> {
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        let id = h as isize;
        #[cfg(test)]
        if !crate::win32::test_windows::allow_test_desktop_read(id) {
            return 1;
        }
        if crate::region::has_parked_region(id) {
            unsafe { (*(l as *mut Vec<isize>)).push(id) };
        }
        1
    }
    let mut ids: Vec<isize> = Vec::new();
    unsafe { EnumWindows(Some(cb), &mut ids as *mut _ as isize) };
    ids.into_iter()
        .map(|id| {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(id as HWND, &mut pid) };
            let mut r = RECT::default();
            let rect = (unsafe { GetWindowRect(id as HWND, &mut r) } != 0).then(|| rect(r));
            MarkedWindowInfo {
                hwnd: id,
                pid,
                process: process_name(id),
                class: class_of(id),
                title: window_title(id),
                rect,
            }
        })
        .collect()
}

/// Record one legacy marker report: a `diag::trace` line and one `exceptions` row. Never clears.
pub(crate) fn report_legacy_marker(info: &MarkedWindowInfo) {
    let summary = info.describe();
    crate::diag::trace(format!(
        "LEGACY_REGION_MARKER {summary} (report only; run `planor repair-regions --confirm` to clear)"
    ));
    crate::db::record_error(
        "other",
        "win32::region::legacy_marker",
        None,
        Some(info.hwnd),
        None,
        format!(
            "legacy Planor hiding-region marker left by a previous process (not cleared automatically): {summary}"
        ),
    );
}

/// Report each marked window not yet in `seen` (once per HWND per daemon session). Never clears.
pub(crate) fn report_new_legacy_markers(
    seen: &mut std::collections::HashSet<isize>,
    mut report: impl FnMut(&MarkedWindowInfo),
) -> usize {
    let mut count = 0;
    for info in marked_windows() {
        if seen.insert(info.hwnd) {
            report(&info);
            count += 1;
        }
    }
    count
}

/// Daemon-startup report-only sweep of legacy hiding-region markers. Reports each marked
/// HWND once per process session via `diag::trace` and `db::record_error`. NEVER clears anything.
pub(crate) fn report_legacy_region_markers_at_startup() {
    static SEEN: OnceLock<std::sync::Mutex<std::collections::HashSet<isize>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    report_new_legacy_markers(&mut seen, report_legacy_marker);
}

/// Whether the in-process park table currently holds `id` (region park or in-flight park).
pub(crate) fn is_region_parked(id: isize) -> bool {
    PARKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(p, _)| *p == id)
}

/// A non-null, unmarked window region that clips a caption-height top strip or a full edge strip
/// of a visible, non-parked managed window (the signature of a Planor hiding region left behind).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnmarkedDamagedRegion {
    pub hwnd: isize,
    pub rects: Vec<(i32, i32, i32, i32)>,
    pub uncovered: Vec<(i32, i32, i32, i32)>,
    pub window_rect: Rect,
}

/// Classification shared by the detector and its tests: an uncovered region clips a full-width or
/// full-height edge strip, or more than 40 px at the top (caption height), in a `w x h` window.
pub(crate) fn unmarked_region_is_suspicious(
    w: i32,
    h: i32,
    uncovered: &[(i32, i32, i32, i32)],
) -> bool {
    uncovered.iter().any(|&(l, t, rr, b)| {
        let ww = rr - l;
        let hh = b - t;
        (l <= 0 && rr >= w && hh > 0) || (t <= 0 && b >= h && ww > 0) || (t <= 0 && hh > 40)
    })
}

/// Cheap non-blocking check for an unmarked region that clips a window like a Planor hiding region.
/// Rounded-corner regions (few px corner notches) are ignored: they never clip a full edge or more
/// than 40 px at the top. Parked windows and marked windows are ignored.
pub(crate) fn detect_unmarked_damaged_region(id: isize) -> Option<UnmarkedDamagedRegion> {
    if crate::region::has_parked_region(id) || is_region_parked(id) {
        return None;
    }
    let test_window = {
        #[cfg(test)]
        {
            test_windows::is_detector_visible_for_test(id)
        }
        #[cfg(not(test))]
        {
            false
        }
    };
    unsafe {
        if !test_window && (IsWindowVisible(id as _) == 0 || IsIconic(id as _) != 0) {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            id as _,
            DWMWA_CLOAKED as _,
            (&mut cloaked as *mut u32).cast(),
            4,
        ) >= 0
            && cloaked != 0
        {
            return None;
        }
    }
    if planor_ui_class(&class_of(id)) {
        return None;
    }
    // Only browser/video-class windows ever receive a Planor hiding region; other app regions are
    // their own and never belong to Planor's detector or repair listing.
    if !paints_only_when_on_a_monitor(&class_of(id)) {
        return None;
    }
    let region = crate::region::current_window_region_rects(id)?;
    let mut r = RECT::default();
    if unsafe { GetWindowRect(id as _, &mut r) } == 0 {
        return None;
    }
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w <= 0 || h <= 0 {
        return None;
    }
    let uncovered = crate::region::region_uncovered(w, h, &region);
    if !unmarked_region_is_suspicious(w, h, &uncovered.0) {
        return None;
    }
    Some(UnmarkedDamagedRegion {
        hwnd: id,
        rects: region.0,
        uncovered: uncovered.0,
        window_rect: rect(r),
    })
}

fn rect_list_text(rects: &[(i32, i32, i32, i32)]) -> String {
    format!(
        "[{}]",
        rects
            .iter()
            .map(|(l, t, r, b)| format!("({l},{t},{r},{b})"))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

static DAMAGED_REGION_SEEN: OnceLock<std::sync::Mutex<std::collections::HashSet<isize>>> =
    OnceLock::new();

#[cfg(test)]
pub(crate) fn reset_damaged_region_seen_for_test() {
    if let Some(seen) = DAMAGED_REGION_SEEN.get() {
        seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Report one unmarked suspicious region once per HWND per daemon session: trace + exceptions row
/// + auto-flagger finding with the region rects in the detail. Never clears the region.
pub(crate) fn report_damaged_unmarked_region(id: isize, seq: i64) -> Option<UnmarkedDamagedRegion> {
    let info = detect_unmarked_damaged_region(id)?;
    {
        let seen = DAMAGED_REGION_SEEN
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        if !seen.lock().unwrap_or_else(|e| e.into_inner()).insert(id) {
            return Some(info);
        }
    }
    let proc_name = process_name(id);
    let class = class_of(id);
    let title = window_title(id);
    let pid = unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(id as _, &mut pid);
        pid
    };
    let rects_text = rect_list_text(&info.rects);
    let uncovered_text = rect_list_text(&info.uncovered);
    let detail = format!(
        "unmarked suspicious hiding region on hwnd={id:#x} pid={pid} process={proc_name} class={class} title={title:?} window={},{} {}x{} region_rects={rects_text} clipped_rects={uncovered_text} (not parked, no Planor marker)",
        info.window_rect.x, info.window_rect.y, info.window_rect.w, info.window_rect.h,
    );
    crate::diag::trace(format!("STALE_HIDING_REGION {detail}"));
    crate::db::record_error(
        "other",
        "win32::region::stale_unmarked_region",
        None,
        Some(id),
        None,
        format!("{detail}; run `planor repair-regions` to inspect and `--confirm` to clear"),
    );
    crate::flagger::emit_runtime_flag(
        "stale_hiding_region",
        "error",
        "geometry",
        seq,
        Some(id),
        None,
        Some(info.window_rect),
        detail,
    );
    Some(info)
}

/// Daemon-startup sweep of unmarked suspicious regions (bounded; report only, never clears).
pub(crate) fn report_damaged_unmarked_regions_at_startup() {
    if cfg!(test) {
        return;
    }
    let mut scanned = 0usize;
    for id in windows() {
        if scanned >= 256 {
            break;
        }
        scanned += 1;
        #[cfg(test)]
        if !test_windows::allow_test_desktop_read(id) {
            continue;
        }
        let _ = report_damaged_unmarked_region(id, 0);
    }
}

/// Place a repaired window inside the nearest monitor's work area at no more than its park
/// (current parked) size, so it stays visible once the hiding region is cleared.
pub(crate) fn repair_target_rect(park: Rect, monitors: &[(String, Rect, Rect)]) -> Option<Rect> {
    let (work, _bounds) = monitors
        .iter()
        .min_by_key(|m| crate::render::rect_dist_sq(park, m.2))
        .map(|m| (m.1, m.2))?;
    if work.w <= 0 || work.h <= 0 {
        return None;
    }
    let w = park.w.max(1).min(work.w);
    let h = park.h.max(1).min(work.h);
    let x = park.x.clamp(work.x, work.x + work.w - w);
    let y = park.y.clamp(work.y, work.y + work.h - h);
    Some(Rect { x, y, w, h })
}

fn restore_repair_geometry(id: isize, park: Rect) -> std::result::Result<Rect, String> {
    let monitors = monitors();
    let Some(target) = repair_target_rect(park, &monitors) else {
        return Err("no monitor available to place the window".into());
    };
    let flags = SWP_NOACTIVATE
        | SWP_NOZORDER
        | SWP_NOOWNERZORDER
        | if responds_within(id, 20) {
            0
        } else {
            // A hung window must not block the repair command; post the geometry request.
            SWP_ASYNCWINDOWPOS
        };
    if unsafe {
        SetWindowPos(
            id as _,
            null_mut(),
            target.x,
            target.y,
            target.w,
            target.h,
            flags,
        )
    } == 0
    {
        let e = io::Error::last_os_error();
        return Err(format!("could not restore window geometry: {e}"));
    }
    Ok(target)
}

const REPAIR_CLEAR_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Result of one `planor repair-regions` entry (listing or confirmed repair).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionRepairKind {
    /// Planor marker present on the window (legacy marker repair).
    Marked,
    /// Persisted `planor.db` ownership row proves the current region rects are Planor's.
    Recorded,
    /// Unmarked suspicious region with no ownership record (user confirmation only).
    Unrecorded,
}

#[derive(Clone, Debug)]
pub(crate) struct RegionRepairOutcome {
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub class: String,
    pub title: String,
    /// Marker belongs to a still-running Planor daemon: skipped by repair, marked in listings.
    pub live: bool,
    pub cleared: bool,
    pub detail: String,
    pub kind: RegionRepairKind,
    pub rects: Vec<(i32, i32, i32, i32)>,
}
impl RegionRepairOutcome {
    pub(crate) fn line(&self, confirm: bool) -> String {
        let head = format!(
            "hwnd={:#x} pid={} process={} class={} title={:?}",
            self.hwnd, self.pid, self.process, self.class, self.title
        );
        let rects = rect_list_text(&self.rects);
        match self.kind {
            RegionRepairKind::Marked => {
                if self.live {
                    format!(
                        "SKIPPED live marker (belongs to a running Planor daemon): {head} {}",
                        self.detail
                    )
                } else if !confirm {
                    format!(
                        "would clear hiding region + marker, then place visible: {head} {}",
                        self.detail
                    )
                } else if self.cleared {
                    format!("cleared hiding region + marker: {head} {}", self.detail)
                } else {
                    format!("NOT cleared: {head} {}", self.detail)
                }
            }
            RegionRepairKind::Recorded => {
                if !confirm {
                    format!(
                        "would clear recorded Planor hiding region rects={rects} (matches planor.db ownership record; placement unchanged): {head} {}",
                        self.detail
                    )
                } else if self.cleared {
                    format!(
                        "cleared recorded Planor hiding region rects={rects}: {head} {}",
                        self.detail
                    )
                } else {
                    format!("NOT cleared: {head} rects={rects} {}", self.detail)
                }
            }
            RegionRepairKind::Unrecorded => {
                if !confirm {
                    format!(
                        "would clear UNRECORDED suspicious hiding region rects={rects} (no ownership record; needs --confirm): {head} {}",
                        self.detail
                    )
                } else if self.cleared {
                    format!(
                        "cleared UNRECORDED suspicious hiding region rects={rects}: {head} {}",
                        self.detail
                    )
                } else {
                    format!("NOT cleared: {head} rects={rects} {}", self.detail)
                }
            }
        }
    }
}

/// List or (with `confirm`) repair one marked window. Without confirm nothing is changed. With confirm
/// the window geometry is restored first (size no larger than its park size, inside the monitor work
/// area), then the hiding region and marker are cleared on the off-thread region worker with a bounded
/// timeout; a hung app is never waited on indefinitely.
pub(crate) fn repair_marked_window(confirm: bool, info: &MarkedWindowInfo) -> RegionRepairOutcome {
    let mut out = RegionRepairOutcome {
        hwnd: info.hwnd,
        pid: info.pid,
        process: info.process.clone(),
        class: info.class.clone(),
        title: info.title.clone(),
        live: false,
        cleared: false,
        detail: String::new(),
        kind: RegionRepairKind::Marked,
        rects: Vec::new(),
    };
    let live =
        crate::region::has_parked_region(info.hwnd) && crate::region::marker_owner_alive(info.hwnd);
    out.live = live;
    if !confirm {
        let rect = info
            .rect
            .map(|r| format!("current rect={},{} {}x{}", r.x, r.y, r.w, r.h))
            .unwrap_or_else(|| "current rect=? (window gone)".into());
        out.detail = if live {
            format!("live Planor daemon marker (--confirm would skip it); {rect}")
        } else {
            rect
        };
        return out;
    }
    if !crate::region::has_parked_region(info.hwnd) {
        out.detail = "window is no longer marked; nothing cleared".into();
        return out;
    }
    if live {
        out.detail = "marker belongs to a running Planor daemon; skipped".into();
        return out;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(info.hwnd as HWND, &mut r) } == 0 {
        out.detail = format!("window is gone: {}", io::Error::last_os_error());
        return out;
    }
    let target = match restore_repair_geometry(info.hwnd, rect(r)) {
        Ok(t) => t,
        Err(e) => {
            out.detail = e;
            return out;
        }
    };
    let confirmed = match crate::region::request_repair_clear(info.hwnd, true) {
        Some(ticket) => crate::region::wait_clear(ticket, REPAIR_CLEAR_TIMEOUT),
        None => false,
    };
    let cleared = confirmed && !crate::region::has_parked_region(info.hwnd);
    out.cleared = cleared;
    out.detail = if cleared {
        format!(
            "placed at {},{} {}x{} (no larger than park size)",
            target.x, target.y, target.w, target.h
        )
    } else if confirmed {
        "region clear confirmed but the marker is still present".into()
    } else {
        format!(
            "region clear was not confirmed within {} ms (window may be hung); marker kept",
            REPAIR_CLEAR_TIMEOUT.as_millis()
        )
    };
    out
}

/// List or repair every marked window plus recorded/unrecorded suspicious regions. Runs locally in
/// the CLI process, never through the daemon.
/// List or (with `confirm`) repair one persisted ownership row.
pub(crate) fn repair_recorded_row(
    confirm: bool,
    row: &crate::db::RegionOwnershipRow,
) -> RegionRepairOutcome {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(row.hwnd as _, &mut pid) };
    let recorded = crate::region::RegionRects::from_rects(row.rects.iter().copied());
    let mut out = RegionRepairOutcome {
        hwnd: row.hwnd,
        pid,
        process: process_name(row.hwnd),
        class: class_of(row.hwnd),
        title: window_title(row.hwnd),
        live: false,
        cleared: false,
        detail: String::new(),
        kind: RegionRepairKind::Recorded,
        rects: recorded.0.clone(),
    };
    let identity_ok =
        crate::region::window_identity_for_repair(row.hwnd).is_some_and(|(p, created)| {
            p == row.pid && (row.process_created == 0 || created == row.process_created)
        });
    if !identity_ok {
        out.detail = "window gone or identity changed (stale record; region untouched)".into();
        if confirm {
            let _ = crate::db::region_ownership_delete(row.hwnd);
            out.cleared = true;
            out.detail =
                "deleted stale ownership record (window gone or identity changed; region untouched)"
                    .into();
        }
        return out;
    }
    match crate::region::current_window_region_rects(row.hwnd) {
        None => {
            out.detail = "recorded region is already gone".into();
            if confirm {
                let _ = crate::db::region_ownership_set_state(
                    row.hwnd,
                    crate::db::REGION_STATE_CLEARED,
                );
                out.cleared = true;
            }
        }
        Some(cur) if cur == recorded => {
            if !confirm {
                out.detail = "current window region equals the recorded rects".into();
            } else if crate::region::clear_user_confirmed_unmarked_region(row.hwnd, &recorded) {
                out.cleared = true;
                out.detail = "window placement unchanged".into();
            } else {
                out.detail = "region changed before confirmation; nothing cleared".into();
            }
        }
        Some(cur) => {
            out.rects = cur.0.clone();
            out.detail = format!(
                "app changed the region (recorded rects={} vs current rects={}); region kept",
                rect_list_text(&recorded.0),
                rect_list_text(&cur.0)
            );
            if confirm {
                let _ = crate::db::region_ownership_delete(row.hwnd);
                out.detail.push_str("; stale record deleted");
            }
        }
    }
    out
}

/// List or (with `confirm`) clear one unmarked suspicious region that has no ownership record.
pub(crate) fn repair_unrecorded_damaged(
    confirm: bool,
    info: &UnmarkedDamagedRegion,
) -> RegionRepairOutcome {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(info.hwnd as _, &mut pid) };
    let mut out = RegionRepairOutcome {
        hwnd: info.hwnd,
        pid,
        process: process_name(info.hwnd),
        class: class_of(info.hwnd),
        title: window_title(info.hwnd),
        live: false,
        cleared: false,
        detail: format!(
            "window={},{} {}x{} clipped_rects={}",
            info.window_rect.x,
            info.window_rect.y,
            info.window_rect.w,
            info.window_rect.h,
            rect_list_text(&info.uncovered)
        ),
        kind: RegionRepairKind::Unrecorded,
        rects: info.rects.clone(),
    };
    if confirm {
        let expected = crate::region::RegionRects::from_rects(info.rects.iter().copied());
        if crate::region::clear_user_confirmed_unmarked_region(info.hwnd, &expected) {
            out.cleared = true;
        } else {
            out.detail = format!(
                "{}; region changed before confirmation; nothing cleared",
                out.detail
            );
        }
    }
    out
}

pub(crate) fn repair_marked_regions(confirm: bool) -> Vec<RegionRepairOutcome> {
    let mut outcomes: Vec<RegionRepairOutcome> = marked_windows()
        .iter()
        .map(|info| repair_marked_window(confirm, info))
        .collect();
    let mut handled: std::collections::HashSet<isize> = outcomes.iter().map(|o| o.hwnd).collect();
    for row in crate::db::region_ownership_list().unwrap_or_default() {
        if row.state == crate::db::REGION_STATE_CLEARED || handled.contains(&row.hwnd) {
            continue;
        }
        if crate::region::has_parked_region(row.hwnd) {
            continue;
        }
        handled.insert(row.hwnd);
        outcomes.push(repair_recorded_row(confirm, &row));
    }
    for id in windows() {
        if handled.contains(&id) {
            continue;
        }
        #[cfg(test)]
        if !test_windows::allow_test_desktop_read(id) {
            continue;
        }
        let Some(info) = detect_unmarked_damaged_region(id) else {
            continue;
        };
        handled.insert(id);
        outcomes.push(repair_unrecorded_damaged(confirm, &info));
    }
    outcomes
}

/// Windows that stop painting once their rectangle touches no monitor (browsers and video players). By
/// default these are parked on their own monitor behind a hardened hiding region so they keep painting;
/// every other window keeps the plain far-away park. The hidden `PLANOR_REGION_PARK=0` opt-out parks every
/// window far away (parked browsers may then stop painting).
pub(crate) fn paints_only_when_on_a_monitor(class: &str) -> bool {
    class.starts_with("Chrome_WidgetWin")
        || class == "MozillaWindowClass"
        || class.starts_with("PlanorSentinelVideo")
}
/// The outer rectangle to hand to SetWindowPos for a placement of `id` at visible-frame `r`, or None when nothing
/// needs to move. Parking and unparking switch the window region here.
fn prepare_move(id: isize, r: Rect) -> Option<Rect> {
    prepare_move_inner(id, r)
}
fn prepare_move_for_place(id: isize, r: Rect) -> (Option<Rect>, bool) {
    let responsive = responds_within(id, 2);
    (prepare_move_inner(id, r), responsive)
}
fn prepare_move_inner(id: isize, r: Rect) -> Option<Rect> {
    unsafe {
        // First, so a changed monitor layout drops owned hiding regions before any border inset is measured.
        let areas = monitor_areas_cached();
        let bounds: Vec<Rect> = areas.iter().map(|m| m.bounds).collect();
        let r = fault_shift(r);
        // A marker left by a previous Planor process is NOT cleared automatically here: this process
        // has no ownership token for it. The startup sweep reports it and `planor repair-regions
        // --confirm` clears it. The default path never calls a region operation for any window.
        let mut outer = RECT::default();
        if GetWindowRect(id as _, &mut outer) == 0 {
            let removed = {
                let mut g = PARKED.lock().unwrap_or_else(|e| e.into_inner());
                g.iter().position(|p| p.0 == id).map(|i| g.swap_remove(i).1)
            };
            if let Some(p) = removed {
                // The window is gone (or its handle was reused): release the owned park token so
                // a new window with the same HWND is not blocked by stale ownership.
                if let Some(token) = p.region_seq {
                    queue_region_clear(id, token);
                }
            }
            return None;
        }
        let full = rect(outer);
        let actual = raw_frame(id).unwrap_or(full);
        let vis = frame(id).unwrap_or(full);
        let measured = (
            full.x - actual.x,
            full.y - actual.y,
            full.w - actual.w,
            full.h - actual.h,
        );
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(id as _);
        let delta = {
            let mut d = DELTAS.lock().unwrap_or_else(|e| e.into_inner());
            let at = d.iter().position(|x| x.0 == id);
            match at {
                // DWM reports collapsed frame bounds while a window region is set (and for a moment after): keep the last
                // non-zero insets, they are the window's real invisible borders.
                Some(i) if measured == (0, 0, 0, 0) && d[i].1 != (0, 0, 0, 0) && d[i].2 => {
                    // Rescale for a window that moved to a monitor of another DPI, and keep the stored insets current
                    // so `frame` compensates collapsed DWM bounds with the same values.
                    let old = d[i].1;
                    let scaled = rescaled_insets(old, d[i].3.max(1), dpi.max(1));
                    d[i].1 = scaled;
                    d[i].3 = dpi;
                    scaled
                }
                Some(i) => {
                    d[i].1 = measured;
                    d[i].2 = false;
                    d[i].3 = dpi;
                    measured
                }
                None => {
                    d.push((id, measured, false, dpi));
                    measured
                }
            }
        };
        let settling = TOPO_CHANGED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(8));
        // Region parking is ON by default for browser/video-class windows; `PLANOR_REGION_PARK=0`
        // forces far-away parking for every window and makes zero region requests. The preflight
        // probe checks responsiveness, unmarked/foreign regions and marker/hash ownership before
        // choosing the on-monitor 1 px park; a window that is hung or owns an app/legacy region
        // parks far away instead.
        let candidate = if region_park_enabled()
            && !settling
            && !areas.is_empty()
            && r.x >= park_threshold(&bounds)
            && paints_only_when_on_a_monitor(&class_of(id))
        {
            physical_park_rect(r, &areas)
        } else {
            None
        };
        let selected = candidate.map(|phys| {
            let outer_at = Rect {
                x: phys.x + delta.0,
                y: phys.y + delta.1,
                w: phys.w + delta.2,
                h: phys.h + delta.3,
            };
            let shape = crate::region::RegionShape {
                outer: outer_at,
                bounds: bounds.clone(),
            };
            // An already active park of the same shape skips the placement preflight entirely: the
            // coordinator may have an install/clear in flight for this HWND (workers own property
            // work). A fresh/preflight decision is read-only and non-blocking.
            let existing_active = PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|p| p.0 == id)
                .is_some_and(|p| {
                    p.1.region_shape.as_ref() == Some(&shape)
                        && p.1
                            .region_seq
                            .is_some_and(|token| crate::region::park_active(id, token, &shape))
                });
            // While the coordinator has a queued/running operation for this HWND, keep the
            // on-monitor park instead of sending the window far away (which would stop a browser
            // painting). The new request is coalesced by the coordinator and re-evaluated when the
            // current operation completes.
            if existing_active
                || crate::region::coordinator_busy(id)
                || crate::region::can_region_park(id)
            {
                Some((phys, shape))
            } else {
                None
            }
        });
        let selected = selected.flatten();
        let parking = selected.is_some();
        let target = match selected {
            Some((phys, shape)) => {
                // The hiding region is installed asynchronously by the region worker: SetWindowRgn
                // sends a cross-thread message and blocked the daemon ~120 ms on a starting browser
                // (#185), and the 2 ms responsiveness probe cannot guarantee a later call will not
                // block on a hung window. Placement never waits for the region or its worker. The
                // physical park rect is still offscreen (behind the work-area edge/taskbar).
                if let Some(x) = DELTAS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter_mut()
                    .find(|x| x.0 == id)
                {
                    x.2 = true;
                }
                {
                    let mut g = PARKED.lock().unwrap_or_else(|e| e.into_inner());
                    let reused = g.iter().find(|p| p.0 == id).and_then(|p| {
                        let token = p.1.region_seq?;
                        (p.1.region_shape.as_ref() == Some(&shape)
                            && crate::region::park_active(id, token, &shape))
                        .then_some(token)
                    });
                    let token = reused.unwrap_or_else(crate::region::next_region_token);
                    let entry = ParkedWin {
                        delta,
                        since: std::time::Instant::now(),
                        logical: r,
                        physical: phys,
                        region_seq: Some(token),
                        region_shape: Some(shape.clone()),
                    };
                    match g.iter().position(|p| p.0 == id) {
                        Some(i) => g[i].1 = entry,
                        None => g.push((id, entry)),
                    }
                    if reused.is_none() {
                        // Register the park token while PARKED is still locked so an unpark that
                        // removes this entry cannot queue a clear before the coordinator knows the
                        // token. request_install never waits on a region syscall.
                        crate::region::request_install(id, token, shape);
                    }
                }
                phys
            }
            None => {
                unpark(id);
                r
            }
        };
        if r == vis && !(parking && actual != target && (actual.x - target.x).abs() > 2) {
            return None;
        }
        Some(Rect {
            x: target.x + delta.0,
            y: target.y + delta.1,
            w: target.w + delta.2,
            h: target.h + delta.3,
        })
    }
}
/// Record a failed window move into `exceptions`. A window that has already gone (`ERROR_INVALID_WINDOW_HANDLE`, normal
/// while windows close mid-animation) is not recorded. An access-denied refusal of a higher-integrity window becomes
/// `uipi_denied`, any other Win32 error `win32_error`; `db::record_error` deduplicates repeats inside its window.
pub(crate) fn record_place_error(
    hwnd: Option<isize>,
    err: &(dyn std::error::Error + 'static),
    what: &str,
) {
    let code = err
        .downcast_ref::<io::Error>()
        .and_then(|e| e.raw_os_error())
        .map(i64::from)
        .or_else(|| {
            err.downcast_ref::<windows::core::Error>()
                .map(|e| e.code().0 as i64)
        });
    if code == Some(windows_sys::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE as i64) {
        return;
    }
    crate::db::record_error(
        crate::db::win32_error_kind(code),
        "win32::place",
        code,
        hwnd,
        None,
        format!("{what}: {err}"),
    );
}
pub fn place_async(items: &[(isize, Rect)]) {
    let _ = place_async_checked(items);
}
/// Injected fault `offset` (test mode only): every on-screen placement lands 1 px right of the plan.
fn fault_shift(r: Rect) -> Rect {
    if crate::fault::is(crate::fault::Fault::Offset) && r.x < 20_000 {
        Rect { x: r.x + 1, ..r }
    } else {
        r
    }
}
pub fn place_async_checked(items: &[(isize, Rect)]) -> Result<()> {
    place_batch_continue(items, |id, r| unsafe {
        let Some(m) = prepare_move(id, r) else {
            return Ok(());
        };
        if SetWindowPos(
            id as _,
            null_mut(),
            m.x,
            m.y,
            m.w,
            m.h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
        ) == 0
        {
            let e = io::Error::last_os_error();
            record_place_error(Some(id), &e, "SetWindowPos (async move/park) failed");
            return Err(e.into());
        }
        Ok(())
    })
}
pub fn place(items: &[(isize, Rect)]) -> Result<()> {
    unsafe {
        let _span = crate::perf::SpanGuard::new(crate::perf::SpanKind::Win32Place);
        // A starting app (Firefox) can show its window for hundreds of ms before its message loop pumps.
        // DeferWindowPos/EndDeferWindowPos, SetWindowRgn and SetWindowPos all wait on that thread, so a
        // synchronous placement blocked the daemon 120-350 ms and left the unpainted native frame visible
        // (#185). Windows that do not answer a WM_NULL promptly get the async placement instead; their
        // park region is skipped until they pump (see prepare_move_inner).
        let mut sync_moves = Vec::new();
        let mut async_moves = Vec::new();
        for &(id, r) in items {
            let (m, responsive) = prepare_move_for_place(id, r);
            let Some(m) = m else { continue };
            if responsive {
                sync_moves.push((id, m));
            } else {
                async_moves.push((id, m));
            }
        }
        if !async_moves.is_empty() {
            crate::diag::trace(format!(
                "PLACE_ASYNC {} starting-app window(s) did not answer WM_NULL; placed without blocking",
                async_moves.len()
            ));
        }
        for (id, mr) in async_moves {
            if SetWindowPos(
                id as _,
                null_mut(),
                mr.x,
                mr.y,
                mr.w,
                mr.h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            ) == 0
            {
                let e = io::Error::last_os_error();
                record_place_error(Some(id), &e, "SetWindowPos (non-blocking move) failed");
                return Err(e.into());
            }
        }
        if sync_moves.is_empty() {
            return Ok(());
        }
        let mut batch = BeginDeferWindowPos(sync_moves.len() as _);
        for (id, mr) in sync_moves {
            batch = DeferWindowPos(
                batch,
                id as _,
                null_mut(),
                mr.x,
                mr.y,
                mr.w,
                mr.h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            if batch.is_null() {
                return Err(io::Error::last_os_error().into());
            }
        }
        if EndDeferWindowPos(batch) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

/// RAII guard for 1 ms Windows scheduler timer resolution during active high-refresh motion.
pub struct HighResTimer(bool);

impl HighResTimer {
    pub fn acquire() -> Self {
        Self(unsafe { timeBeginPeriod(1) == 0 })
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

pub fn max_monitor_refresh_hz() -> f64 {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, l: isize) -> i32 {
        unsafe {
            let best = &mut *(l as *mut f64);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut info.monitorInfo) != 0 {
                let mut mode = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
                    != 0
                    && let Some(hz) = planor::pacing::clamp_hz(mode.dmDisplayFrequency as f64)
                {
                    *best = (*best).max(hz);
                }
            }
            1
        }
    }
    let mut best = 0.0f64;
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(cb), &mut best as *mut f64 as isize) };
    if best > 0.0 {
        best
    } else {
        planor::pacing::DEFAULT_REFRESH_HZ
    }
}

/// DWM composition counters for the observation stream: (frame, refresh, last compose QPC µs, frames missed,
/// frames dropped). `None` when DWM refuses the query.
pub fn dwm_frame_counters() -> Option<(u64, u64, i64, u64, u64)> {
    unsafe {
        let mut t = DWM_TIMING_INFO {
            cbSize: size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        if DwmGetCompositionTimingInfo(null_mut(), &mut t) < 0 {
            return None;
        }
        let f = crate::perf::qpc_frequency().max(1) as i128;
        let compose_us = (t.qpcCompose as i128 * 1_000_000 / f) as i64;
        Some((
            t.cFrame,
            t.cRefresh,
            compose_us,
            t.cFramesMissed,
            t.cFramesDropped,
        ))
    }
}
pub fn dwm_refresh_period_us() -> Option<f64> {
    unsafe {
        let mut t = DWM_TIMING_INFO {
            cbSize: size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        if DwmGetCompositionTimingInfo(null_mut(), &mut t) < 0 {
            return None;
        }
        if t.qpcRefreshPeriod > 0 {
            let freq = crate::perf::qpc_frequency().max(1) as f64;
            let us = (t.qpcRefreshPeriod as f64 * 1_000_000.0) / freq;
            if us > 0.0 && planor::pacing::clamp_hz(1_000_000.0 / us).is_some() {
                return Some(us);
            }
        }
        if t.rateRefresh.uiDenominator != 0 {
            let hz = t.rateRefresh.uiNumerator as f64 / t.rateRefresh.uiDenominator as f64;
            if let Some(hz) = planor::pacing::clamp_hz(hz) {
                return Some(planor::pacing::period_us(hz));
            }
        }
        None
    }
}

/// Windows of these classes are never managed: sentinel and video test windows of isolated test runs (when this is
/// the user's real daemon; a real daemon tiled the scn_video test video window into its own strip and the pixel
/// checks failed) and Explorer's copy / move progress dialog, which floats. Planor's own settings window is tiled
/// like any app (owner decision 2026-12-14, Win+W note #1).
pub fn never_tiled_class(class: &str, real_daemon: bool) -> bool {
    matches!(class, "OperationStatusWindow")
        || (real_daemon && (class.starts_with("PlanorSentinel") || class == "PlanorVideoTest"))
}

#[cfg(test)]
mod class_tests {
    use super::{is_overlay_occluder_class, never_tiled_class, place_batch_continue};
    use planor::Rect;

    #[test]
    fn settings_window_is_tiled_while_the_copy_dialog_floats_and_sentinels_belong_to_their_test_daemon()
     {
        assert!(!never_tiled_class("PlanorSettings", true));
        assert!(!never_tiled_class("PlanorSettings", false));
        assert!(never_tiled_class("PlanorSentinel_p42", true));
        assert!(
            !never_tiled_class("PlanorSentinel_p42", false),
            "an isolated test daemon manages its own sentinels"
        );
        assert!(
            never_tiled_class("PlanorVideoTest", true),
            "the user's real daemon must not tile a test run's video window"
        );
        assert!(
            !never_tiled_class("PlanorVideoTest", false),
            "an isolated test daemon manages its own video window (its tile rule matches the class)"
        );
        assert!(
            never_tiled_class("OperationStatusWindow", true),
            "the file copy progress dialog floats"
        );
        assert!(!never_tiled_class("Notepad", true));
    }

    #[test]
    fn place_batch_continue_attempts_all_items_and_returns_first_error() {
        let items = vec![
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
            (
                2,
                Rect {
                    x: 100,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
            (
                3,
                Rect {
                    x: 200,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
        ];
        let mut attempted = Vec::new();
        let res = place_batch_continue(&items, |id, _| {
            attempted.push(id);
            if id == 2 {
                Err("access denied on 2".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(
            attempted,
            vec![1, 2, 3],
            "all items must be attempted after middle failure"
        );
        assert_eq!(res.unwrap_err().to_string(), "access denied on 2");

        // All-succeed case returns Ok(()).
        let mut ok_attempted = Vec::new();
        let ok_res = place_batch_continue(&items, |id, _| {
            ok_attempted.push(id);
            Ok(())
        });
        assert!(ok_res.is_ok());
        assert_eq!(ok_attempted, vec![1, 2, 3]);
    }

    #[test]
    fn overlay_occluder_classes_cover_system_flyouts_and_planor_ui() {
        assert!(is_overlay_occluder_class("Windows.UI.Core.CoreWindow"));
        assert!(is_overlay_occluder_class("XamlExplorerHostIslandWindow"));
        assert!(is_overlay_occluder_class(
            "TopLevelWindowForOverflowXamlIsland"
        ));
        assert!(is_overlay_occluder_class("Planor.Note"));
        assert!(is_overlay_occluder_class("PlanorSettings"));
        assert!(is_overlay_occluder_class("Planor.Guide"));
        assert!(!is_overlay_occluder_class("Planor.Composition"));
        assert!(!is_overlay_occluder_class("Shell_TrayWnd"));
        assert!(!is_overlay_occluder_class("Progman"));
        assert!(!is_overlay_occluder_class("WorkerW"));
        assert!(!is_overlay_occluder_class("Notepad"));
        assert!(
            is_overlay_occluder_class("Planor.GestureGuide"),
            "the real gesture guide class"
        );
    }

    #[test]
    fn topmost_occluders_are_floating_apps_not_shell_or_planor_or_click_through() {
        use super::topmost_overlay_occluder as occ;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        };
        // Browser Picture-in-Picture and an ordinary always-on-top app (not filling a monitor).
        assert!(occ(
            "Chrome_WidgetWin_1",
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            false
        ));
        assert!(occ("MozillaDialogClass", WS_EX_TOPMOST, false));
        assert!(occ("Notepad", WS_EX_TOPMOST, false));
        // Not topmost: not this rule's business.
        assert!(!occ("Chrome_WidgetWin_1", WS_EX_TOOLWINDOW, false));
        // Shell surfaces (Shell_SecondaryTrayWnd really is WS_EX_TOPMOST | WS_EX_TOOLWINDOW).
        for shell in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "Progman",
            "WorkerW",
        ] {
            assert!(
                !occ(shell, WS_EX_TOPMOST | WS_EX_TOOLWINDOW, false),
                "{shell}"
            );
        }
        // Planor's own overlay host: topmost, monitor-sized, layered, click-through. Holing it would
        // hide every border on the monitor.
        let host =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        assert!(!occ("Planor.Composition", host, false));
        assert!(!occ("Planor.Composition", WS_EX_TOPMOST, false));
        assert!(!occ("PlanorOverlay", WS_EX_TOPMOST, false));
        // A click-through HUD (game/recording overlay) from another app.
        assert!(!occ("CEF-OSC-WIDGET", host, false));
        // (#102 review) Tooltips: transient hover popups, holing them flickers the overlay.
        assert!(!occ(
            "tooltips_class32",
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            false
        ));
        assert!(
            !occ("TOOLTIPS_CLASS32", WS_EX_TOPMOST, false),
            "class match is case-insensitive"
        );
        // (#102 review) Monitor-filling topmost windows (borderless fullscreen games, the Snipping
        // Tool full-screen frame): holing them would blank the overlay for the whole monitor.
        assert!(
            !occ("Chrome_WidgetWin_1", WS_EX_TOPMOST, true),
            "fullscreen borderless game"
        );
        assert!(
            !occ("Screen Sketch", WS_EX_TOPMOST | WS_EX_TOOLWINDOW, true),
            "Snipping Tool fullscreen"
        );
        // A floating PiP that happens to be large but does not fill the monitor still holes.
        assert!(occ(
            "Chrome_WidgetWin_1",
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            false
        ));
    }
}
#[cfg(test)]
mod move_capture_tests {
    use super::*;
    #[test]
    fn a_move_swallows_plain_typing_but_not_chords_or_escape() {
        assert!(move_swallows_key(true, 0x41, false));
        assert!(!move_swallows_key(true, 0x41, true));
        assert!(!move_swallows_key(true, 0x1B, false));
        assert!(!move_swallows_key(false, 0x41, false));
    }
    #[test]
    fn a_move_swallows_wheel_and_right_button_but_not_middle_or_idle() {
        assert!(move_swallows(true, WM_MOUSEWHEEL));
        assert!(move_swallows(true, WM_RBUTTONDOWN));
        assert!(
            !move_swallows(true, WM_MBUTTONDOWN),
            "middle drives group mode"
        );
        assert!(
            !move_swallows(true, WM_LBUTTONUP),
            "the drop must still arrive"
        );
        assert!(!move_swallows(false, WM_MOUSEWHEEL));
    }
}

#[cfg(test)]
mod collapsed_frame_tests {
    use super::*;
    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    #[test]
    fn collapsed_dwm_bounds_are_restored_to_the_visible_frame() {
        // Portrait Chrome tile target (-1440,-1859,1440,1253): DWM returns the outer rect (-1447,-1859,1454,1260),
        // which looks 14 px wider and 7 px taller than requested and fed the reject/shrink feedback loop.
        let raw = r(-1447, -1859, 1454, 1260);
        let outer = raw;
        let visible = collapsed_frame_visible(raw, outer, (-7, 0, 14, 7), true);
        assert_eq!(visible, r(-1440, -1859, 1440, 1253));
        assert_eq!(
            collapsed_frame_visible(raw, outer, (-7, 0, 14, 7), false),
            raw,
            "without a park/clear reason the raw frame is trusted"
        );
        let visible_frame = r(-1440, -1859, 1440, 1253);
        assert_eq!(
            collapsed_frame_visible(visible_frame, outer, (-7, 0, 14, 7), true),
            visible_frame,
            "an already visible frame is never adjusted again"
        );
    }
    #[test]
    fn collapsed_insets_are_rescaled_across_dpi_and_match_the_outer_delta() {
        let delta = (-7, 0, 14, 7);
        assert_eq!(rescaled_insets(delta, 96, 96), delta);
        assert_eq!(rescaled_insets(delta, 96, 120), (-8, 0, 17, 8));
        let raw = r(100, 200, 1000, 800);
        let _ = r(0, 0, 0, 0);
        assert_ne!(raw, r(0, 0, 0, 0));
    }
}

#[cfg(test)]
mod park_tests {
    use super::*;
    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    fn area(bounds: Rect, work: Rect) -> MonitorArea {
        MonitorArea { work, bounds }
    }
    fn auto(bounds: Rect) -> MonitorArea {
        MonitorArea {
            work: bounds,
            bounds,
        }
    }
    fn touch(c: Rect, b: &Rect) -> bool {
        c.x < b.x + b.w && c.x + c.w > b.x && c.y < b.y + b.h && c.y + c.h > b.y
    }
    #[test]
    fn a_parked_window_overlaps_only_its_own_monitor_by_one_pixel() {
        let m = vec![auto(r(0, 0, 1920, 1080)), auto(r(0, -1080, 1920, 1080))];
        let p = physical_park_rect(r(2944, -1080, 957, 1032), &m).expect("a free edge exists");
        assert_eq!((p.w, p.h), (957, 1032), "no resize on park");
        assert!(
            touch(p, &m[1].bounds),
            "touches its own monitor so the app keeps painting"
        );
        assert!(
            !touch(p, &m[0].bounds),
            "and no other monitor (no DPI change)"
        );
        let sw = (p.x + p.w).min(m[1].bounds.x + m[1].bounds.w) - p.x.max(m[1].bounds.x);
        let sh = (p.y + p.h).min(m[1].bounds.y + m[1].bounds.h) - p.y.max(m[1].bounds.y);
        assert!(sw == 1 || sh == 1, "a 1 px strip only: {sw}x{sh}");
    }
    #[test]
    fn a_window_with_no_free_edge_falls_back_to_the_far_park() {
        let m = vec![
            auto(r(0, 0, 100, 100)),
            auto(r(100, 0, 100, 100)),
            auto(r(0, 100, 100, 100)),
            auto(r(-100, 0, 100, 100)),
            auto(r(0, -100, 100, 100)),
        ];
        assert!(physical_park_rect(r(10, 10, 50, 50), &m).is_none());
    }
    #[test]
    fn a_parked_window_prefers_a_horizontal_edge() {
        // The owner's rig (auto-hide/no taskbar inset here, so work == monitor bounds): primary 1920x1200 at 0,0
        // with a monitor above it and a portrait one on its left, so the primary's right and bottom edges are free.
        // Live (scn_video::edge_keeps_painting_while_parked) Edge stopped painting at the right edge in about 1 run
        // in 6 to 10 (also with a 4 px strip), and painted again at once when moved to the bottom edge. Park on the
        // bottom or top edge first.
        let m = vec![
            auto(r(0, 0, 1920, 1200)),
            auto(r(0, -1440, 2560, 1440)),
            auto(r(-1440, -1859, 1440, 2560)),
        ];
        let p = physical_park_rect(r(3584, 1712, 957, 1140), &m).expect("a free edge exists");
        assert_eq!(
            (p.x, p.y),
            (0, 1200 - 1),
            "the bottom edge of its own monitor, not the right edge: {p:?}"
        );
        assert!(!touch(p, &m[1].bounds) && !touch(p, &m[2].bounds));
    }
    #[test]
    fn each_monitor_of_the_rig_parks_on_its_own_free_edge() {
        // #132: a parked Edge at (2552,-1440,..) looked like the wrong monitor, but its strip lived on the top monitor
        // (expected rects at y=-1440 in that run). Every window must park touching only the monitor its logical park
        // rectangle belongs to, on each monitor of the owner's rig.
        let m = vec![
            auto(r(0, 0, 1920, 1200)),
            auto(r(0, -1440, 2560, 1440)),
            auto(r(-1440, -1859, 1440, 2560)),
        ];
        let bounds: Vec<Rect> = m.iter().map(|m| m.bounds).collect();
        // The daemon's logical park rect for a tile of each monitor: x = park column, y from park_y_for_monitor.
        for (i, mon) in m.iter().enumerate() {
            let y = crate::render::park_y_for_monitor(3584, mon.bounds, mon.bounds, &bounds);
            let logical = r(3584, y, 957.min(mon.bounds.w), 1140.min(mon.bounds.h));
            let p = physical_park_rect(logical, &m)
                .unwrap_or_else(|| panic!("monitor {i} has a free edge"));
            assert!(
                touch(p, &mon.bounds),
                "monitor {i}: parks on its own monitor: {p:?}"
            );
            for (j, other) in m.iter().enumerate() {
                if j != i {
                    assert!(
                        !touch(p, &other.bounds),
                        "monitor {i}: touches monitor {j}: {p:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn the_park_threshold_matches_the_daemon_park_column() {
        let m = vec![r(0, 0, 1920, 1080)];
        assert_eq!(park_threshold(&m), 1920 + 1024 - 2);
    }

    #[test]
    fn taskbar_on_bottom_parks_on_the_work_area_bottom_edge() {
        let bounds = r(0, 0, 1920, 1080);
        let work = r(0, 0, 1920, 1020);
        let m = vec![area(bounds, work)];
        let p = physical_park_rect(r(2942, 0, 957, 1000), &m).expect("a free edge exists");
        assert_eq!(p, r(0, 1020 - 1, 957, 1000));
        assert_eq!(p.y, work.y + work.h - 1);
        assert!(p.y < bounds.y + bounds.h - 1, "not the monitor edge: {p:?}");
    }

    #[test]
    fn exact_measured_case_1920x1200_work_1920x1140_parks_at_y_1139() {
        let bounds = r(0, 0, 1920, 1200);
        let work = r(0, 0, 1920, 1140);
        let p = physical_park_rect(r(2942, 0, 957, 1140), &[area(bounds, work)])
            .expect("the work-area bottom edge is free");
        assert_eq!(p, r(0, 1139, 957, 1140));
        assert_eq!(p.y, work.y + work.h - 1);
        assert_ne!(
            p.y,
            bounds.y + bounds.h - 1,
            "not behind the bottom taskbar"
        );
    }

    #[test]
    fn taskbar_on_top_parks_on_the_top_work_edge_when_the_bottom_is_blocked() {
        let bounds = r(0, 0, 1920, 1200);
        let work = r(0, 40, 1920, 1160);
        let below = r(0, 1200, 1920, 1080);
        let m = vec![area(bounds, work), auto(below)];
        let logical = r(2942, 0, 957, 500);
        let p = physical_park_rect(logical, &m).expect("the work-area top edge is free");
        assert_eq!(p, r(0, work.y + 1 - 500, 957, 500));
        assert_eq!(p.y + p.h, work.y + 1, "1 px strip below the top taskbar");
        assert_ne!(
            p.y,
            bounds.y + 1 - 500,
            "not the old monitor top edge behind the top taskbar"
        );
        assert!(!touch(p, &below), "does not touch the neighbour below");
    }

    #[test]
    fn taskbar_on_left_parks_at_the_work_area_left_edge() {
        let bounds = r(0, 0, 1920, 1200);
        let work = r(60, 0, 1860, 1200);
        let m = vec![area(bounds, work)];
        let p = physical_park_rect(r(2942, 0, 957, 500), &m).expect("the work-area bottom is free");
        assert_eq!(p, r(60, 1199, 957, 500));
        assert_eq!(p.x, work.x, "clears the left taskbar");
        assert_ne!(
            p.x, bounds.x,
            "not the old monitor left edge under the taskbar"
        );
    }

    #[test]
    fn taskbar_on_right_parks_at_the_work_area_right_edge_when_horizontal_edges_are_blocked() {
        let bounds = r(0, 0, 1920, 1200);
        let work = r(0, 0, 1860, 1200);
        let above = r(0, -1080, 1920, 1080);
        let below = r(0, 1200, 1920, 1080);
        let m = vec![area(bounds, work), auto(above), auto(below)];
        let p = physical_park_rect(r(2942, 100, 957, 1032), &m)
            .expect("the work-area right edge is free");
        assert_eq!(p, r(work.x + work.w - 1, 0, 957, 1032));
        assert_ne!(
            p.x,
            bounds.x + bounds.w - 1,
            "not the old monitor right edge under the right taskbar"
        );
        assert!(!touch(p, &above) && !touch(p, &below));
    }

    #[test]
    fn auto_hide_taskbar_work_equals_bounds_keeps_the_old_bounds_edge() {
        let bounds = r(0, 0, 1920, 1200);
        let work = bounds;
        let m = vec![area(bounds, work)];
        let p = physical_park_rect(r(2942, 0, 957, 640), &m).expect("a free edge exists");
        assert_eq!(p, r(0, bounds.y + bounds.h - 1, 957, 640));
    }

    #[test]
    fn two_monitors_side_by_side_use_each_monitors_work_area() {
        let left_bounds = r(0, 0, 1920, 1200);
        let left_work = r(0, 0, 1920, 1140);
        let right_bounds = r(1920, 0, 1920, 1200);
        let right_work = r(1920, 40, 1920, 1160);
        let m = vec![area(left_bounds, left_work), area(right_bounds, right_work)];
        let left = physical_park_rect(r(100, 0, 957, 1140), &m).expect("left edge free");
        assert_eq!(left, r(0, 1139, 957, 1140));
        assert!(touch(left, &left_bounds));
        assert!(
            !touch(left, &right_bounds),
            "left park touches no neighbour"
        );
        let right = physical_park_rect(r(2500, 0, 957, 1140), &m).expect("right edge free");
        assert_eq!(right, r(1920, 1199, 957, 1140));
        assert!(touch(right, &right_bounds));
        assert!(
            !touch(right, &left_bounds),
            "right park touches no neighbour"
        );
    }

    #[test]
    fn portrait_monitor_uses_its_work_area_edges() {
        let bounds = r(0, 0, 1080, 1920);
        let work = r(0, 0, 1080, 1860);
        let p = physical_park_rect(r(2104, 0, 900, 800), &[area(bounds, work)])
            .expect("the portrait work-area bottom is free");
        assert_eq!(p, r(0, 1859, 900, 800));
        assert!(touch(p, &bounds));
        assert_eq!(p.y, work.y + work.h - 1);
        let work_right_taskbar = r(0, 0, 1030, 1920);
        let p2 = physical_park_rect(r(2104, 0, 900, 800), &[area(bounds, work_right_taskbar)])
            .expect("the portrait work-area bottom is free");
        assert_eq!(p2, r(0, 1919, 900, 800));
        assert_eq!(p2.y, work_right_taskbar.y + work_right_taskbar.h - 1);
    }
}

#[cfg(test)]
mod park_class_tests {
    use super::paints_only_when_on_a_monitor as p;
    #[test]
    fn only_browsers_and_video_windows_park_on_a_monitor() {
        assert!(p("Chrome_WidgetWin_1"));
        assert!(p("MozillaWindowClass"));
        assert!(p("PlanorSentinelVideo_p12"));
        assert!(!p("Notepad"));
        assert!(!p("CabinetWClass"));
    }
}

#[cfg(test)]
pub(crate) mod test_windows {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Mutex, OnceLock};

    pub(crate) const UNIT_NO_DESKTOP_ENV: &str = "PLANOR_UNIT_NO_DESKTOP";
    pub(crate) const DESKTOP_GUARD_MARKER: &str = "PLANOR_UNIT_NO_DESKTOP_VIOLATION";
    pub(crate) const TEST_WINDOW_X: i32 = -32000;
    pub(crate) const TEST_WINDOW_Y: i32 = -32000;
    const SAFE_TEST_EX_STYLE: u32 = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;

    static TEST_HWNDS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();
    static GUARD_REPORT_SUPPRESSED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn test_hwnds() -> &'static Mutex<Vec<isize>> {
        TEST_HWNDS.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub(crate) fn unit_no_desktop() -> bool {
        std::env::var(UNIT_NO_DESKTOP_ENV).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    fn report_violation(message: &str) {
        if !GUARD_REPORT_SUPPRESSED.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("{DESKTOP_GUARD_MARKER}: {message}");
        }
    }

    struct SuppressGuardReport;

    impl SuppressGuardReport {
        fn new() -> Self {
            GUARD_REPORT_SUPPRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
            Self
        }
    }

    impl Drop for SuppressGuardReport {
        fn drop(&mut self) {
            GUARD_REPORT_SUPPRESSED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Parameters for a test-owned top-level window: always hidden (no WS_VISIBLE), off-screen
    /// (-32000,-32000), tool-window and non-activating, never topmost. A test that asks for a
    /// visible or topmost window is refused (and reported to the unit-tier scripts).
    pub(crate) fn safe_test_window_params(
        style: u32,
        ex_style: u32,
    ) -> std::result::Result<(u32, u32, i32, i32), String> {
        let unit_mode = unit_no_desktop();
        let mut problems = Vec::new();
        if style & WS_VISIBLE != 0 {
            problems.push(if unit_mode {
                "WS_VISIBLE under PLANOR_UNIT_NO_DESKTOP=1"
            } else {
                "WS_VISIBLE"
            });
        }
        if ex_style & WS_EX_TOPMOST != 0 {
            problems.push(if unit_mode {
                "WS_EX_TOPMOST under PLANOR_UNIT_NO_DESKTOP=1"
            } else {
                "WS_EX_TOPMOST"
            });
        }
        if !problems.is_empty() {
            let msg = format!("test window requested {}", problems.join(" and "));
            report_violation(&msg);
            return Err(msg);
        }
        let style = style & !WS_VISIBLE;
        let ex_style = (ex_style & !WS_EX_TOPMOST) | SAFE_TEST_EX_STYLE;
        Ok((style, ex_style, TEST_WINDOW_X, TEST_WINDOW_Y))
    }

    unsafe fn window_is_safe(
        hwnd: HWND,
        require_offscreen: bool,
    ) -> std::result::Result<(), String> {
        if hwnd.is_null() {
            return Err("null window handle".into());
        }
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        let mut problems = Vec::new();
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            problems.push("visible".to_string());
        }
        if ex & WS_EX_TOPMOST != 0 {
            problems.push("topmost".to_string());
        }
        if ex & SAFE_TEST_EX_STYLE != SAFE_TEST_EX_STYLE {
            problems.push(format!("ex-style {ex:#x} lacks tool/noactivate"));
        }
        if unsafe { GetForegroundWindow() } == hwnd {
            problems.push("foreground".to_string());
        }
        if require_offscreen {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r) } != 0 {
                let offscreen = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) }.is_null();
                if !offscreen || r.left > TEST_WINDOW_X + 100 {
                    problems.push(format!(
                        "not off-screen (rect {},{} {}x{})",
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top
                    ));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join(", "))
        }
    }

    /// Check a real test-created top-level window is hidden, non-activating, tool-window, not
    /// topmost and not foreground, then record it so test helpers can consult the registry.
    pub(crate) unsafe fn certify_test_window(
        hwnd: HWND,
        label: &str,
        require_offscreen: bool,
    ) -> std::result::Result<(), String> {
        if let Err(e) = unsafe { window_is_safe(hwnd, require_offscreen) } {
            let msg = format!("{label} created an unsafe test window: {e}");
            report_violation(&msg);
            return Err(msg);
        }
        let id = hwnd as isize;
        let mut g = test_hwnds().lock().unwrap_or_else(|e| e.into_inner());
        if !g.contains(&id) {
            g.push(id);
        }
        Ok(())
    }

    /// Create a real test window through the guarded path: hidden, off-screen, tool-window,
    /// non-activating and never topmost. Fails when a test requests a visible/topmost window.
    pub(crate) unsafe fn create_guarded_window(
        class: &str,
        title: &str,
        style: u32,
        ex_style: u32,
        width: i32,
        height: i32,
    ) -> std::result::Result<HWND, String> {
        let (style, ex_style, x, y) = safe_test_window_params(style, ex_style)?;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                wide(class).as_ptr(),
                wide(title).as_ptr(),
                style,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            let msg = format!(
                "CreateWindowExW failed for guarded test window {title:?}: {}",
                io::Error::last_os_error()
            );
            report_violation(&msg);
            return Err(msg);
        }
        if let Err(e) = unsafe { certify_test_window(hwnd, title, true) } {
            unsafe { DestroyWindow(hwnd) };
            return Err(e);
        }
        Ok(hwnd)
    }

    pub(crate) fn forget_test_window(id: isize) {
        test_hwnds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&h| h != id);
    }

    pub(crate) fn is_registered_test_window(id: isize) -> bool {
        test_hwnds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    #[cfg(test)]
    static DETECTOR_VISIBLE_IDS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();

    /// Test-only: let the hidden-region detector treat this one hidden test window as a visible
    /// managed tile (unit-tier windows must stay hidden and off-screen).
    #[cfg(test)]
    pub(crate) fn mark_detector_visible_for_test(id: isize) {
        let ids = DETECTOR_VISIBLE_IDS.get_or_init(|| Mutex::new(Vec::new()));
        let mut g = ids.lock().unwrap_or_else(|e| e.into_inner());
        if !g.contains(&id) {
            g.push(id);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_detector_visible_for_test(id: isize) -> bool {
        DETECTOR_VISIBLE_IDS
            .get()
            .map(|ids| ids.lock().unwrap_or_else(|e| e.into_inner()).contains(&id))
            .unwrap_or(false)
    }

    /// Unit-test-only enumeration filter: a test binary may only inspect windows its own test
    /// harness created (so `marked_windows` never probes the owner's real windows).
    pub(crate) fn allow_test_desktop_read(id: isize) -> bool {
        is_registered_test_window(id)
    }

    /// Verify a test window is still safe before it is destroyed; reports a guard marker if not.
    pub(crate) fn verify_test_window_safe(id: isize, label: &str) -> bool {
        unsafe {
            let hwnd = id as HWND;
            if IsWindow(hwnd) == 0 {
                return true;
            }
            match window_is_safe(hwnd, false) {
                Ok(()) => true,
                Err(e) => {
                    report_violation(&format!("{label} window {id:#x} became unsafe: {e}"));
                    false
                }
            }
        }
    }

    /// Real top-level window on a thread that pumps messages. Cross-thread Win32 calls
    /// (`SetWindowRgn`, `GetWindowRgn`, `SetWindowPlacement`) complete promptly on it, like an
    /// application's UI thread. Dropping it posts WM_QUIT and joins the thread.
    pub(crate) struct PumpWindow {
        pub id: isize,
        thread_id: u32,
        suspended: bool,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl PumpWindow {
        pub(crate) fn spawn(region: Option<(i32, i32, i32, i32)>) -> Self {
            Self::spawn_class(
                "STATIC",
                "planor-pump-region-test",
                (100, 100, 64, 64),
                region,
            )
        }

        pub(crate) fn spawn_class(
            class: &str,
            title: &str,
            rect: (i32, i32, i32, i32),
            region: Option<(i32, i32, i32, i32)>,
        ) -> Self {
            Self::spawn_ex(class, title, rect, region, WS_POPUP, 0, false)
        }

        /// A hidden test window whose owning thread runs with the UNAWARE DPI awareness context,
        /// simulating a DPI-virtualized target window (Region APIs convert/scale its coordinates).
        pub(crate) fn spawn_class_unaware(
            class: &str,
            title: &str,
            rect: (i32, i32, i32, i32),
            region: Option<(i32, i32, i32, i32)>,
        ) -> Self {
            Self::spawn_ex(class, title, rect, region, WS_POPUP, 0, true)
        }

        /// A hidden test window with a standard overlapped frame (invisible thick-frame borders
        /// give the same DWM frame insets as a browser window).
        pub(crate) fn spawn_framed(class: &str, title: &str, rect: (i32, i32, i32, i32)) -> Self {
            Self::spawn_ex(class, title, rect, None, WS_OVERLAPPEDWINDOW, 0, false)
        }

        pub(crate) fn spawn_ex(
            class: &str,
            title: &str,
            rect: (i32, i32, i32, i32),
            region: Option<(i32, i32, i32, i32)>,
            style: u32,
            ex_style: u32,
            unaware: bool,
        ) -> Self {
            let (ready_tx, ready_rx) = mpsc::channel::<(isize, u32, bool)>();
            let class = class.to_string();
            let title = title.to_string();
            let join = std::thread::spawn(move || unsafe {
                if unaware {
                    windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                        windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_UNAWARE,
                    );
                }
                if class != "STATIC" {
                    let class_w = wide(&class);
                    let wc = WNDCLASSW {
                        style: 0,
                        lpfnWndProc: Some(DefWindowProcW),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: GetModuleHandleW(null()),
                        hIcon: null_mut(),
                        hCursor: null_mut(),
                        hbrBackground: null_mut(),
                        lpszMenuName: null(),
                        lpszClassName: class_w.as_ptr(),
                    };
                    if RegisterClassW(&wc) == 0 {
                        assert_eq!(
                            GetLastError(),
                            ERROR_CLASS_ALREADY_EXISTS,
                            "register test window class {class}"
                        );
                    }
                }
                let (_, _, w, h) = rect;
                let hwnd = match create_guarded_window(&class, &title, style, ex_style, w, h) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = ready_tx.send((0, 0, false));
                        return;
                    }
                };
                let ok = !hwnd.is_null();
                let mut region_set = true;
                if ok && let Some((l, t, r, b)) = region {
                    let rgn = CreateRectRgn(l, t, r, b);
                    region_set = SetWindowRgn(hwnd, rgn, 0) != 0;
                }
                // Create the thread message queue before reporting ready so Drop can post WM_QUIT.
                let mut msg: MSG = std::mem::zeroed();
                if ok {
                    PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                }
                let _ = ready_tx.send((hwnd as isize, GetCurrentThreadId(), region_set));
                if !ok {
                    return;
                }
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                DestroyWindow(hwnd);
            });
            let (id, thread_id, region_set) = ready_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("pump window thread must report");
            assert!(id != 0 && region_set, "test pump window");
            Self {
                id,
                thread_id,
                suspended: false,
                join: Some(join),
            }
        }

        /// Suspend the pumping thread so the window stops answering cross-thread messages
        /// (reliably hung for bounded probes). Drop or `resume` restores it.
        pub(crate) fn suspend(&mut self) {
            if self.suspended {
                return;
            }
            unsafe {
                let h = windows_sys::Win32::System::Threading::OpenThread(
                    windows_sys::Win32::System::Threading::THREAD_SUSPEND_RESUME,
                    0,
                    self.thread_id,
                );
                assert!(!h.is_null(), "OpenThread for PumpWindow suspend");
                windows_sys::Win32::System::Threading::SuspendThread(h);
                windows_sys::Win32::Foundation::CloseHandle(h);
            }
            self.suspended = true;
        }

        pub(crate) fn resume(&mut self) {
            if !self.suspended {
                return;
            }
            unsafe {
                let h = windows_sys::Win32::System::Threading::OpenThread(
                    windows_sys::Win32::System::Threading::THREAD_SUSPEND_RESUME,
                    0,
                    self.thread_id,
                );
                if !h.is_null() {
                    windows_sys::Win32::System::Threading::ResumeThread(h);
                    windows_sys::Win32::Foundation::CloseHandle(h);
                }
            }
            self.suspended = false;
        }
    }

    impl Drop for PumpWindow {
        fn drop(&mut self) {
            self.resume();
            verify_test_window_safe(self.id, "PumpWindow");
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            forget_test_window(self.id);
        }
    }

    /// The guard's own checks: visible/topmost requests are refused, safe parameters are hidden,
    /// off-screen, tool-window and non-activating, and a real pump window passes the checks and
    /// is held in the registry until it is dropped.
    #[test]
    fn desktop_guard_refuses_visible_and_topmost_test_windows() {
        let _quiet = SuppressGuardReport::new();
        assert!(
            safe_test_window_params(WS_POPUP | WS_VISIBLE, 0)
                .unwrap_err()
                .contains("WS_VISIBLE"),
            "a visible test window must be refused"
        );
        assert!(
            safe_test_window_params(WS_POPUP, WS_EX_TOPMOST)
                .unwrap_err()
                .contains("WS_EX_TOPMOST"),
            "a topmost test window must be refused"
        );
        drop(_quiet);
        let (style, ex, x, y) = safe_test_window_params(WS_POPUP, 0).expect("safe params");
        assert_eq!(style & WS_VISIBLE, 0, "test windows are never visible");
        assert_eq!(ex & SAFE_TEST_EX_STYLE, SAFE_TEST_EX_STYLE);
        assert_eq!(ex & WS_EX_TOPMOST, 0);
        assert_eq!((x, y), (TEST_WINDOW_X, TEST_WINDOW_Y));

        let win = PumpWindow::spawn(None);
        assert!(
            is_registered_test_window(win.id),
            "a guarded test window is registered while alive"
        );
        assert!(
            verify_test_window_safe(win.id, "guard-test"),
            "a guarded test window is hidden, tool-window, non-activating and not foreground"
        );
        let id = win.id;
        drop(win);
        assert!(
            !is_registered_test_window(id),
            "the test window leaves the registry when dropped"
        );
    }
}
#[cfg(test)]
mod animation_fallback_live {
    use super::*;
    /// Puts the user's two animation settings back whatever happens in the test.
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_min_animate(self.0);
            set_client_area_animation(self.1);
        }
    }
    /// Live: really switches the system minimize/restore and client-area animations off, checks the backup file, then
    /// restores them and checks they are exactly as before. Reads and writes the current user's settings only.
    #[test]
    #[ignore]
    fn global_fallback_round_trip_restores_the_users_settings() {
        assert!(
            instance().is_empty(),
            "this test must run without PLANOR_INSTANCE (the fallback refuses isolated daemons)"
        );
        let (min0, client0) = (min_animate(), raw_os_animations_enabled());
        let _guard = Restore(min0, client0);
        let dir = std::env::temp_dir().join(format!("planor-anim-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("system-settings.json");
        disable_native_animations_globally(&backup);
        let saved = animation_backup_path(&backup);
        assert!(saved.exists(), "the settings found must be saved first");
        assert!(!min_animate(), "minimize/restore animation switched off");
        assert!(
            !raw_os_animations_enabled(),
            "client-area animation switched off"
        );
        // A second call (a crashed session) must keep the FIRST backup, not save the already-off values.
        disable_native_animations_globally(&backup);
        assert!(restore_native_animations(&backup), "a backup existed");
        assert_eq!(min_animate(), min0, "minimize/restore setting restored");
        assert_eq!(
            raw_os_animations_enabled(),
            client0,
            "client-area setting restored"
        );
        assert!(!saved.exists(), "the backup is removed once restored");
        assert!(
            !restore_native_animations(&backup),
            "nothing left to restore the second time"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Policy change (owner decision): a hiding region that a previous Planor process marked
    /// before it died has NO in-process ownership token, so automatic paths preserve it. A window's
    /// own (unmarked) shape region is never touched either. Explicit confirmed repair clears it.
    #[test]
    fn marked_stale_parked_region_is_preserved_without_token_and_an_app_region_is_kept() {
        with_region_park(true, || {
            let win = test_windows::PumpWindow::spawn(None);
            let hwnd = win.id as HWND;
            let id = win.id;
            unsafe {
                let region = CreateRectRgn(0, 0, 8, 8);
                assert_ne!(SetWindowRgn(hwnd, region, 0), 0, "set an app region");
                let probe = CreateRectRgn(0, 0, 1, 1);
                assert_ne!(GetWindowRgn(hwnd, probe), 0, "region is set");
                // Without Planor's marker the app's own window shape stays through unpark paths.
                unpark(id);
                assert!(unpark_confirmed(id, RESTORE_REGION_CONFIRM_TIMEOUT));
                assert_ne!(
                    GetWindowRgn(hwnd, probe),
                    0,
                    "an unmarked app region must not be cleared"
                );
                // A marked region with NO in-process token is preserved by every automatic path
                // and restoration reports false because the marker is still present.
                let tag = crate::region::parked_region_tag();
                SetPropW(hwnd, tag.as_ptr(), 1 as _);
                unpark(id);
                assert!(
                    !unpark_confirmed(id, RESTORE_REGION_CONFIRM_TIMEOUT),
                    "restore must not confirm while a legacy marker remains"
                );
                assert_ne!(
                    GetWindowRgn(hwnd, probe),
                    0,
                    "a legacy marked region must not be cleared automatically"
                );
                assert!(
                    !GetPropW(hwnd, tag.as_ptr()).is_null(),
                    "the legacy marker property is preserved"
                );
                assert!(
                    !crate::region::coordinator_touched(id),
                    "automatic paths must not queue any region request for a legacy marker"
                );
                DeleteObject(probe as _);
            }
            // Explicit user-confirmed repair clears the marked region and its marker.
            let info = marked_windows()
                .into_iter()
                .find(|w| w.hwnd == id)
                .expect("legacy marked window must be listed by the sweep");
            let out = repair_marked_window(true, &info);
            assert!(out.cleared, "repair must clear: {}", out.line(true));
            unsafe {
                let probe = CreateRectRgn(0, 0, 1, 1);
                let kind = GetWindowRgn(hwnd, probe);
                DeleteObject(probe as _);
                assert_eq!(kind, 0, "confirmed repair clears the marked region");
                assert!(
                    !crate::region::has_parked_region(id),
                    "confirmed repair removes the legacy marker"
                );
            }
        });
    }

    /// `--confirm` clears a marked window and restores it to a visible size no larger than its
    /// park size; without `--confirm` the repair path changes nothing.
    #[test]
    fn region_repair_without_confirm_changes_nothing_and_with_confirm_restores_visible() {
        let park = (5200, 120, 640, 480);
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repair-window",
            park,
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let tag = crate::region::parked_region_tag();
        unsafe {
            SetPropW(id as _, tag.as_ptr(), 1 as _);
            assert!(!GetPropW(id as _, tag.as_ptr()).is_null());
        }
        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window must be listed");
        assert_eq!(info.title, "planor-repair-window");
        assert_eq!(info.class, "Static");
        assert_eq!(info.pid, std::process::id());

        let before = info.rect.expect("current rect");
        let listed = repair_marked_window(false, &info);
        assert!(!listed.cleared, "listing without --confirm clears nothing");
        assert!(listed.line(false).contains("would clear"));
        unsafe {
            let probe = CreateRectRgn(0, 0, 1, 1);
            let kind = GetWindowRgn(id as _, probe);
            DeleteObject(probe as _);
            assert_ne!(kind, 0, "without --confirm the region stays");
            assert!(
                !GetPropW(id as _, tag.as_ptr()).is_null(),
                "without --confirm the marker stays"
            );
        }
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_eq!(rect(r), before, "without --confirm geometry is unchanged");

        let repaired = repair_marked_window(true, &info);
        assert!(
            repaired.cleared,
            "confirm must clear: {}",
            repaired.line(true)
        );
        unsafe {
            let probe = CreateRectRgn(0, 0, 1, 1);
            let kind = GetWindowRgn(id as _, probe);
            DeleteObject(probe as _);
            assert_eq!(kind, 0, "confirmed repair clears the hiding region");
            assert!(
                GetPropW(id as _, tag.as_ptr()).is_null(),
                "confirmed repair removes the marker"
            );
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut after = RECT::default();
        loop {
            unsafe { GetWindowRect(id as _, &mut after) };
            let rr = rect(after);
            let inside = monitors().iter().any(|m| {
                let work = m.1;
                rr.x >= work.x
                    && rr.y >= work.y
                    && rr.x + rr.w <= work.x + work.w
                    && rr.y + rr.h <= work.y + work.h
            });
            if inside && rr.x != before.x {
                assert!(
                    rr.w <= park.2 && rr.h <= park.3,
                    "size no larger than park size: {rr:?}"
                );
                assert!(rr.w > 0 && rr.h > 0);
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "window geometry was not restored visible: {rr:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// An app that replaces the window region after Planor parked and marked it keeps its own
    /// region when the parked window is cleared: Planor only removes the region syscall result it
    /// recognizes and releases its marker, never the app's shape.
    #[test]
    fn app_region_set_after_parked_marker_is_preserved_by_clear() {
        use std::time::{Duration, Instant};
        let win = test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let shape = crate::region::RegionShape {
            outer: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 64,
            }],
        };
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, shape);
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let tag = crate::region::parked_region_tag();
            let marker =
                unsafe { GetPropW(id as _, tag.as_ptr()) as usize as crate::region::RegionToken };
            let probe = unsafe { CreateRectRgn(0, 0, 1, 1) };
            let has = unsafe { GetWindowRgn(id as _, probe) != 0 };
            unsafe { DeleteObject(probe as _) };
            if marker == token && has {
                break;
            }
            assert!(
                Instant::now() < until,
                "parked hiding region did not install"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        unsafe {
            let app = CreateRectRgn(0, 0, 16, 16);
            assert_ne!(SetWindowRgn(id as _, app, 0), 0, "app region set");
        }
        let ticket = crate::region::request_clear(id, token, true).expect("clear ticket");
        assert!(
            crate::region::wait_clear(ticket, Duration::from_secs(1)),
            "clear of the marked park must confirm"
        );
        unsafe {
            let tag = crate::region::parked_region_tag();
            assert!(
                GetPropW(id as _, tag.as_ptr()).is_null(),
                "Planor's marker is released"
            );
            let mut box_ = RECT::default();
            let kind = GetWindowRgnBox(id as _, &mut box_);
            assert_ne!(kind, 0, "the app-owned region must stay set");
            assert_eq!(
                (box_.right - box_.left, box_.bottom - box_.top),
                (16, 16),
                "the app's own region shape is preserved"
            );
        }
    }

    /// A window that already owns an unmarked region keeps it when Planor parks it: the park
    /// worker skips installing a Planor hiding region, and the later unpark clear leaves the app
    /// region untouched.
    #[test]
    fn parking_a_window_with_an_unmarked_app_region_keeps_the_app_region() {
        let win = test_windows::PumpWindow::spawn(Some((0, 0, 16, 16)));
        let id = win.id;
        let shape = crate::region::RegionShape {
            outer: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 64,
            }],
        };
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, shape.clone());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::region::coordinator_busy(id) || crate::region::install_pending(id) {
            assert!(
                std::time::Instant::now() < until,
                "preserved-app install worker did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let check_app_region = || unsafe {
            let tag = crate::region::parked_region_tag();
            assert!(
                GetPropW(id as _, tag.as_ptr()).is_null(),
                "Planor must not mark an app-owned region"
            );
            let mut box_ = RECT::default();
            assert_ne!(GetWindowRgnBox(id as _, &mut box_), 0);
            assert_eq!(
                (box_.right - box_.left, box_.bottom - box_.top),
                (16, 16),
                "the app region keeps its shape"
            );
        };
        check_app_region();
        PARKED.lock().unwrap_or_else(|e| e.into_inner()).push((
            id,
            ParkedWin {
                delta: (0, 0, 0, 0),
                since: std::time::Instant::now(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                physical: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                region_seq: Some(token),
                region_shape: Some(shape),
            },
        ));
        unpark(id);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::region::coordinator_busy(id) {
            assert!(
                std::time::Instant::now() < until,
                "unpark clear worker did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        check_app_region();
    }
}

#[cfg(test)]
mod region_policy_tests {
    use super::*;

    fn region_kind(id: isize) -> i32 {
        unsafe {
            let probe = CreateRectRgn(0, 0, 1, 1);
            let kind = GetWindowRgn(id as _, probe);
            DeleteObject(probe as _);
            kind
        }
    }

    fn marker(id: isize) -> isize {
        let tag = crate::region::parked_region_tag();
        unsafe { GetPropW(id as _, tag.as_ptr()) as isize }
    }

    /// The hidden opt-out `PLANOR_REGION_PARK=0` makes ZERO region calls for a browser-class window:
    /// it parks far away with no region and no marker.
    #[test]
    fn region_park_opt_out_browser_class_window_parks_far_with_zero_region_calls() {
        with_region_park(false, || {
            let win = test_windows::PumpWindow::spawn_class(
                "Chrome_WidgetWin_PlanorRegionTest",
                "planor-default-park-browser",
                (100, 100, 640, 480),
                None,
            );
            let id = win.id;
            let bounds = monitor_bounds_cached();
            assert!(!bounds.is_empty(), "a monitor is required");
            let far = Rect {
                x: park_threshold(&bounds) + 20,
                y: bounds[0].y,
                w: 640,
                h: 480,
            };
            let moved = prepare_move_inner(id, far).expect("far park must move the window");
            assert!(
                moved.x >= park_threshold(&bounds),
                "default parking must move the browser-class window far off every monitor: {moved:?}"
            );
            assert!(
                !crate::region::coordinator_touched(id),
                "default path must never call request_install or request_clear"
            );
            assert!(
                !crate::region::has_parked_region(id),
                "default path must never call SetPropW for a region marker"
            );
            assert_eq!(
                region_kind(id),
                0,
                "default path must never call SetWindowRgn"
            );
            assert!(
                PARKED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .all(|p| p.0 != id),
                "default parking must not create a region-backed ParkedWin"
            );
        });
    }

    /// Restoration with no in-process token never waits on a region syscall: an unmarked window
    /// confirms immediately, and a legacy marked window reports false immediately while preserving
    /// its region/marker (journal restore with the opt-out makes no region waits).
    #[test]
    fn restore_with_no_token_makes_no_region_wait_and_preserves_marked_window() {
        with_region_park(false, || {
            let plain = test_windows::PumpWindow::spawn(None);
            let started = std::time::Instant::now();
            assert!(
                unpark_confirmed(plain.id, RESTORE_REGION_CONFIRM_TIMEOUT),
                "unpark_confirmed with no token and no marker returns true"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_millis(60),
                "unmarked no-token restore must not wait: {:?}",
                started.elapsed()
            );
            assert!(!crate::region::coordinator_touched(plain.id));

            let win = test_windows::PumpWindow::spawn(Some((0, 0, 8, 8)));
            let id = win.id;
            let tag = crate::region::parked_region_tag();
            unsafe { SetPropW(id as _, tag.as_ptr(), 1 as _) };
            assert_ne!(region_kind(id), 0);
            assert_eq!(marker(id), 1);
            let started = std::time::Instant::now();
            assert!(
                !unpark_confirmed(id, RESTORE_REGION_CONFIRM_TIMEOUT),
                "a legacy marker blocks restore confirmation without clearing it"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_millis(60),
                "no-token restore must not wait for a region clear: {:?}",
                started.elapsed()
            );
            assert!(
                !crate::region::coordinator_touched(id),
                "no-token restore must not queue any region request"
            );
            assert_ne!(region_kind(id), 0, "the legacy region stays");
            assert_eq!(marker(id), 1, "the legacy marker stays");
        });
    }

    /// Default region parking parks a browser-class window on its monitor's 1 px strip behind the
    /// hardened hiding region, with marker and region hash properties set.
    #[test]
    fn default_region_park_parks_browser_class_window_behind_hiding_region() {
        with_region_park(true, || {
            let win = test_windows::PumpWindow::spawn_class(
                "Chrome_WidgetWin_PlanorRegionTest",
                "planor-default-park-browser",
                (100, 100, 640, 480),
                None,
            );
            let id = win.id;
            let bounds = monitor_bounds_cached();
            assert!(!bounds.is_empty(), "a monitor is required");
            let far = Rect {
                x: park_threshold(&bounds) + 20,
                y: bounds[0].y,
                w: 640,
                h: 480,
            };
            let moved = prepare_move_inner(id, far).expect("region park must move the window");
            assert!(
                moved.x < park_threshold(&bounds),
                "default region parking must land on a monitor strip, not far away: {moved:?}"
            );
            let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !crate::region::has_parked_region(id) || region_kind(id) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "region park did not install marker and hiding region"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let hash_tag = crate::region::parked_region_hash_tag();
            assert!(
                unsafe { !GetPropW(id as _, hash_tag.as_ptr()).is_null() },
                "the region hash property must be set with the marker"
            );
            unpark(id);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while crate::region::has_parked_region(id)
                || region_kind(id) != 0
                || unsafe { !GetPropW(id as _, hash_tag.as_ptr()).is_null() }
                || crate::region::owner_pid_prop_for_test(id).is_some()
            {
                assert!(
                    std::time::Instant::now() < until,
                    "unpark did not clear the owned region park"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                unsafe { GetPropW(id as _, hash_tag.as_ptr()).is_null() },
                "the region hash property must be removed on clear"
            );
        });
    }

    /// The report-only sweep reports each marked HWND once per session (trace fields and one
    /// exceptions row) and never clears its region or marker.
    #[test]
    fn legacy_marker_sweep_reports_once_and_never_clears() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-sweep-window",
            (150, 150, 120, 90),
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let tag = crate::region::parked_region_tag();
        unsafe { SetPropW(id as _, tag.as_ptr(), 1 as _) };
        assert_ne!(region_kind(id), 0);

        let mut seen = std::collections::HashSet::new();
        let mut reported: Vec<MarkedWindowInfo> = Vec::new();
        report_new_legacy_markers(&mut seen, |info| {
            if info.hwnd == id {
                reported.push(info.clone());
            }
        });
        assert_eq!(
            reported.len(),
            1,
            "the sweep must report the marked window once"
        );
        let info = &reported[0];
        assert_eq!(info.pid, std::process::id());
        assert_eq!(info.class, "Static");
        assert_eq!(info.title, "planor-sweep-window");
        assert!(!info.process.is_empty(), "process name must be reported");
        assert!(info.rect.is_some());

        let mut again = Vec::new();
        report_new_legacy_markers(&mut seen, |info| {
            if info.hwnd == id {
                again.push(info.clone());
            }
        });
        assert!(again.is_empty(), "an HWND is reported once per session");

        assert_ne!(region_kind(id), 0, "the sweep must never clear the region");
        assert_eq!(marker(id), 1, "the sweep must never clear the marker");
        assert!(
            !crate::region::coordinator_touched(id),
            "the sweep must never queue a region request"
        );

        // The report callback writes one `exceptions` row with pid, process, class and title.
        let db = std::env::temp_dir().join(format!(
            "planor-sweep-marker-{}-{}.db",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_file(&db);
        crate::db::open_or_create(&db).unwrap();
        crate::db::set_test_exception_db(Some(db.clone()));
        report_legacy_marker(info);
        crate::db::set_test_exception_db(None);
        let out = crate::db::run_premade_query(&db, "crashes", None, 20).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rows = v["rows"].as_array().expect("crashes rows");
        let row = rows
            .iter()
            .find(|r| r["hwnd"].as_i64() == Some(id as i64))
            .unwrap_or_else(|| panic!("no legacy marker row for {id}: {out}"));
        assert_eq!(row["location"], "win32::region::legacy_marker");
        let msg = row["message"].as_str().unwrap_or("");
        assert!(msg.contains("pid="), "message has pid: {msg}");
        assert!(msg.contains("process="), "message has process: {msg}");
        assert!(msg.contains("class=Static"), "message has class: {msg}");
        assert!(
            msg.contains("title=\"planor-sweep-window\""),
            "message has title: {msg}"
        );
        let _ = std::fs::remove_file(&db);
    }

    /// Batched restore fences first, refuses to restore placement while a legacy marker remains,
    /// and succeeds only after the user-confirmed repair clears the marker/region.
    #[test]
    fn restore_batch_keeps_journal_while_marker_present_and_commits_after_repair() {
        use crate::backend::{Win32Backend, WindowBackend};
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-restore-window",
            (420, 260, 220, 160),
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let tag = crate::region::parked_region_tag();
        unsafe { SetPropW(id as _, tag.as_ptr(), 1 as _) };
        let saved = crate::daemon::Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [100, 100, 500, 400],
            rect: [100, 100, 300, 300],
            topmost: false,
            drag_alpha: None,
        };
        let backend = Win32Backend;
        let results = backend.restore_window_batch(&[(id, &saved)]);
        assert_eq!(results, vec![false], "marker present must block restore");
        assert!(
            !crate::region::is_fenced(id),
            "the fence covers the bounded restore attempt and is lifted on failure"
        );
        assert!(
            crate::region::has_parked_region(id),
            "failed restore keeps the legacy marker"
        );
        assert_eq!(
            region_kind(id) != 0,
            true,
            "legacy region stays after failed restore"
        );
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_ne!(
            rect(r),
            saved_rect(&saved),
            "placement is not restored while marker present"
        );

        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window listed");
        let repaired = repair_marked_window(true, &info);
        assert!(
            repaired.cleared,
            "repair clears marker: {}",
            repaired.line(true)
        );
        let results = backend.restore_window_batch(&[(id, &saved)]);
        assert_eq!(results, vec![true], "restore commits after repair");
        assert!(
            !crate::region::is_fenced(id),
            "commit removes the restore fence"
        );
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_eq!(rect(r), saved_rect(&saved), "placement restored");
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
    }

    fn saved_rect(s: &crate::daemon::Saved) -> Rect {
        let [l, t, r, b] = s.rect;
        Rect {
            x: l,
            y: t,
            w: r - l,
            h: b - t,
        }
    }

    fn test_shape(x: i32) -> crate::region::RegionShape {
        crate::region::RegionShape {
            outer: Rect {
                x,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![],
        }
    }

    fn has_hash(id: isize) -> bool {
        let tag = crate::region::parked_region_hash_tag();
        unsafe { !GetPropW(id as _, tag.as_ptr()).is_null() }
    }

    fn wait_installed(id: isize, token: u64) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while marker(id) as u64 != token || region_kind(id) == 0 {
            assert!(
                std::time::Instant::now() < until,
                "region install did not finish (marker {:#x}, region kind {})",
                marker(id),
                region_kind(id)
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn wait_install_settled(id: isize) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::region::install_pending(id) {
            assert!(std::time::Instant::now() < until, "install did not settle");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// SuspendThread can return before the thread stops answering messages. Poll a short bounded
    /// probe until the window is really hung so a clear request cannot race the suspension and
    /// succeed before the test expects ProbeFailed.
    fn wait_window_hung(id: isize) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while responds_within(id, 50) {
            assert!(
                std::time::Instant::now() < until,
                "window thread did not become hung"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// B1: placement preflight skips a HWND with an operation in flight and is READ-ONLY: a
    /// paused mid-flight install keeps its marker, hash and OwnerPid properties intact.
    #[test]
    fn placement_preflight_while_install_mid_flight_never_removes_marker_or_hash() {
        let win = test_windows::PumpWindow::spawn_class(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-preflight-pause",
            (120, 120, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::test_hooks::arm_install_pause(id);
        crate::region::request_install(id, token, test_shape(0));
        assert!(
            crate::region::test_hooks::wait_install_paused(id, std::time::Duration::from_secs(2)),
            "install must pause after writing properties and before SetWindowRgn"
        );
        assert_eq!(marker(id) as u64, token);
        assert!(has_hash(id), "hash property is already set mid-install");
        assert_eq!(
            crate::region::owner_pid_prop_for_test(id),
            Some(std::process::id())
        );
        assert_eq!(region_kind(id), 0, "SetWindowRgn has not run yet");
        assert!(crate::region::coordinator_busy(id));

        let preflight = crate::region::can_region_park(id);
        assert!(
            !preflight,
            "placement preflight is skipped while the worker owns the HWND"
        );
        assert_eq!(
            marker(id) as u64,
            token,
            "preflight must never remove the marker mid-install"
        );
        assert!(
            has_hash(id),
            "preflight must never remove the region hash mid-install"
        );
        assert_eq!(
            crate::region::owner_pid_prop_for_test(id),
            Some(std::process::id()),
            "preflight must never remove OwnerPid mid-install"
        );

        crate::region::test_hooks::release_install_pause(id);
        crate::region::test_hooks::clear_pause(id);
        wait_installed(id, token);
        let ticket = crate::region::request_clear(id, token, true).expect("clear ticket");
        assert!(crate::region::wait_clear(
            ticket,
            std::time::Duration::from_secs(1)
        ));
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
        assert!(!has_hash(id));
        assert_eq!(crate::region::owner_pid_prop_for_test(id), None);
    }

    /// B2: the placement preflight uses only the non-blocking is_hung check; it never calls the
    /// blocking 100 ms responds_within probe.
    #[test]
    fn placement_preflight_never_calls_blocking_probe() {
        let win = test_windows::PumpWindow::spawn_class(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-preflight-nonblocking",
            (130, 130, 64, 64),
            None,
        );
        let id = win.id;
        assert!(!responds_within_recorded(id));
        let started = std::time::Instant::now();
        let _ = crate::region::can_region_park(id);
        assert!(
            !responds_within_recorded(id),
            "placement preflight must not call the blocking responds_within probe"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(40),
            "placement preflight must be non-blocking: {:?}",
            started.elapsed()
        );
        let mut win = win;
        win.suspend();
        assert!(!responds_within_recorded(id));
        let started = std::time::Instant::now();
        let _ = crate::region::can_region_park(id);
        assert!(
            !responds_within_recorded(id),
            "hung placement preflight must not call responds_within"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(80),
            "placement preflight on a hung window must not wait 100 ms: {:?}",
            started.elapsed()
        );
        win.resume();
    }

    /// S3: the owned clear has a bounded probe on the worker; a suspended/hung window returns
    /// false promptly, keeps owner/marker/region and can be retried after it recovers.
    #[test]
    fn owned_clear_probe_failure_on_hung_window_keeps_owner_and_retries() {
        with_region_park(true, || {
            let sys = crate::region::new_win32_region_system();
            let mut win = test_windows::PumpWindow::spawn_class(
                "STATIC",
                "planor-clear-probe-hung",
                (140, 140, 64, 64),
                None,
            );
            let id = win.id;
            let token = crate::region::next_region_token();
            sys.request_install(id, token, test_shape(0));
            wait_installed(id, token);
            win.suspend();
            wait_window_hung(id);
            let ticket = sys.request_clear(id, token, true).expect("clear ticket");
            // Poll the real ProbeFailed evidence with a bounded wait of several seconds.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !sys.coordinator_unknown(id) {
                assert!(
                    std::time::Instant::now() < until,
                    "hung clear probe never reported ProbeFailed"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // Separate negative assertion: while the window is suspended the clear must not
            // confirm with any bounded wait, and the ownership/marker/region stay retained.
            assert!(
                !sys.wait_clear(ticket, std::time::Duration::from_secs(3)),
                "hung clear probe must not confirm"
            );
            assert_eq!(marker(id) as u64, token, "marker kept while unanswered");
            assert_ne!(region_kind(id), 0, "region kept while unanswered");
            assert!(
                sys.coordinator_unknown(id),
                "ownership retained in Unknown after clear probe failure"
            );
            win.resume();
            sys.expedite_deferred_for_test(id);
            let retry = sys.request_clear(id, token, true).expect("retry");
            assert!(
                sys.wait_clear(retry, std::time::Duration::from_secs(10)),
                "clear succeeds after the window responds again"
            );
            assert_eq!(region_kind(id), 0);
            assert!(!crate::region::has_parked_region(id));
            assert!(sys.restore_quiescent(id));
        });
    }

    /// S3: four hung owned windows cannot pin the whole worker pool: their clear probes are
    /// bounded (100 ms) and a healthy window's clear still completes promptly.
    #[test]
    fn four_hung_clear_probes_do_not_block_healthy_region_work() {
        with_region_park(true, || {
            let sys = crate::region::new_win32_region_system();
            let mut hung = Vec::new();
            for i in 0..4 {
                let mut win = test_windows::PumpWindow::spawn_class(
                    "STATIC",
                    "planor-hung-clear-pool",
                    (160 + i * 40, 160, 64, 64),
                    None,
                );
                let token = crate::region::next_region_token();
                sys.request_install(win.id, token, test_shape(0));
                wait_installed(win.id, token);
                win.suspend();
                wait_window_hung(win.id);
                hung.push((win, token));
            }
            let healthy = test_windows::PumpWindow::spawn_class(
                "STATIC",
                "planor-healthy-clear-pool",
                (400, 160, 64, 64),
                None,
            );
            let htoken = crate::region::next_region_token();
            sys.request_install(healthy.id, htoken, test_shape(0));
            wait_installed(healthy.id, htoken);
            for (win, token) in &hung {
                let _ = sys.request_clear(win.id, *token, true);
            }
            // Wait for the real condition: all four hung probes reported ProbeFailed and released
            // their workers before the healthy clear is requested.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !hung.iter().all(|(win, _)| sys.coordinator_unknown(win.id)) {
                assert!(
                    std::time::Instant::now() < until,
                    "the four hung clear probes never reported ProbeFailed"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let started = std::time::Instant::now();
            let ticket = sys
                .request_clear(healthy.id, htoken, true)
                .expect("healthy");
            assert!(
                sys.wait_clear(ticket, std::time::Duration::from_secs(10)),
                "healthy window clear must finish while 4 hung probes run"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "4 hung clear probes must not block healthy region work: {:?}",
                started.elapsed()
            );
            assert_eq!(region_kind(healthy.id), 0);
            for (win, token) in &hung {
                assert_eq!(marker(win.id) as u64, *token, "hung owner stays retained");
            }
            for (win, _) in &mut hung {
                win.resume();
            }
            let mut tickets = Vec::new();
            for (win, token) in &hung {
                sys.expedite_deferred_for_test(win.id);
                tickets.push((
                    win.id,
                    sys.request_clear(win.id, *token, true).expect("retry"),
                ));
            }
            let confirmed = sys.wait_clear_tickets(tickets, std::time::Duration::from_secs(10));
            for (win, _) in &hung {
                assert!(confirmed.contains(&win.id), "resumed clear confirms");
                assert_eq!(region_kind(win.id), 0);
            }
        });
    }

    /// S4: after a failed install the coordinator is Unknown, not active, and placement preflight
    /// refuses the 1 px park so the window parks far away.
    #[test]
    fn failed_install_unknown_is_not_active_and_preflight_refuses_region_park() {
        let win = test_windows::PumpWindow::spawn_class(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-failed-install",
            (150, 150, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        let sh = test_shape(0);
        crate::region::test_hooks::force_install_outcome(id, crate::region::InstallOutcome::Failed);
        crate::region::request_install(id, token, sh.clone());
        wait_install_settled(id);
        assert!(crate::region::coordinator_unknown(id));
        assert!(
            !crate::region::park_active(id, token, &sh),
            "unknown owner is not an active park"
        );
        assert!(
            !crate::region::can_region_park(id),
            "placement preflight skips Unknown ownership so the window parks far away"
        );
        let ticket = crate::region::request_clear(id, token, true).expect("clear ticket");
        assert!(crate::region::wait_clear(
            ticket,
            std::time::Duration::from_secs(1)
        ));
        assert!(crate::region::restore_quiescent(id));
    }

    /// S2: repair-regions skips a marker that belongs to a running Process (live token), and never
    /// moves or clears that window.
    #[test]
    fn repair_skips_marker_of_running_daemon() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repair-live-marker",
            (300, 300, 120, 90),
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let tag = crate::region::parked_region_tag();
        unsafe {
            SetPropW(
                id as _,
                tag.as_ptr(),
                crate::region::next_region_token() as _,
            )
        };
        assert!(crate::region::marker_owner_alive(id));
        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window listed");
        let before = info.rect.expect("rect");
        let listed = repair_marked_window(false, &info);
        assert!(listed.live, "listing must mark a live marker");
        assert!(
            listed.line(false).contains("SKIPPED live marker"),
            "listing line marks live markers: {}",
            listed.line(false)
        );
        assert!(
            !listed.line(false).starts_with("would clear"),
            "live listing must not claim it would clear: {}",
            listed.line(false)
        );
        let out = repair_marked_window(true, &info);
        assert!(!out.cleared, "live daemon marker must be skipped");
        assert!(
            out.detail.contains("running Planor daemon"),
            "detail names running daemon: {}",
            out.detail
        );
        assert_ne!(region_kind(id), 0, "live region untouched");
        assert_eq!(marker(id) as u64, unsafe {
            GetPropW(id as _, tag.as_ptr()) as usize as u64
        });
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_eq!(rect(r), before, "live daemon window geometry untouched");
    }

    /// S2: repair respects the stored hash: an app-replaced region is kept, only our marker/hash
    /// are removed; a legacy hashless marker still clears its region.
    #[test]
    fn repair_respects_stored_hash_and_keeps_app_replaced_region() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repair-hash",
            (320, 300, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        assert!(has_hash(id));
        unsafe {
            let app = CreateRectRgn(0, 0, 16, 16);
            assert_ne!(SetWindowRgn(id as _, app, 0), 0, "app region set");
            let tag = crate::region::parked_region_tag();
            let pid_tag = crate::region::owner_pid_tag_for_test();
            RemovePropW(id as _, pid_tag.as_ptr());
            SetPropW(id as _, tag.as_ptr(), 1 as _);
        }
        assert!(!crate::region::marker_owner_alive(id));
        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window listed");
        let out = repair_marked_window(true, &info);
        assert!(
            out.cleared,
            "repair removes our properties: {}",
            out.line(true)
        );
        assert!(!crate::region::has_parked_region(id));
        assert!(!has_hash(id));
        unsafe {
            let mut box_ = RECT::default();
            assert_ne!(GetWindowRgnBox(id as _, &mut box_), 0);
            assert_eq!(
                (box_.right - box_.left, box_.bottom - box_.top),
                (16, 16),
                "app-replaced region must be kept (stored hash mismatch)"
            );
        }
        let ticket = crate::region::request_clear(id, token, true).expect("cleanup clear");
        assert!(crate::region::wait_clear(
            ticket,
            std::time::Duration::from_secs(1)
        ));
    }

    /// S6: a dead process's marker with a reused PID (old format PID in high bits, no OwnerPid)
    /// never looks local even when the PID equals this process.
    #[test]
    fn reused_pid_marker_never_looks_local() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-pid-reuse",
            (340, 300, 64, 64),
            None,
        );
        let id = win.id;
        let first = crate::region::next_region_token();
        assert_eq!(
            (first >> 32) as u32,
            crate::region::process_identity_for_test(),
            "token high bits bind process identity, not only PID"
        );
        crate::region::request_install(id, first, test_shape(0));
        wait_installed(id, first);
        let old_format = ((std::process::id() as u64) << 32) | (first & 0xFFFF_FFFF);
        unsafe {
            let tag = crate::region::parked_region_tag();
            let pid_tag = crate::region::owner_pid_tag_for_test();
            RemovePropW(id as _, pid_tag.as_ptr());
            SetPropW(id as _, tag.as_ptr(), old_format as _);
        }
        assert!(
            crate::region::marker_owner_alive(id),
            "old-format marker whose high bits name a running PID is skipped by repair"
        );
        let second = crate::region::next_region_token();
        crate::region::request_install(id, second, test_shape(10));
        wait_install_settled(id);
        assert_eq!(
            marker(id) as u64,
            old_format,
            "dead marker with reused PID must not be overwritten as if local"
        );
        assert_ne!(region_kind(id), 0, "the existing region stays");
        // Cleanup: restore our valid in-process marker/OwnerPid so the owned clear can remove it.
        unsafe {
            let tag = crate::region::parked_region_tag();
            let pid_tag = crate::region::owner_pid_tag_for_test();
            SetPropW(id as _, tag.as_ptr(), first as _);
            SetPropW(id as _, pid_tag.as_ptr(), std::process::id() as _);
        }
        let ticket = crate::region::request_clear(id, second, true).expect("cleanup clear");
        assert!(crate::region::wait_clear(
            ticket,
            std::time::Duration::from_secs(1)
        ));
        assert_eq!(region_kind(id), 0);
    }

    /// S6: matching process identity is not enough when the stored OwnerPid differs (compare both).
    #[test]
    fn owner_pid_mismatch_blocks_owned_clear() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-owner-pid",
            (360, 300, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        let pid_tag = crate::region::owner_pid_tag_for_test();
        unsafe {
            SetPropW(
                id as _,
                pid_tag.as_ptr(),
                std::process::id().wrapping_add(1) as _,
            )
        };
        let ticket = crate::region::request_clear(id, token, true).expect("clear ticket");
        assert!(
            !crate::region::wait_clear(ticket, std::time::Duration::from_millis(300)),
            "OwnerPid mismatch must reject the owned clear"
        );
        assert_eq!(marker(id) as u64, token);
        assert_ne!(region_kind(id), 0);
        unsafe { SetPropW(id as _, pid_tag.as_ptr(), std::process::id() as _) };
        let retry = crate::region::request_clear(id, token, true).expect("retry");
        assert!(crate::region::wait_clear(
            retry,
            std::time::Duration::from_secs(1)
        ));
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
    }

    /// B3: a failed real-window repark keeps the last confirmed owner so a clear for the newest
    /// token still removes the old region.
    #[test]
    fn repark_failure_keeps_last_confirmed_owner_real_window() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repark-failure",
            (380, 300, 64, 64),
            None,
        );
        let id = win.id;
        let first = crate::region::next_region_token();
        crate::region::request_install(id, first, test_shape(0));
        wait_installed(id, first);
        let second = crate::region::next_region_token();
        crate::region::test_hooks::force_install_outcome(id, crate::region::InstallOutcome::Failed);
        crate::region::request_install(id, second, test_shape(10));
        wait_install_settled(id);
        assert_eq!(
            marker(id) as u64,
            first,
            "failed repark keeps the old confirmed marker/region"
        );
        let clear = crate::region::request_clear(id, second, true).expect("newest clear");
        assert!(
            crate::region::wait_clear(clear, std::time::Duration::from_secs(1)),
            "clear for newest token clears the old confirmed owner"
        );
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
        assert!(crate::region::restore_quiescent(id));
    }

    /// B3: restore clears from the coordinator's confirmed owner even when no PARKED entry exists.
    #[test]
    fn restore_batch_clears_coordinator_owner_without_parked_entry() {
        use crate::backend::{Win32Backend, WindowBackend};
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-restore-owner",
            (400, 280, 200, 140),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        let saved = crate::daemon::Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [110, 110, 510, 410],
            rect: [110, 110, 310, 310],
            topmost: false,
            drag_alpha: None,
        };
        let backend = Win32Backend;
        let results = backend.restore_window_batch(&[(id, &saved)]);
        assert_eq!(
            results,
            vec![true],
            "restore clears the coordinator's confirmed owner"
        );
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
        assert!(!has_hash(id));
        assert_eq!(crate::region::owner_pid_prop_for_test(id), None);
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_eq!(rect(r), saved_rect(&saved));
        assert!(crate::region::restore_quiescent(id));
    }

    /// Restore batch returns false and leaves placement/journal untouched while an install for
    /// the HWND is queued/running; the fence covers the bounded attempt and is then lifted (S1).
    #[test]
    fn restore_batch_false_while_install_in_flight_and_does_not_restore_placement() {
        use crate::backend::{Win32Backend, WindowBackend};
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-restore-pending-install",
            (400, 320, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::test_hooks::arm_install_pause(id);
        crate::region::request_install(id, token, test_shape(0));
        assert!(
            crate::region::test_hooks::wait_install_paused(id, std::time::Duration::from_secs(10)),
            "install paused mid-flight"
        );
        let saved = crate::daemon::Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [120, 120, 520, 420],
            rect: [120, 120, 320, 320],
            topmost: false,
            drag_alpha: None,
        };
        let backend = Win32Backend;
        crate::backend::set_restore_deadline_for_test(80);
        let results = backend.restore_window_batch(&[(id, &saved)]);
        crate::backend::set_restore_deadline_for_test(0);
        assert_eq!(
            results,
            vec![false],
            "restore must return false while an install is pending"
        );
        assert!(
            !crate::region::is_fenced(id),
            "fence is lifted after the bounded failed restore attempt"
        );
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_ne!(rect(r), saved_rect(&saved), "placement not restored");
        assert_eq!(marker(id) as u64, token, "journal's marker stays");
        crate::region::test_hooks::release_install_pause(id);
        crate::region::test_hooks::clear_pause(id);
        // The failed restore already queued its owned clear; after the paused install finishes,
        // the worker runs that clear promptly (N1 workers never sleep for backoff). Wait for the
        // queued clear to settle instead of racing it with a separate wait_installed.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while region_kind(id) != 0
            || crate::region::has_parked_region(id)
            || !crate::region::restore_quiescent(id)
        {
            assert!(
                std::time::Instant::now() < until,
                "queued clear after released install did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// S-c: a marker whose OwnerPid was reused by this process (identity mismatch) is dead, so
    /// repair clears it instead of treating the live PID as the owner.
    #[test]
    fn repair_clears_marker_with_reused_pid_identity_mismatch() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repair-reused-pid",
            (310, 310, 64, 64),
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let wrong_identity = crate::region::process_identity_for_test() ^ 0xFFFF_FFFF;
        let token = ((wrong_identity as u64) << 32) | 7;
        let marker_prop = crate::region::parked_region_tag();
        let pid_prop = crate::region::owner_pid_tag_for_test();
        unsafe {
            SetPropW(id as _, marker_prop.as_ptr(), token as _);
            SetPropW(id as _, pid_prop.as_ptr(), std::process::id() as _);
        }
        assert!(
            !crate::region::marker_owner_alive(id),
            "reused PID with different process identity is dead"
        );
        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window listed");
        let out = repair_marked_window(true, &info);
        assert!(out.cleared, "repair clears the dead reused-PID marker");
        assert!(!crate::region::has_parked_region(id));
        assert_eq!(region_kind(id), 0);
    }

    /// S-c: an exited process whose handle is still open has STILL_ACTIVE false even when the
    /// stored identity matches its creation time; repair must treat it as dead.
    #[test]
    fn repair_detects_exited_open_process_as_dead_owner() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: no console window on the owner's desktop
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id();
        let created =
            crate::region::process_creation_time_for_handle_test(child.as_raw_handle() as isize)
                .expect("child creation time");
        let identity = crate::region::process_identity_with_for_test(pid, created);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < until, "child did not exit");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Keep `child` alive so its process handle stays open (exited-but-open process object).
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-repair-exited-owner",
            (330, 310, 64, 64),
            Some((0, 0, 8, 8)),
        );
        let id = win.id;
        let token = ((identity as u64) << 32) | 11;
        let marker_prop = crate::region::parked_region_tag();
        let pid_prop = crate::region::owner_pid_tag_for_test();
        unsafe {
            SetPropW(id as _, marker_prop.as_ptr(), token as _);
            SetPropW(id as _, pid_prop.as_ptr(), pid as _);
        }
        assert!(
            !crate::region::marker_owner_alive(id),
            "exited-but-open process must not count as a live owner"
        );
        let info = marked_windows()
            .into_iter()
            .find(|w| w.hwnd == id)
            .expect("marked window listed");
        let out = repair_marked_window(true, &info);
        assert!(out.cleared, "repair clears the exited owner's marker");
        assert!(!crate::region::has_parked_region(id));
        assert_eq!(region_kind(id), 0);
        drop(child);
    }

    /// N1: far-away parking/unpark with no PARKED entry still asks the coordinator for the owned
    /// clear when the coordinator still owns a region for that HWND.
    #[test]
    fn owner_without_parked_entry_gets_clear_on_unpark() {
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-owned-no-parked",
            (350, 310, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        assert!(
            PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .all(|p| p.0 != id),
            "precondition: no PARKED entry"
        );
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !crate::region::coordinator_owns_for_test(id) {
            assert!(
                std::time::Instant::now() < until,
                "install did not record coordinator ownership"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        unpark(id);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while region_kind(id) != 0
            || crate::region::has_parked_region(id)
            || crate::region::coordinator_owns_for_test(id)
        {
            assert!(
                std::time::Instant::now() < until,
                "unpark without PARKED entry did not clear the coordinator-owned region"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// N1: a batch restore (used by stop and rule-change releases) retries a busy clear inside
    /// the shared restore deadline and confirms without manual repair. The test deadline is long
    /// enough to stay deterministic under loaded parallel runs.
    #[test]
    fn stop_and_rule_change_batch_restore_retries_busy_window_inside_shared_deadline() {
        use crate::backend::{Win32Backend, WindowBackend};
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-batch-retry",
            (370, 310, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        let saved = crate::daemon::Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [140, 140, 540, 440],
            rect: [140, 140, 340, 340],
            topmost: false,
            drag_alpha: None,
        };
        crate::region::test_hooks::force_clear_outcome(
            id,
            crate::region::RegionOutcome::ProbeFailed,
        );
        crate::backend::set_restore_deadline_for_test(10_000);
        let backend = Win32Backend;
        let results = backend.restore_window_batch(&[(id, &saved)]);
        crate::backend::set_restore_deadline_for_test(0);
        assert_eq!(
            results,
            vec![true],
            "batch restore retries ProbeFailed within the shared deadline"
        );
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_eq!(rect(r), saved_rect(&saved));
    }

    /// N1: when the busy window never confirms inside the shared restore deadline, restore
    /// returns false, keeps the marker/region and does not restore placement (journal retained).
    #[test]
    fn stop_batch_restore_keeps_marker_and_unrestored_placement_when_busy_never_confirms() {
        use crate::backend::{Win32Backend, WindowBackend};
        let win = test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-batch-busy-never",
            (390, 310, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        let saved = crate::daemon::Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [160, 160, 560, 460],
            rect: [160, 160, 360, 360],
            topmost: false,
            drag_alpha: None,
        };
        for _ in 0..2 {
            crate::region::test_hooks::force_clear_outcome(
                id,
                crate::region::RegionOutcome::ProbeFailed,
            );
        }
        crate::backend::set_restore_deadline_for_test(160);
        let backend = Win32Backend;
        let results = backend.restore_window_batch(&[(id, &saved)]);
        crate::backend::set_restore_deadline_for_test(0);
        assert_eq!(results, vec![false], "busy window never confirmed");
        assert_eq!(marker(id) as u64, token, "marker kept for journal/repair");
        assert_ne!(region_kind(id), 0, "region kept while unconfirmed");
        let mut r = RECT::default();
        unsafe { GetWindowRect(id as _, &mut r) };
        assert_ne!(rect(r), saved_rect(&saved), "placement not restored");
        // Let the background automatic retry finish and clean up the test window.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::region::has_parked_region(id) {
            assert!(
                std::time::Instant::now() < until,
                "deferred retry did not eventually clear"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// N1: Unknown is cleared when the retried clear confirms, so the window can region-park
    /// again (preflight no longer refuses it).
    #[test]
    fn unknown_cleared_after_retry_confirmation_allows_region_parking_again() {
        let win = test_windows::PumpWindow::spawn_class(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-unknown-cleared",
            (400, 310, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, test_shape(0));
        wait_installed(id, token);
        crate::region::test_hooks::force_clear_outcome(
            id,
            crate::region::RegionOutcome::ProbeFailed,
        );
        let ticket = crate::region::request_clear(id, token, true).expect("clear ticket");
        assert!(crate::region::wait_clear(
            ticket,
            std::time::Duration::from_secs(10)
        ));
        assert!(!crate::region::coordinator_unknown(id));
        assert_eq!(region_kind(id), 0);
        assert!(!crate::region::has_parked_region(id));
        // wait_clear resolves from the worker before the coordinator marks the HWND no longer
        // running; bounded-poll until preflight sees it idle again.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !crate::region::can_region_park(id) {
            assert!(
                std::time::Instant::now() < until,
                "after the retried clear confirms, preflight allows region parking again"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// S-b: while the coordinator has an operation in flight for a browser-class HWND, a shape
    /// change keeps the on-monitor park and the new shape is installed when the busy op finishes.
    #[test]
    fn busy_window_keeps_on_monitor_park_and_reparks_on_completion() {
        with_region_park(true, || {
            let win = test_windows::PumpWindow::spawn_class(
                "Chrome_WidgetWin_PlanorRegionTest",
                "planor-busy-park",
                (100, 100, 640, 480),
                None,
            );
            let id = win.id;
            let bounds = monitor_bounds_cached();
            assert!(!bounds.is_empty());
            let far_a = Rect {
                x: park_threshold(&bounds) + 20,
                y: bounds[0].y,
                w: 640,
                h: 480,
            };
            crate::region::test_hooks::arm_install_pause(id);
            let first = prepare_move_inner(id, far_a).expect("first park");
            assert!(first.x < park_threshold(&bounds));
            assert!(
                crate::region::test_hooks::wait_install_paused(
                    id,
                    std::time::Duration::from_secs(10)
                ),
                "first install is mid-flight"
            );
            let token_a = marker(id) as u64;
            let far_b = Rect {
                x: park_threshold(&bounds) + 40,
                y: bounds[0].y,
                w: 520,
                h: 380,
            };
            let second = prepare_move_inner(id, far_b).expect("busy repark");
            assert!(
                second.x < park_threshold(&bounds),
                "busy shape change must keep the on-monitor park, not far away: {second:?}"
            );
            let token_b = PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|p| p.0 == id)
                .and_then(|p| p.1.region_seq)
                .expect("new parked token");
            assert_ne!(token_a, token_b, "shape change gets a new token");
            crate::region::test_hooks::release_install_pause(id);
            crate::region::test_hooks::clear_pause(id);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while marker(id) as u64 != token_b || region_kind(id) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "new shape did not install after the busy op completed"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            unpark(id);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while region_kind(id) != 0 || crate::region::has_parked_region(id) {
                assert!(
                    std::time::Instant::now() < until,
                    "cleanup unpark did not clear"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
    }

    /// Park a browser-class window at the work-area edge, check the exact hiding-region rects,
    /// simulate the mismatch cleanup that removes the marker/hash while keeping the region, and
    /// verify unpark clears the region through the coordinator's recorded geometry.
    #[test]
    fn work_area_edge_park_region_rects_clear_after_marker_and_hash_are_removed() {
        with_region_park(true, || {
            let win = test_windows::PumpWindow::spawn_framed(
                "Chrome_WidgetWin_PlanorRegionTest",
                "planor-a3-roundtrip",
                (-3000, -3000, 973, 1148),
            );
            let id = win.id;
            let bounds = monitor_bounds_cached();
            assert!(!bounds.is_empty(), "a monitor is required");
            let far = Rect {
                x: park_threshold(&bounds) + 20,
                y: bounds[0].y,
                w: 957,
                h: 1140,
            };
            let moved = prepare_move_inner(id, far).expect("park target");
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !crate::region::has_parked_region(id) || region_kind(id) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "region park did not install marker and region"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            while crate::region::coordinator_busy(id)
                || !crate::region::coordinator_owns_for_test(id)
            {
                assert!(
                    std::time::Instant::now() < until,
                    "region coordinator did not record the installed owner"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let shape = crate::region::RegionShape {
                outer: moved,
                bounds: bounds.clone(),
            };
            let expected = crate::region::shape_rects_for_test(&shape);
            assert_eq!(
                crate::region::current_rects_for_test(id),
                Some(expected.clone()),
                "installed region rects match the parked A3 shape"
            );
            if bounds[0]
                == (Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1200,
                })
                && moved
                    == (Rect {
                        x: -8,
                        y: 1139,
                        w: 973,
                        h: 1148,
                    })
            {
                assert_eq!(
                    expected,
                    vec![(0, 0, 8, 61), (0, 61, 973, 1148)],
                    "the exact owner incident region rects"
                );
            }
            // Simulate the hash-mismatch cleanup: marker, OwnerPid and hash were removed while
            // the region stayed on the window.
            let tag = crate::region::parked_region_tag();
            let hash_tag = crate::region::parked_region_hash_tag();
            let pid_tag = crate::region::owner_pid_tag_for_test();
            unsafe {
                RemovePropW(id as _, tag.as_ptr());
                RemovePropW(id as _, hash_tag.as_ptr());
                RemovePropW(id as _, pid_tag.as_ptr());
            }
            assert!(!crate::region::has_parked_region(id));
            unpark(id);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while crate::region::current_rects_for_test(id) == Some(expected.clone())
                || crate::region::has_parked_region(id)
            {
                assert!(
                    std::time::Instant::now() < until,
                    "the unmarked Planor region was not cleared on unpark: rects={:?} marker={} owns={} busy={} quiescent={}",
                    crate::region::current_rects_for_test(id),
                    marker(id),
                    crate::region::coordinator_owns_for_test(id),
                    crate::region::coordinator_busy(id),
                    crate::region::restore_quiescent(id)
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !crate::region::restore_quiescent(id) {
                assert!(
                    std::time::Instant::now() < until,
                    "coordinator did not settle after clearing the unmarked region"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
    }

    /// A DPI-virtualized target window (its owning thread runs UNAWARE) reads its region back in
    /// scaled coordinates, so the built-shape hash differs from the live region. The recorded
    /// applied rects still prove ownership, and unpark clears the region instead of releasing the
    /// marker and keeping it forever.
    #[test]
    fn dpi_virtualized_window_region_clears_tolerantly() {
        with_region_park(true, || {
            let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForSystem() };
            if dpi <= 96 {
                return;
            }
            let win = test_windows::PumpWindow::spawn_class_unaware(
                "Chrome_WidgetWin_PlanorRegionTest",
                "planor-dpi-unaware",
                (-3000, -3000, 957, 1140),
                None,
            );
            let id = win.id;
            let areas = monitors();
            let (_, work, bounds) = &areas[0];
            let shape = crate::region::RegionShape {
                outer: Rect {
                    x: bounds.x - 8,
                    y: work.y + work.h - 1,
                    w: 957 + 16,
                    h: 1140 + 8,
                },
                bounds: vec![*bounds],
            };
            let token = crate::region::next_region_token();
            crate::region::request_install(id, token, shape.clone());
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while marker(id) as u64 != token || region_kind(id) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "region install did not finish (marker {:#x}, kind {})",
                    marker(id),
                    region_kind(id)
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            while crate::region::coordinator_busy(id)
                || !crate::region::coordinator_owns_for_test(id)
            {
                assert!(
                    std::time::Instant::now() < until,
                    "region coordinator did not record the installed owner"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let readback = crate::region::current_rects_for_test(id).expect("region readback");
            let built = crate::region::shape_rects_for_test(&shape);
            assert_ne!(
                readback, built,
                "DPI-virtualized target readback must be scaled at {dpi} DPI"
            );
            let row = crate::db::region_ownership_get(id)
                .expect("test db")
                .expect("persisted row from install");
            assert_eq!(row.state, crate::db::REGION_STATE_INSTALLED);
            assert_eq!(
                crate::region::RegionRects::from_rects(row.rects.iter().copied()).0,
                readback,
                "the persisted row records the applied scaled rects"
            );
            unpark(id);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while crate::region::has_parked_region(id)
                || crate::region::current_rects_for_test(id) == Some(readback.clone())
                || !crate::region::restore_quiescent(id)
            {
                assert!(
                    std::time::Instant::now() < until,
                    "the DPI-scaled Planor region was not cleared: marker={} rects={:?}",
                    crate::region::has_parked_region(id),
                    crate::region::current_rects_for_test(id)
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(!has_hash(id), "the region hash property is removed");
            assert_eq!(
                crate::db::region_ownership_get(id).unwrap().unwrap().state,
                crate::db::REGION_STATE_CLEARED
            );
        });
    }

    /// The detector classifies the exact A3 rects as suspicious and ignores rounded-corner regions.
    #[test]
    fn detector_classifies_a3_rects_and_ignores_rounded_corners() {
        let (w, h) = (973, 1148);
        let exact = crate::region::RegionRects::from_rects([(0, 0, 8, 61), (0, 61, 973, 1148)]);
        let uncovered = crate::region::region_uncovered(w, h, &exact);
        assert_eq!(uncovered.0, vec![(8, 0, 973, 61)]);
        assert!(
            unmarked_region_is_suspicious(w, h, &uncovered.0),
            "the A3 rect list clips the top 61 px (>40) and flags"
        );
        let rounded = crate::region::RegionRects::from_rects([
            (4, 0, 969, 1),
            (2, 1, 971, 2),
            (1, 2, 972, 4),
            (0, 4, 973, 1148),
        ]);
        let rounded_uncovered = crate::region::region_uncovered(w, h, &rounded);
        assert!(
            !unmarked_region_is_suspicious(w, h, &rounded_uncovered.0),
            "rounded corners are ignored: {:?}",
            rounded_uncovered.0
        );
        let full = crate::region::RegionRects::from_rects([(0, 0, w, h)]);
        assert!(
            !unmarked_region_is_suspicious(w, h, &crate::region::region_uncovered(w, h, &full).0),
            "no clipped area is never suspicious"
        );
    }

    fn a3_shape_from_monitors() -> (crate::region::RegionShape, Vec<(i32, i32, i32, i32)>) {
        let areas = monitors();
        let (_, work, bounds) = &areas[0];
        let shape = crate::region::RegionShape {
            outer: Rect {
                x: bounds.x - 8,
                y: work.y + work.h - 1,
                w: 973,
                h: 1148,
            },
            bounds: vec![*bounds],
        };
        let rects = crate::region::shape_rects_for_test(&shape);
        (shape, rects)
    }

    /// Real hidden browser-class window: the detector flags the exact A3 rect list, reports it once
    /// (trace + exceptions row + auto-flagger finding), and ignores a rounded-corner region.
    #[test]
    fn detector_flags_exact_rects_reports_once_and_ignores_rounded_region() {
        let (shape, expected) = a3_shape_from_monitors();
        let win = test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-detector-a3",
            (-32000, -32000, 973, 1148),
        );
        let id = win.id;
        test_windows::mark_detector_visible_for_test(id);
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, shape.clone());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while marker(id) as u64 != token || region_kind(id) == 0 {
            assert!(std::time::Instant::now() < until, "install did not finish");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        while crate::region::coordinator_busy(id) || !crate::region::coordinator_owns_for_test(id) {
            assert!(std::time::Instant::now() < until, "owner not recorded");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            detect_unmarked_damaged_region(id).is_none(),
            "a marked window is not flagged"
        );
        // Remove the marker/hash/OwnerPid as the mismatch cleanup does, leaving the region.
        let tag = crate::region::parked_region_tag();
        let hash_tag = crate::region::parked_region_hash_tag();
        let pid_tag = crate::region::owner_pid_tag_for_test();
        unsafe {
            RemovePropW(id as _, tag.as_ptr());
            RemovePropW(id as _, hash_tag.as_ptr());
            RemovePropW(id as _, pid_tag.as_ptr());
        }
        let info = detect_unmarked_damaged_region(id).expect("unmarked A3 region must be flagged");
        assert_eq!(info.rects, expected);
        if crate::region::shape_rects_for_test(&shape) == vec![(0, 0, 8, 61), (0, 61, 973, 1148)] {
            assert_eq!(info.rects, vec![(0, 0, 8, 61), (0, 61, 973, 1148)]);
        }
        crate::win32::reset_damaged_region_seen_for_test();
        let db = std::env::temp_dir().join(format!(
            "planor-detector-exc-{}-{id}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db);
        crate::db::open_or_create(&db).unwrap();
        crate::db::set_test_exception_db(Some(db.clone()));
        let first = report_damaged_unmarked_region(id, 42);
        let second = report_damaged_unmarked_region(id, 43);
        crate::db::set_test_exception_db(None);
        assert_eq!(first.as_ref().map(|i| &i.rects), Some(&expected));
        assert!(
            second.is_some(),
            "dedupe still returns the detected info without a second report"
        );
        let out = crate::db::run_premade_query(&db, "crashes", None, 20).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rows: Vec<_> = v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["hwnd"].as_i64() == Some(id as i64))
            .collect();
        assert_eq!(rows.len(), 1, "reported once per HWND per session: {out}");
        let msg = rows[0]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("(0,0,8,61)") && msg.contains("(0,61,973,1148)"),
            "{msg}"
        );
        let _ = std::fs::remove_file(&db);

        // Rounded-corner region on another hidden Chrome-class window must not be flagged.
        let rounded_win = test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-detector-rounded",
            (-32000, -32000, 973, 1148),
        );
        let rid = rounded_win.id;
        test_windows::mark_detector_visible_for_test(rid);
        unsafe {
            let rgn = CreateRectRgn(4, 0, 969, 1);
            for (l, t, r, b) in [(2, 1, 971, 2), (1, 2, 972, 4), (0, 4, 973, 1148)] {
                let part = CreateRectRgn(l, t, r, b);
                CombineRgn(rgn, rgn, part, RGN_OR);
                DeleteObject(part as _);
            }
            assert_ne!(SetWindowRgn(rid as _, rgn, 0), 0);
        }
        assert!(
            detect_unmarked_damaged_region(rid).is_none(),
            "a small rounded-corner region must not be flagged: {:?}",
            detect_unmarked_damaged_region(rid)
        );
    }

    /// repair-regions lists a recorded unmarked region with its rects and clears it only on
    /// `--confirm`; an unrecorded suspicious region is listed with rects and cleared only on
    /// `--confirm` with a message saying what it clears.
    #[test]
    fn repair_lists_recorded_and_unrecorded_regions_with_rects_and_clears_on_confirm() {
        let (shape, expected) = a3_shape_from_monitors();
        let win = test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-repair-recorded",
            (-32000, -32000, 973, 1148),
        );
        let id = win.id;
        test_windows::mark_detector_visible_for_test(id);
        let token = crate::region::next_region_token();
        crate::region::request_install(id, token, shape);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while marker(id) as u64 != token || region_kind(id) == 0 {
            assert!(std::time::Instant::now() < until, "install did not finish");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        while crate::region::coordinator_busy(id) || !crate::region::coordinator_owns_for_test(id) {
            assert!(std::time::Instant::now() < until, "owner not recorded");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let tag = crate::region::parked_region_tag();
        let hash_tag = crate::region::parked_region_hash_tag();
        let pid_tag = crate::region::owner_pid_tag_for_test();
        unsafe {
            RemovePropW(id as _, tag.as_ptr());
            RemovePropW(id as _, hash_tag.as_ptr());
            RemovePropW(id as _, pid_tag.as_ptr());
        }
        let row = crate::db::region_ownership_get(id)
            .unwrap()
            .expect("recorded ownership row");
        let listed = repair_recorded_row(false, &row);
        let line = listed.line(false);
        assert!(
            line.starts_with("would clear recorded Planor hiding region rects="),
            "{line}"
        );
        assert!(line.contains(&format!("hwnd={id:#x}")), "{line}");
        assert!(
            line.contains("(0,61,973,1148)") || expected.is_empty(),
            "listing includes the rect list: {line}"
        );
        let listed_all = repair_marked_regions(false);
        assert!(
            listed_all.iter().any(|o| o.hwnd == id),
            "repair-regions listing includes the recorded window"
        );
        assert_eq!(
            crate::region::current_rects_for_test(id),
            Some(expected.clone()),
            "listing must not clear"
        );
        let confirmed = repair_recorded_row(true, &row);
        assert!(confirmed.cleared, "{}", confirmed.line(true));
        assert!(
            confirmed
                .line(true)
                .starts_with("cleared recorded Planor hiding region rects="),
            "{}",
            confirmed.line(true)
        );
        assert_ne!(
            crate::region::current_rects_for_test(id),
            Some(expected.clone()),
            "confirm clears the recorded region"
        );
        assert_eq!(
            crate::db::region_ownership_get(id).unwrap().unwrap().state,
            crate::db::REGION_STATE_CLEARED
        );

        // Unrecorded suspicious region: no row, no marker.
        let win2 = test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-repair-unrecorded",
            (-32000, -32000, 973, 1148),
        );
        let id2 = win2.id;
        test_windows::mark_detector_visible_for_test(id2);
        let token2 = crate::region::next_region_token();
        crate::region::request_install(id2, token2, a3_shape_from_monitors().0);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while marker(id2) as u64 != token2 || region_kind(id2) == 0 {
            assert!(std::time::Instant::now() < until, "install2 did not finish");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        while crate::region::coordinator_busy(id2) || !crate::region::coordinator_owns_for_test(id2)
        {
            assert!(std::time::Instant::now() < until, "owner2 not recorded");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        unsafe {
            RemovePropW(id2 as _, tag.as_ptr());
            RemovePropW(id2 as _, hash_tag.as_ptr());
            RemovePropW(id2 as _, pid_tag.as_ptr());
        }
        let _ = crate::db::region_ownership_delete(id2);
        let info = detect_unmarked_damaged_region(id2).expect("unrecorded A3 region detected");
        let listed = repair_unrecorded_damaged(false, &info);
        let line = listed.line(false);
        assert!(
            line.contains("UNRECORDED suspicious hiding region"),
            "{line}"
        );
        assert!(line.contains(&format!("hwnd={id2:#x}")), "{line}");
        assert!(
            line.contains("rects=["),
            "listing has the rect list: {line}"
        );
        assert_eq!(
            crate::region::current_rects_for_test(id2),
            Some(expected.clone()),
            "listing must not clear an unrecorded region"
        );
        let confirmed = repair_unrecorded_damaged(true, &info);
        assert!(confirmed.cleared, "{}", confirmed.line(true));
        assert!(
            confirmed
                .line(true)
                .contains("cleared UNRECORDED suspicious hiding region rects="),
            "{}",
            confirmed.line(true)
        );
        assert_ne!(
            crate::region::current_rects_for_test(id2),
            Some(expected),
            "confirm clears the unrecorded region"
        );
    }
}

#[cfg(test)]
mod placement_error_tests {
    use super::*;

    /// A denied move becomes a `uipi_denied` row with the window and the Win32 code; the same error repeated inside
    /// the rate-limit window is stored once; a window that already went (ERROR_INVALID_WINDOW_HANDLE) is not stored.
    #[test]
    fn placement_errors_are_recorded_as_uipi_denials_and_gone_windows_are_ignored() {
        let db =
            std::env::temp_dir().join(format!("planor-win32-errors-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        crate::db::open_or_create(&db).unwrap();
        crate::db::set_test_exception_db(Some(db.clone()));
        record_place_error(
            Some(77),
            &io::Error::from_raw_os_error(5),
            "SetWindowPos (async move/park) failed",
        );
        record_place_error(
            Some(77),
            &io::Error::from_raw_os_error(5),
            "SetWindowPos (async move/park) failed",
        );
        record_place_error(
            Some(78),
            &io::Error::from_raw_os_error(1400),
            "window already gone",
        );
        crate::db::set_test_exception_db(None);
        let out = crate::db::run_premade_query(&db, "crashes", None, 20).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rows = v["rows"].as_array().expect("crashes rows");
        assert_eq!(
            rows.len(),
            1,
            "one denied move is stored once and a gone window is skipped: {out}"
        );
        assert_eq!(rows[0]["kind"], "uipi_denied");
        assert_eq!(rows[0]["hwnd"], 77);
        assert_eq!(rows[0]["error_code"], 5);
        assert_eq!(rows[0]["location"], "win32::place");
        let _ = std::fs::remove_file(&db);
    }
}

#[cfg(test)]
mod hung_park_region_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    enum Cmd {
        ProbeRegion,
        SetParked(u64),
        Stop,
    }

    /// A real window on a thread that never pumps Windows messages: cross-thread `SendMessage`
    /// and `SetWindowRgn` block on it, like a hung browser.
    struct HungWindow {
        id: isize,
        cmds: mpsc::Sender<Cmd>,
        replies: mpsc::Receiver<bool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl HungWindow {
        fn spawn() -> Self {
            Self::spawn_with_region(true)
        }

        fn spawn_with_region(app_region: bool) -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
            let (reply_tx, reply_rx) = mpsc::channel::<bool>();
            let (ready_tx, ready_rx) = mpsc::channel::<(isize, bool)>();
            let join = std::thread::spawn(move || unsafe {
                let hwnd = match super::test_windows::create_guarded_window(
                    "STATIC",
                    "planor-hung-region-test",
                    WS_POPUP,
                    0,
                    64,
                    64,
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = ready_tx.send((0, false));
                        return;
                    }
                };
                let ok = !hwnd.is_null();
                // The application may own a shape region of its own (8x8).
                let region_set = ok
                    && (!app_region || {
                        let region = CreateRectRgn(0, 0, 8, 8);
                        SetWindowRgn(hwnd, region, 0) != 0
                    });
                let _ = ready_tx.send((hwnd as isize, region_set));
                if !ok {
                    return;
                }
                // Never call GetMessage/PeekMessage/DispatchMessage: the window stays hung.
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        Cmd::ProbeRegion => {
                            let probe = CreateRectRgn(0, 0, 1, 1);
                            let nonzero = GetWindowRgn(hwnd, probe) != 0;
                            DeleteObject(probe as _);
                            let _ = reply_tx.send(nonzero);
                        }
                        Cmd::SetParked(token) => {
                            let rgn = CreateRectRgn(0, 0, 8, 8);
                            let ok = SetWindowRgn(hwnd, rgn, 0) != 0;
                            if ok {
                                let tag = crate::region::parked_region_tag();
                                SetPropW(hwnd, tag.as_ptr(), token as usize as _);
                            }
                            let _ = reply_tx.send(ok);
                        }
                        Cmd::Stop => {
                            super::test_windows::verify_test_window_safe(
                                hwnd as isize,
                                "HungWindow",
                            );
                            DestroyWindow(hwnd);
                            break;
                        }
                    }
                }
            });
            let (id, region_set) = ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("hung test window thread must report");
            assert!(id != 0 && region_set, "test window with an app region");
            Self {
                id,
                cmds: cmd_tx,
                replies: reply_rx,
                join: Some(join),
            }
        }

        /// Ask the owning (non-pumping) thread whether the window still has a region.
        fn has_region(&self) -> bool {
            self.cmds.send(Cmd::ProbeRegion).unwrap();
            self.replies
                .recv_timeout(Duration::from_secs(5))
                .expect("region probe reply")
        }

        /// Install a Planor-marked region on the owning thread (no cross-thread send).
        fn set_parked_region(&self, token: u64) -> bool {
            self.cmds.send(Cmd::SetParked(token)).unwrap();
            self.replies
                .recv_timeout(Duration::from_secs(5))
                .expect("set parked region reply")
        }
    }

    impl Drop for HungWindow {
        fn drop(&mut self) {
            let _ = self.cmds.send(Cmd::Stop);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            super::test_windows::forget_test_window(self.id);
            PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|p| p.0 != self.id);
        }
    }

    fn parked_entry(physical: Rect, stake: bool) -> ParkedWin {
        ParkedWin {
            delta: (0, 0, 0, 0),
            since: if stake {
                Instant::now() - Duration::from_secs(2)
            } else {
                Instant::now()
            },
            logical: physical,
            physical,
            region_seq: None,
            region_shape: None,
        }
    }

    #[test]
    fn a_skipped_hung_park_preserves_the_app_region_and_never_blocks_unpark_or_frame() {
        let win = HungWindow::spawn();
        let id = win.id;
        let park = Rect {
            x: 0,
            y: 0,
            w: 64,
            h: 64,
        };
        // A legacy/skipped park entry has no region token (`region_seq` None).
        PARKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, parked_entry(park, false)));
        let started = Instant::now();
        unpark(id);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "unpark must not block the render path on a hung window: {:?}",
            started.elapsed()
        );
        assert!(
            PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .all(|p| p.0 != id),
            "unpark forgets the park"
        );
        assert!(
            win.has_region(),
            "an unmarked application-owned region must stay, even after the queued clear runs"
        );
        let observe_until = Instant::now() + Duration::from_millis(50);
        while Instant::now() < observe_until {
            assert!(
                win.has_region(),
                "the background clear must not remove an application-owned region"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // `frame` (render thread) drops a stale self-moved park: that path must not call
        // SetWindowRgn either. The fake physical position disagrees with the real 64x64 window.
        PARKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, parked_entry(Rect { x: 5000, ..park }, true)));
        let started = Instant::now();
        let _ = frame(id);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "frame must queue region clears off the render thread: {:?}",
            started.elapsed()
        );
        assert!(
            PARKED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .all(|p| p.0 != id),
            "a stale self-moved park is forgotten"
        );
        let observe_until = Instant::now() + Duration::from_millis(50);
        while Instant::now() < observe_until {
            assert!(win.has_region(), "the app region is still preserved");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(win.has_region(), "the app region is still preserved");
    }

    #[test]
    fn a_hung_window_install_probe_fails_and_never_gets_a_new_region() {
        let win = HungWindow::spawn_with_region(false);
        let id = win.id;
        let token = crate::region::next_region_token();
        let shape = crate::region::RegionShape {
            outer: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 64,
            }],
        };
        let started = Instant::now();
        crate::region::request_install(id, token, shape);
        let until = Instant::now() + Duration::from_secs(2);
        while crate::region::install_pending(id) {
            assert!(Instant::now() < until, "hung install probe did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "the bounded install probe must drop a hung window promptly: {:?}",
            started.elapsed()
        );
        unsafe {
            let tag = crate::region::parked_region_tag();
            let hash_tag = crate::region::parked_region_hash_tag();
            assert!(
                GetPropW(id as _, tag.as_ptr()).is_null(),
                "a hung window never gets the Planor marker"
            );
            assert!(
                GetPropW(id as _, hash_tag.as_ptr()).is_null(),
                "a hung window never gets the region hash property"
            );
        }
        assert!(!win.has_region(), "a hung window gets no new region");
        assert!(
            !crate::region::has_parked_region(id),
            "the probe-failed install is dropped"
        );
        assert!(crate::region::restore_quiescent(id));
    }

    /// A repark over an app-replaced region keeps the app region and removes only our properties.
    #[test]
    fn repark_over_app_replaced_region_keeps_app_region_real_window() {
        with_region_park(true, || {
            let win = super::test_windows::PumpWindow::spawn(None);
            let id = win.id;
            let shape = crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 64,
                }],
            };
            let first = crate::region::next_region_token();
            crate::region::request_install(id, first, shape.clone());
            let until = Instant::now() + Duration::from_secs(2);
            while !crate::region::has_parked_region(id) {
                assert!(Instant::now() < until, "first park did not install");
                std::thread::sleep(Duration::from_millis(2));
            }
            unsafe {
                let app = CreateRectRgn(0, 0, 16, 16);
                assert_ne!(SetWindowRgn(id as _, app, 0), 0, "app region set");
            }
            let second = crate::region::next_region_token();
            crate::region::request_install(id, second, shape);
            let until = Instant::now() + Duration::from_secs(2);
            while crate::region::has_parked_region(id) {
                assert!(Instant::now() < until, "repark did not release stale props");
                std::thread::sleep(Duration::from_millis(2));
            }
            unsafe {
                let hash_tag = crate::region::parked_region_hash_tag();
                assert!(GetPropW(id as _, hash_tag.as_ptr()).is_null());
                let mut box_ = RECT::default();
                let kind = GetWindowRgnBox(id as _, &mut box_);
                assert_ne!(kind, 0, "app region must stay set");
                assert_eq!(
                    (box_.right - box_.left, box_.bottom - box_.top),
                    (16, 16),
                    "repark preserves the app's region shape"
                );
            }
        });
    }

    #[test]
    fn unpark_carries_the_removed_parks_token_and_stale_clear_keeps_a_newer_park() {
        let win = super::test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let shape = crate::region::RegionShape {
            outer: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 64,
            }],
        };
        let entry = |token: u64| ParkedWin {
            delta: (0, 0, 0, 0),
            since: Instant::now(),
            logical: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            physical: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            region_seq: Some(token),
            region_shape: Some(shape.clone()),
        };
        let wait_marker = |want: u64| {
            let tag = crate::region::parked_region_tag();
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let marker = unsafe { GetPropW(id as _, tag.as_ptr()) as usize as u64 };
                if marker == want {
                    return;
                }
                assert!(
                    Instant::now() < until,
                    "marker did not reach {want}: saw {marker}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let has_region = || unsafe {
            let probe = CreateRectRgn(0, 0, 1, 1);
            let has = GetWindowRgn(id as _, probe) != 0;
            DeleteObject(probe as _);
            has
        };

        let first = crate::region::next_region_token();
        PARKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, entry(first)));
        crate::region::request_install(id, first, shape.clone());
        wait_marker(first);
        let until = Instant::now() + Duration::from_secs(2);
        while !has_region() {
            assert!(
                Instant::now() < until,
                "first park region did not install after its marker"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(has_region(), "first park region installed");
        // Remove the old PARKED entry and hold its token, like unpark does before queueing.
        let removed = take_parked(id).expect("removed park entry");
        assert_eq!(removed.region_seq, Some(first));
        // Repark with a newer token before the old clear is queued.
        let second = crate::region::next_region_token();
        PARKED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, entry(second)));
        crate::region::request_install(id, second, shape);
        wait_marker(second);
        let until = Instant::now() + Duration::from_secs(2);
        while crate::region::install_pending(id) || !has_region() {
            assert!(
                Instant::now() < until,
                "newer parked region did not finish installing"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let removed_token = removed.region_seq.expect("removed park token");
        queue_region_clear(id, removed_token);
        let stale = crate::region::request_clear(id, removed_token, true).expect("stale ticket");
        assert!(
            !crate::region::wait_clear(stale, Duration::from_millis(200)),
            "the old park's clear is rejected as stale"
        );
        assert!(
            has_region(),
            "the old park's clear must not remove the newer park's region"
        );

        let started = Instant::now();
        unpark(id);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "unpark must stay non-blocking: {:?}",
            started.elapsed()
        );
        let until = Instant::now() + Duration::from_secs(2);
        let tag = crate::region::parked_region_tag();
        while has_region() || unsafe { !GetPropW(id as _, tag.as_ptr()).is_null() } {
            assert!(
                Instant::now() < until,
                "unpark did not clear the park region and marker"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            unsafe { GetPropW(id as _, tag.as_ptr()).is_null() },
            "unpark removes the marker with the region"
        );
    }

    #[test]
    fn unpark_confirmed_waits_for_responsive_clear_and_times_out_on_hung_window() {
        with_region_park(true, || {
            // Responsive window: unpark_confirmed waits for the region worker, then clears PARKED.
            let win = super::test_windows::PumpWindow::spawn(None);
            let id = win.id;
            let token = crate::region::next_region_token();
            let shape = crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 64,
                }],
            };
            crate::region::request_install(id, token, shape.clone());
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                let tag = crate::region::parked_region_tag();
                let marker = unsafe { GetPropW(id as _, tag.as_ptr()) as usize as u64 };
                if marker == token && !crate::region::install_pending(id) {
                    break;
                }
                assert!(Instant::now() < until, "parked region did not install");
                std::thread::sleep(Duration::from_millis(2));
            }
            PARKED.lock().unwrap_or_else(|e| e.into_inner()).push((
                id,
                ParkedWin {
                    delta: (0, 0, 0, 0),
                    since: Instant::now(),
                    logical: Rect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                    },
                    physical: Rect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                    },
                    region_seq: Some(token),
                    region_shape: Some(shape),
                },
            ));
            assert!(
                unpark_confirmed(id, Duration::from_secs(10)),
                "a responsive window's region clear must be confirmed"
            );
            assert!(
                PARKED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .all(|p| p.0 != id),
                "unpark forgets the parked entry"
            );
            unsafe {
                let tag = crate::region::parked_region_tag();
                assert!(
                    GetPropW(id as _, tag.as_ptr()).is_null(),
                    "the marker is gone after confirmed clear"
                );
            }
            drop(win);

            // Hung window: register a confirmed owner token without waiting on the hung window's
            // probe, then verify unpark_confirmed actually waits for the hung clear, times out
            // within the bound, and keeps the marker/region.
            let hwin = HungWindow::spawn();
            let hid = hwin.id;
            let htoken = crate::region::next_region_token();
            assert!(hwin.set_parked_region(htoken));
            let hshape = crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 64,
                }],
            };
            crate::region::test_hooks::force_install_outcome(
                hid,
                crate::region::InstallOutcome::Installed(Default::default()),
            );
            crate::region::request_install(hid, htoken, hshape);
            let until = Instant::now() + Duration::from_secs(10);
            while crate::region::install_pending(hid)
                || !crate::region::coordinator_owns_for_test(hid)
            {
                assert!(
                    Instant::now() < until,
                    "hung window's forced install did not settle"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            PARKED.lock().unwrap_or_else(|e| e.into_inner()).push((
                hid,
                ParkedWin {
                    delta: (0, 0, 0, 0),
                    since: Instant::now(),
                    logical: Rect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                    },
                    physical: Rect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                    },
                    region_seq: Some(htoken),
                    region_shape: None,
                },
            ));
            let started = Instant::now();
            assert!(
                !unpark_confirmed(hid, Duration::from_millis(250)),
                "a hung window's region clear must not be reported as confirmed"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the hung confirmation wait must time out within the bound: {:?}",
                started.elapsed()
            );
            unsafe {
                let tag = crate::region::parked_region_tag();
                assert!(
                    !GetPropW(hid as _, tag.as_ptr()).is_null(),
                    "the hung window keeps its marker for recovery"
                );
            }
            assert!(
                hwin.has_region(),
                "the hung region stays until it can clear"
            );
        });
    }

    /// Restoration must return false while an install for the HWND is queued or running, even
    /// before any marker is visible and even with no park token in PARKED.
    #[test]
    fn restore_returns_false_while_an_install_is_pending_before_any_marker_is_visible() {
        with_region_park(true, || {
            let win = HungWindow::spawn_with_region(false);
            let id = win.id;
            let token = crate::region::next_region_token();
            let shape = crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 64,
                }],
            };
            crate::region::request_install(id, token, shape);
            assert!(
                !crate::region::has_parked_region(id),
                "precondition: the install has not set a marker yet"
            );
            assert!(
                crate::region::install_pending(id),
                "the coordinator reports the queued/running install"
            );
            let started = Instant::now();
            assert!(
                !unpark_confirmed(id, Duration::from_millis(250)),
                "restoration must fail while an install is pending, without a token or marker"
            );
            assert!(
                started.elapsed() < Duration::from_millis(150),
                "pending-install check must not wait on the region worker: {:?}",
                started.elapsed()
            );
        });
    }
}

#[cfg(test)]
mod user_motion_tests {
    use super::*;
    #[test]
    fn the_saved_setting_wins_over_the_one_this_program_switched_off() {
        // No backup: what Windows reports is the user's own choice.
        assert!(user_motion(true, None));
        assert!(!user_motion(false, None));
        // A backup exists, so the current value is the one a Planor daemon set: the user's is the saved one.
        let on = AnimationBackup {
            min_animate: true,
            client_area: true,
        };
        let off = AnimationBackup {
            min_animate: false,
            client_area: false,
        };
        assert!(
            user_motion(false, Some(on)),
            "daemon switched it off, the user had it on"
        );
        assert!(!user_motion(true, Some(off)), "the user had it off already");
    }
}

#[cfg(test)]
mod maximize_intercept_tests {
    use super::*;

    const HTCLIENT: i32 = 1;

    #[test]
    fn managed_click_action_maximizes_on_the_button_or_a_caption_double_click() {
        let id = 4242isize;
        // The maximize button: maximize at once.
        assert_eq!(
            managed_click_action(HTMAXBUTTON, id, 100, 20, 1_000, None, 500, 4, 4),
            (ManagedClick::Maximize, None)
        );
        // Client area (not the caption, not the button): passes through and remembers nothing.
        assert_eq!(
            managed_click_action(HTCLIENT, id, 100, 200, 1_000, None, 500, 4, 4),
            (ManagedClick::Pass, None)
        );
        // The first caption click passes through (it selects the window) and is remembered.
        let first = managed_click_action(HTCAPTION, id, 500, 30, 1_000, None, 500, 4, 4);
        assert_eq!(first.0, ManagedClick::Pass);
        let rec = first.1.expect("first caption click remembered");
        // Second click inside the double-click time and box on the same window: maximize.
        assert_eq!(
            managed_click_action(HTCAPTION, id, 501, 31, 1_300, Some(rec), 500, 4, 4),
            (ManagedClick::Maximize, None)
        );
        // Too late: a new first click.
        let late = managed_click_action(HTCAPTION, id, 501, 31, 1_600, Some(rec), 500, 4, 4);
        assert_eq!(late.0, ManagedClick::Pass);
        assert!(late.1.is_some());
        // Another window's caption click is not a double-click on the first one.
        let other = managed_click_action(HTCAPTION, 77, 501, 31, 1_300, Some(rec), 500, 4, 4);
        assert_eq!(other.0, ManagedClick::Pass);
        // Same window but outside the double-click box: a new click.
        let far = managed_click_action(HTCAPTION, id, 900, 30, 1_300, Some(rec), 500, 4, 4);
        assert_eq!(far.0, ManagedClick::Pass);
        // The close and minimize buttons keep Windows' own behaviour.
        assert_eq!(
            managed_click_action(20, id, 300, 20, 1_000, None, 500, 4, 4),
            (ManagedClick::Pass, None)
        );
    }
}

#[cfg(test)]
mod min_size_tests {
    use super::*;

    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn min_size_answers_the_query_or_the_learned_value_or_the_fallback() {
        assert_eq!(
            min_size_or_learned(Some((300, 200)), Some((900, 900))),
            (300, 200),
            "the app's own answer wins"
        );
        assert_eq!(
            min_size_or_learned(None, Some((640, 480))),
            (640, 480),
            "an app that does not answer keeps its learned minimum"
        );
        assert_eq!(
            min_size_or_learned(None, None),
            (1, 1),
            "nothing learned: the 1 px fallback"
        );
    }

    #[test]
    fn learning_remembers_an_apps_minimum_and_ignores_the_1_px_fallback() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let key = ("planor-test-learn.exe", "PlanorTestLearnClass");
        assert!(
            !remember_min_size(key.0, key.1, 1, 1),
            "the 1 px fallback is not a learned minimum"
        );
        assert_eq!(learned_min_size(key.0, key.1), None);
        assert!(
            remember_min_size(key.0, key.1, 640, 480),
            "a real answer is new"
        );
        assert_eq!(
            learned_min_size("PLANOR-TEST-LEARN.EXE", key.1),
            Some((640, 480)),
            "the process name matches case-insensitively"
        );
        assert!(
            !remember_min_size(key.0, key.1, 640, 480),
            "the same value again is not new"
        );
        assert!(
            remember_min_size(key.0, key.1, 800, 600),
            "a changed minimum is learned again"
        );
        assert_eq!(
            min_size_or_learned(None, learned_min_size(key.0, key.1)),
            (800, 600),
            "a hung window of the app then answers the learned minimum"
        );
    }

    #[test]
    fn loading_learned_sizes_seeds_the_cache() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        load_learned_min_sizes(vec![(
            "load-test.exe".into(),
            "LoadTestClass".into(),
            512,
            384,
        )]);
        assert_eq!(
            learned_min_size("load-test.exe", "LoadTestClass"),
            Some((512, 384))
        );
        assert_eq!(learned_min_size("other.exe", "LoadTestClass"), None);
    }
}

#[cfg(test)]
mod planor_class_tests {
    use super::planor_ui_class;

    #[test]
    fn planor_ui_classes_are_not_occluders_but_test_windows_are_foreign() {
        for ui in [
            "Planor.Composition",
            "Planor.Note",
            "PlanorSettings",
            "Planor.Guide",
        ] {
            assert!(planor_ui_class(ui), "{ui} is Planor own UI");
        }
        for foreign in [
            "PlanorSentinel_p42",
            "PlanorVideoTest",
            "Notepad",
            "Chrome_WidgetWin_1",
        ] {
            assert!(
                !planor_ui_class(foreign),
                "{foreign} is an ordinary window to the real daemon"
            );
        }
    }
}

#[cfg(test)]
mod note_hotkey_tests {
    use super::note_hotkey_enabled;

    #[test]
    fn win_w_note_hotkey_follows_both_diagnostics_enabled_and_win_w_enabled() {
        let parse = |t: &str| toml::from_str::<toml::Value>(t).unwrap();
        assert!(note_hotkey_enabled(&parse(
            "[diagnostics]\nenabled = true\nwin_w_enabled = true\n"
        )));
        assert!(note_hotkey_enabled(&parse(
            "[diagnostics]\nenabled = true\n"
        )));
        assert!(!note_hotkey_enabled(&parse(
            "[diagnostics]\nenabled = true\nwin_w_enabled = false\n"
        )));
        assert!(!note_hotkey_enabled(&parse(
            "[diagnostics]\nenabled = false\nwin_w_enabled = true\n"
        )));
    }
}

#[cfg(test)]
mod drag_alpha_win32_tests {
    use super::*;
    use crate::alpha::{capture_original, request_apply, request_restore, restored_settled};
    use crate::backend::{Win32Backend, WindowBackend};
    use std::time::{Duration, Instant};

    fn poll_until(mut cond: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn ex_style(id: isize) -> u32 {
        unsafe { GetWindowLongPtrW(id as _, GWL_EXSTYLE) as u32 }
    }
    fn layered(id: isize) -> Option<(u32, u8, u32)> {
        let mut color = 0u32;
        let mut alpha = 0u8;
        let mut flags = 0u32;
        let ok = unsafe { GetLayeredWindowAttributes(id as _, &mut color, &mut alpha, &mut flags) };
        (ok != 0).then_some((color, alpha, flags))
    }

    #[test]
    fn real_window_alpha_set_and_restore_keeps_exact_ex_style() {
        let win = test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let original = ex_style(id) | 0x10; // an extra original bit proves exact equality
        unsafe { SetWindowLongPtrW(id as _, GWL_EXSTYLE, original as isize) };
        let saved = capture_original(id, std::process::id()).expect("plain window capturable");
        assert_eq!(saved.ex_style, original);
        assert!(saved.layered.is_none());
        request_apply(id, saved.clone(), 217);
        assert!(
            poll_until(|| layered(id).is_some_and(|(_, a, f)| a == 217 && f & LWA_ALPHA != 0)),
            "alpha applied to the real window"
        );
        assert_ne!(ex_style(id) & WS_EX_LAYERED, 0);
        request_restore(id, saved.clone());
        assert!(poll_until(|| restored_settled(id, &saved)));
        assert_eq!(
            ex_style(id),
            original,
            "exact original GWL_EXSTYLE restored"
        );
        assert_eq!(ex_style(id) & WS_EX_LAYERED, 0);
    }

    #[test]
    fn already_layered_plain_alpha_is_overridden_and_exactly_restored() {
        let win = test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let ex = ex_style(id) | WS_EX_LAYERED;
        unsafe {
            SetWindowLongPtrW(id as _, GWL_EXSTYLE, ex as isize);
            assert_ne!(SetLayeredWindowAttributes(id as _, 0, 180, LWA_ALPHA), 0);
        }
        let saved = capture_original(id, std::process::id()).expect("plain layered capturable");
        assert_eq!(saved.layered.as_ref().unwrap().alpha, 180);
        request_apply(id, saved.clone(), 217);
        assert!(
            poll_until(|| layered(id).is_some_and(|(_, a, _)| a == 217)),
            "alpha overridden"
        );
        request_restore(id, saved.clone());
        assert!(poll_until(|| restored_settled(id, &saved)));
        assert_eq!(ex_style(id), ex, "exact original ex-style restored");
        let (color, alpha, flags) = layered(id).expect("still layered");
        assert_eq!((color, alpha, flags), (0, 180, LWA_ALPHA));
    }

    #[test]
    fn already_layered_colorkey_window_is_skipped() {
        let win = test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let ex = ex_style(id) | WS_EX_LAYERED;
        unsafe {
            SetWindowLongPtrW(id as _, GWL_EXSTYLE, ex as isize);
            assert_ne!(
                SetLayeredWindowAttributes(id as _, 0x0011_2233, 128, LWA_COLORKEY | LWA_ALPHA),
                0
            );
        }
        assert!(
            capture_original(id, std::process::id()).is_none(),
            "a colour-key layered window is unsafe and skipped"
        );
        let backend = Win32Backend;
        assert!(backend.drag_alpha_capture(id).is_none());
        assert_eq!(ex_style(id), ex);
        let (color, alpha, flags) = layered(id).expect("still layered");
        assert_eq!(
            (color, alpha, flags),
            (0x0011_2233, 128, LWA_COLORKEY | LWA_ALPHA)
        );
    }

    #[test]
    fn unresponsive_window_fails_the_2ms_probe_and_is_not_changed() {
        let mut win = test_windows::PumpWindow::spawn(None);
        let id = win.id;
        let before = ex_style(id);
        let saved = capture_original(id, std::process::id()).expect("plain window capturable");
        win.suspend();
        let started = Instant::now();
        request_apply(id, saved.clone(), 217);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "request_apply must not block the caller"
        );
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(ex_style(id), before, "suspended window must not be written");
        assert!(layered(id).is_none());
        win.resume();
        request_restore(id, saved.clone());
        assert!(poll_until(|| restored_settled(id, &saved)));
    }
}
