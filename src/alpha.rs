//! Drag-window translucency (`animation.drag_opacity`) with a recoverable foreign ex-style change.
//!
//! While a mouse click-drag, touchpad drag or tab tear-off is held, the dragged window alone is
//! drawn translucent by setting `WS_EX_LAYERED` and `SetLayeredWindowAttributes(..., LWA_ALPHA)`.
//! The original ex-style and (when it was already layered with a plain alpha) its layered
//! attributes are recorded in the recovery journal BEFORE the first write. Every foreign write
//! runs on a small bounded worker pool after a bounded `WM_NULL` probe (`ALPHA_PROBE_MS`), so a
//! hung app never blocks the daemon or render thread. Restoration puts back the exact original
//! ex-style and layered attributes; the crash/stop path is driven by `Saved::drag_alpha` in the
//! recovery journal.
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HWND, SetLastError},
    System::Threading::OpenMutexW,
    UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowThreadProcessId,
        IsWindow, LWA_ALPHA, LWA_COLORKEY, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
        WS_EX_LAYERED,
    },
};

/// Bounded responsiveness probe before any foreign style/alpha write (same 2 ms probe as placement).
pub(crate) const ALPHA_PROBE_MS: u32 = 2;
/// Bounded worker pool size: a hung app can pin at most this many workers.
pub(crate) const ALPHA_WORKER_LIMIT: usize = 2;

/// Original layered attributes of a window that already had `WS_EX_LAYERED` with a plain
/// `LWA_ALPHA` (never a color key or per-pixel alpha: those windows are skipped).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LayeredAttributes {
    pub flags: u32,
    pub color_key: u32,
    pub alpha: u8,
}

/// The exact original window state recorded in the recovery journal before the first write.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragAlphaSaved {
    #[serde(default)]
    pub pid: u32,
    pub ex_style: u32,
    #[serde(default)]
    pub layered: Option<LayeredAttributes>,
}

/// Hidden opt-out value: `PLANOR_DRAG_ALPHA=0` disables the translucent dragged window.
pub(crate) fn drag_alpha_opt_out_env(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "0")
}

fn env_opt_out() -> bool {
    static OPT_OUT: OnceLock<bool> = OnceLock::new();
    *OPT_OUT
        .get_or_init(|| drag_alpha_opt_out_env(std::env::var("PLANOR_DRAG_ALPHA").ok().as_deref()))
}

/// Whether the dragged-window translucency is on for this `animation.drag_opacity` value.
/// The hidden env opt-out and `drag_opacity = 1.0` keep the old opaque behavior.
pub(crate) fn enabled_for(drag_opacity: f32) -> bool {
    !env_opt_out() && drag_opacity.clamp(0.2, 1.0) < 1.0
}

/// Alpha byte sent to `SetLayeredWindowAttributes`: `round(drag_opacity * 255)`, 0.2..1.0.
pub(crate) fn target_alpha(drag_opacity: f32) -> u8 {
    (drag_opacity.clamp(0.2, 1.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// UWP / ApplicationFrameHost windows are not safe for a foreign ex-style write.
pub(crate) fn unsafe_window_kind(process: &str, class: &str) -> bool {
    let p = process.to_ascii_lowercase();
    p == "applicationframehost.exe"
        || class.eq_ignore_ascii_case("ApplicationFrameWindow")
        || class.eq_ignore_ascii_case("Windows.UI.Core.CoreWindow")
}

/// True when the window rectangle fills a monitor (a fullscreen window is skipped).
pub(crate) fn rect_fills_monitor(frame: planor::Rect, monitor: planor::Rect) -> bool {
    frame.x <= monitor.x + 2
        && frame.y <= monitor.y + 2
        && frame.x + frame.w >= monitor.x + monitor.w - 2
        && frame.y + frame.h >= monitor.y + monitor.h - 2
}

/// Read the current ex-style and layered attributes. `None` means unsafe to touch: a window that
/// already uses `WS_EX_LAYERED` with a color key or per-pixel alpha (`GetLayeredWindowAttributes`
/// fails for `UpdateLayeredWindow` windows), or a failed query.
pub(crate) fn capture_original(id: isize, pid: u32) -> Option<DragAlphaSaved> {
    unsafe {
        let h = id as HWND;
        if IsWindow(h) == 0 {
            return None;
        }
        let ex_style = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex_style & WS_EX_LAYERED != 0 {
            let mut color_key = 0u32;
            let mut alpha = 0u8;
            let mut flags = 0u32;
            if GetLayeredWindowAttributes(h, &mut color_key, &mut alpha, &mut flags) == 0 {
                // Per-pixel alpha via UpdateLayeredWindow (or an unknown layered style): skip.
                return None;
            }
            if flags & LWA_COLORKEY != 0 || flags & LWA_ALPHA == 0 {
                // A color-key layered window cannot safely carry an alpha override.
                return None;
            }
            Some(DragAlphaSaved {
                pid,
                ex_style,
                layered: Some(LayeredAttributes {
                    flags,
                    color_key,
                    alpha,
                }),
            })
        } else {
            Some(DragAlphaSaved {
                pid,
                ex_style,
                layered: None,
            })
        }
    }
}

fn window_matches(id: isize, saved: &DragAlphaSaved) -> bool {
    unsafe {
        let h = id as HWND;
        if IsWindow(h) == 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        saved.pid == 0 || pid == saved.pid
    }
}

fn set_ex_style(id: isize, ex_style: u32) -> bool {
    unsafe {
        SetLastError(0);
        let prev = SetWindowLongPtrW(id as HWND, GWL_EXSTYLE, ex_style as isize);
        prev != 0 || GetLastError() == 0
    }
}

fn frame_changed(id: isize) {
    unsafe {
        SetWindowPos(
            id as HWND,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

fn apply_now(id: isize, saved: &DragAlphaSaved, alpha: u8) {
    let h = id as HWND;
    let style_changed = saved.ex_style & WS_EX_LAYERED == 0;
    if style_changed {
        if !set_ex_style(id, saved.ex_style | WS_EX_LAYERED) {
            return;
        }
        frame_changed(id);
    }
    let start = saved.layered.as_ref().map(|l| l.alpha).unwrap_or(255);
    // Cheap fade-in: a few bounded steps on the worker, never on the daemon or render thread.
    let steps: [(u8, u64); 3] = [
        (lerp_u8(start, alpha, 1, 3), 4),
        (lerp_u8(start, alpha, 2, 3), 4),
        (alpha, 0),
    ];
    for (step, pause_ms) in steps {
        if !window_matches(id, saved) {
            return;
        }
        if unsafe { SetLayeredWindowAttributes(h, 0, step, LWA_ALPHA) } == 0 && pause_ms == 0 {
            return;
        }
        if pause_ms > 0 {
            std::thread::sleep(Duration::from_millis(pause_ms));
        }
    }
}

fn restore_now(id: isize, saved: &DragAlphaSaved) {
    let h = id as HWND;
    let current_ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 };
    if let Some(orig) = &saved.layered {
        if current_ex != saved.ex_style && !set_ex_style(id, saved.ex_style) {
            return;
        }
        if current_ex != saved.ex_style {
            frame_changed(id);
        }
        // Cheap fade-out back toward the original alpha, then set the exact original attributes.
        let mut cur_alpha = 0u8;
        let mut cur_color = 0u32;
        let mut cur_flags = 0u32;
        if unsafe { GetLayeredWindowAttributes(h, &mut cur_color, &mut cur_alpha, &mut cur_flags) }
            != 0
            && cur_alpha < orig.alpha
        {
            let mid = lerp_u8(cur_alpha, orig.alpha, 1, 2);
            unsafe { SetLayeredWindowAttributes(h, orig.color_key, mid, orig.flags) };
            std::thread::sleep(Duration::from_millis(4));
        }
        unsafe {
            SetLayeredWindowAttributes(h, orig.color_key, orig.alpha, orig.flags);
        }
    } else {
        if current_ex & WS_EX_LAYERED != 0 {
            // Fade back to opaque in two cheap steps, then remove the layered style.
            let mut cur_color = 0u32;
            let mut cur_alpha = 0u8;
            let mut cur_flags = 0u32;
            if unsafe {
                GetLayeredWindowAttributes(h, &mut cur_color, &mut cur_alpha, &mut cur_flags)
            } != 0
                && cur_alpha < 255
            {
                let mid = lerp_u8(cur_alpha, 255, 1, 2);
                unsafe { SetLayeredWindowAttributes(h, 0, mid, LWA_ALPHA) };
                std::thread::sleep(Duration::from_millis(4));
            }
            unsafe { SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA) };
        }
        if current_ex != saved.ex_style {
            if !set_ex_style(id, saved.ex_style) {
                return;
            }
            frame_changed(id);
        }
    }
}

fn lerp_u8(from: u8, to: u8, num: i32, den: i32) -> u8 {
    let f = from as i32 + (to as i32 - from as i32) * num / den;
    f.clamp(0, 255) as u8
}

/// True when the window currently has the exact original ex-style and, when it was layered, the
/// exact original layered attributes (or the window is gone / its HWND was reused by another PID).
pub(crate) fn restored_original(id: isize, saved: &DragAlphaSaved) -> bool {
    unsafe {
        let h = id as HWND;
        if IsWindow(h) == 0 {
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        if saved.pid != 0 && pid != saved.pid {
            return true;
        }
        let ex_style = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex_style != saved.ex_style {
            return false;
        }
        match &saved.layered {
            None => ex_style & WS_EX_LAYERED == 0,
            Some(orig) => {
                if ex_style & WS_EX_LAYERED == 0 {
                    return false;
                }
                let mut color_key = 0u32;
                let mut alpha = 0u8;
                let mut flags = 0u32;
                if GetLayeredWindowAttributes(h, &mut color_key, &mut alpha, &mut flags) == 0 {
                    return false;
                }
                flags == orig.flags && color_key == orig.color_key && alpha == orig.alpha
            }
        }
    }
}

#[derive(Clone)]
enum Op {
    Apply { saved: DragAlphaSaved, alpha: u8 },
    Restore { saved: DragAlphaSaved },
}

#[derive(Default)]
struct WindowOp {
    desired: Option<(u64, Op)>,
    running: bool,
}

struct Inner {
    next_seq: u64,
    windows: HashMap<isize, WindowOp>,
}

struct AlphaSystem {
    inner: Mutex<Inner>,
    work_tx: Sender<isize>,
}

fn execute(id: isize, op: &Op) {
    // Bounded responsiveness probe before any foreign write: a hung/starting app is skipped.
    if !crate::win32::responds_within(id, ALPHA_PROBE_MS) {
        return;
    }
    let saved = match op {
        Op::Apply { saved, .. } | Op::Restore { saved } => saved,
    };
    if !window_matches(id, saved) {
        return;
    }
    match op {
        Op::Apply { saved, alpha } => apply_now(id, saved, *alpha),
        Op::Restore { saved } => restore_now(id, saved),
    }
}

fn worker_main(sys: &AlphaSystem, rx: Receiver<isize>) {
    while let Ok(id) = rx.recv() {
        loop {
            let job = {
                let mut g = sys.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Some(ws) = g.windows.get_mut(&id) else {
                    break;
                };
                match ws.desired.take() {
                    Some(job) => job,
                    None => {
                        ws.running = false;
                        break;
                    }
                }
            };
            execute(id, &job.1);
            let mut g = sys.inner.lock().unwrap_or_else(|e| e.into_inner());
            let more = g.windows.get(&id).is_some_and(|ws| ws.desired.is_some());
            if !more {
                if let Some(ws) = g.windows.get_mut(&id) {
                    ws.running = false;
                }
                break;
            }
        }
    }
}

fn system() -> &'static AlphaSystem {
    static SYS: OnceLock<&'static AlphaSystem> = OnceLock::new();
    *SYS.get_or_init(|| {
        let (tx, rx) = unbounded::<isize>();
        let sys: &'static AlphaSystem = Box::leak(Box::new(AlphaSystem {
            inner: Mutex::new(Inner {
                next_seq: 0,
                windows: HashMap::new(),
            }),
            work_tx: tx,
        }));
        for n in 0..ALPHA_WORKER_LIMIT {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("Planor.Alpha{n}"))
                .spawn(move || worker_main(sys, rx));
        }
        drop(rx);
        sys
    })
}

fn request(id: isize, op: Op) {
    let sys = system();
    let dispatch = {
        let mut g = sys.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.next_seq = g.next_seq.wrapping_add(1);
        let seq = g.next_seq;
        let ws = g.windows.entry(id).or_default();
        ws.desired = Some((seq, op));
        if !ws.running {
            ws.running = true;
            true
        } else {
            false
        }
    };
    if dispatch && sys.work_tx.send(id).is_err() {
        let mut g = sys.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ws) = g.windows.get_mut(&id) {
            ws.running = false;
        }
    }
}

/// Non-blocking: queue setting the dragged window translucent at `alpha`.
pub(crate) fn request_apply(id: isize, saved: DragAlphaSaved, alpha: u8) {
    request(id, Op::Apply { saved, alpha });
}

/// Non-blocking: queue restoring the exact original ex-style and layered attributes.
pub(crate) fn request_restore(id: isize, saved: DragAlphaSaved) {
    request(id, Op::Restore { saved });
}

fn busy(id: isize) -> bool {
    let sys = system();
    let g = sys.inner.lock().unwrap_or_else(|e| e.into_inner());
    g.windows
        .get(&id)
        .is_some_and(|ws| ws.running || ws.desired.is_some())
}

/// Restored to the exact original state AND no queued/running alpha operation remains for the HWND.
/// Clearing the journal record before the worker is idle could race a queued apply and leave the
/// window translucent after a crash.
pub(crate) fn restored_settled(id: isize, saved: &DragAlphaSaved) -> bool {
    restored_original(id, saved) && !busy(id)
}

/// Bounded wait until the window state matches `saved` and the worker has no pending op for it.
pub(crate) fn wait_restored(id: isize, saved: &DragAlphaSaved, timeout: Duration) -> bool {
    let until = Instant::now() + timeout;
    loop {
        if restored_settled(id, saved) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Whether this process has a running daemon holding the instance mutex.
pub(crate) fn daemon_instance_running() -> bool {
    unsafe {
        let name = crate::wide(&format!("Local\\Planor.Daemon{}", crate::instance()));
        let h = OpenMutexW(0x001F_0001, 0, name.as_ptr());
        if h.is_null() {
            false
        } else {
            CloseHandle(h);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_target_and_opt_out_rules() {
        assert_eq!(target_alpha(0.85), 217);
        assert_eq!(target_alpha(0.2), 51);
        assert_eq!(target_alpha(0.05), 51, "floor 0.2");
        assert_eq!(target_alpha(1.0), 255);
        assert!(drag_alpha_opt_out_env(Some("0")));
        assert!(drag_alpha_opt_out_env(Some(" 0 ")));
        assert!(!drag_alpha_opt_out_env(Some("1")));
        assert!(!drag_alpha_opt_out_env(None));
        assert!(enabled_for(0.85) || env_opt_out());
        assert!(!enabled_for(1.0), "drag_opacity 1.0 means off");
        assert!(unsafe_window_kind("applicationframehost.exe", "x"));
        assert!(unsafe_window_kind("x.exe", "ApplicationFrameWindow"));
        assert!(unsafe_window_kind("x.exe", "Windows.UI.Core.CoreWindow"));
        assert!(!unsafe_window_kind("chrome.exe", "Chrome_WidgetWin_1"));
        let mon = planor::Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        assert!(rect_fills_monitor(mon, mon));
        assert!(rect_fills_monitor(
            planor::Rect {
                x: 1,
                y: -1,
                w: 1920,
                h: 1200
            },
            mon
        ));
        assert!(!rect_fills_monitor(
            planor::Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140
            },
            mon
        ));
    }
}
