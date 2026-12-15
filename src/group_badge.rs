//! Centered OSD notification (#209): the "Group mode" notice and the directional arrows shown when a
//! fling moves a window or the view to another screen. A click-through, topmost, non-activating layered
//! window on its own thread. It sits in the middle of the monitor like an OSD, keeps a clear text label
//! for accessibility (the window title carries the same words), and falls back to a static card when
//! Windows animation effects are off.
use crate::theme;
use crate::wide;
use planor::Rect;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::*,
    },
};

pub const TEXT: &str = "Group mode";
pub const FLING_MS: u64 = 900;

/// Logical OSD card size (96 dpi), comfortable on a phone-sized remote screen too.
pub const OSD_W: i32 = 236;
pub const OSD_H: i32 = 132;

/// Where the OSD sits on a monitor: dead centre, like a TV/phone on-screen display.
pub fn osd_rect(monitor: Rect, w: i32, h: i32) -> Rect {
    Rect {
        x: monitor.x + (monitor.w - w) / 2,
        y: monitor.y + (monitor.h - h) / 2,
        w,
        h,
    }
}

/// Physical OSD card rect on `monitor` for that monitor's own DPI (`osd_rect_for_dpi(monitor, dpi)`): a 125%
/// primary next to a 100% display gets the same apparent card size on both.
pub fn osd_rect_for_dpi(monitor: Rect, dpi: i32) -> Rect {
    let d = dpi.max(96);
    osd_rect(monitor, OSD_W * d / 96, OSD_H * d / 96)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Group,
    Fling(i8, i8),
}

#[derive(Clone, Copy)]
struct RenderState {
    mode: Mode,
    started: Instant,
    reduced: bool,
    dpi: i32,
}

fn mode_label(mode: Mode) -> String {
    match mode {
        Mode::Group => TEXT.to_string(),
        Mode::Fling(dx, dy) => {
            let dir = if dx.abs() >= dy.abs() {
                if dx > 0 { "Fling right" } else { "Fling left" }
            } else if dy > 0 {
                "Fling down"
            } else {
                "Fling up"
            };
            let arrow = if dx.abs() >= dy.abs() {
                if dx > 0 { '\u{2192}' } else { '\u{2190}' }
            } else if dy > 0 {
                '\u{2193}'
            } else {
                '\u{2191}'
            };
            format!("{dir}  {arrow}")
        }
    }
}

fn fling_subtitle(mode: Mode) -> &'static str {
    match mode {
        Mode::Group => "Drop to join a group",
        Mode::Fling(..) => "Moving to the next screen",
    }
}

static RENDER: OnceLock<Mutex<Option<RenderState>>> = OnceLock::new();
fn render_slot() -> &'static Mutex<Option<RenderState>> {
    RENDER.get_or_init(|| Mutex::new(None))
}

enum Cmd {
    Group(Option<Rect>),
    Fling(Option<Rect>, (i8, i8)),
}

static TX: OnceLock<Mutex<mpsc::Sender<Cmd>>> = OnceLock::new();

fn sender() -> &'static Mutex<mpsc::Sender<Cmd>> {
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || run(rx));
        Mutex::new(tx)
    })
}

/// Show the group-mode OSD on the monitor with these bounds, or hide it (`None`).
pub fn set(monitor: Option<Rect>) {
    if crate::test_mode() {
        return;
    }
    if let Ok(tx) = sender().lock() {
        let _ = tx.send(Cmd::Group(monitor));
    }
}

/// Show directional fling arrows on the destination monitor, or clear them (`None`, `(0, 0)`).
pub fn flash_fling(monitor: Option<Rect>, dir: (i8, i8)) {
    if crate::test_mode() {
        return;
    }
    if let Ok(tx) = sender().lock() {
        let _ = tx.send(Cmd::Fling(monitor, dir));
    }
}

fn dpi() -> i32 {
    unsafe { GetDpiForSystem() }.max(96) as i32
}

fn monitor_dpi(mon: Rect) -> i32 {
    unsafe {
        let rc = RECT {
            left: mon.x,
            top: mon.y,
            right: mon.x + mon.w,
            bottom: mon.y + mon.h,
        };
        let hmon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        if !hmon.is_null()
            && GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0
            && dx >= 96
        {
            dx as i32
        } else {
            dpi()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_osd_is_centred_on_the_monitor_on_both_axes() {
        let m = Rect {
            x: -1440,
            y: 100,
            w: 1440,
            h: 2512,
        };
        let r = osd_rect(m, OSD_W, OSD_H);
        assert_eq!((r.w, r.h), (OSD_W, OSD_H));
        assert_eq!(r.x + r.w / 2, m.x + m.w / 2, "centred horizontally");
        assert_eq!(
            r.y + r.h / 2,
            m.y + m.h / 2,
            "centred vertically like an OSD"
        );
    }

    #[test]
    fn labels_name_every_mode_and_fling_direction() {
        assert_eq!(mode_label(Mode::Group), "Group mode");
        assert!(mode_label(Mode::Fling(1, 0)).starts_with("Fling right"));
        assert!(mode_label(Mode::Fling(-1, 0)).starts_with("Fling left"));
        assert!(mode_label(Mode::Fling(0, 1)).starts_with("Fling down"));
        assert!(mode_label(Mode::Fling(0, -1)).starts_with("Fling up"));
        assert!(mode_label(Mode::Fling(-1, 0)).ends_with('\u{2190}'));
        assert!(mode_label(Mode::Fling(0, 1)).ends_with('\u{2193}'));
        assert!(mode_label(Mode::Fling(0, -1)).ends_with('\u{2191}'));
        assert!(!fling_subtitle(Mode::Group).is_empty());
        assert!(!fling_subtitle(Mode::Fling(1, 0)).is_empty());
    }

    #[test]
    fn the_osd_scales_per_monitor_dpi_and_stays_centred_on_negative_coordinates() {
        let portrait = Rect {
            x: -1440,
            y: -1859,
            w: 1440,
            h: 2560,
        };
        let at96 = osd_rect_for_dpi(portrait, 96);
        let at120 = osd_rect_for_dpi(portrait, 120);
        assert_eq!((at96.w, at96.h), (OSD_W, OSD_H));
        assert_eq!((at120.w, at120.h), (OSD_W * 120 / 96, OSD_H * 120 / 96));
        for r in [at96, at120] {
            assert!((r.x + r.w / 2 - (portrait.x + portrait.w / 2)).abs() <= 1);
            assert!((r.y + r.h / 2 - (portrait.y + portrait.h / 2)).abs() <= 1);
        }
        assert_eq!(
            osd_rect_for_dpi(portrait, 48),
            at96,
            "below 96 dpi is clamped to 96"
        );
    }
}

unsafe fn make_font(face: &str, dp: i32, weight: i32, dpi: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -(dp * dpi / 96),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            wide(face).as_ptr(),
        )
    }
}

unsafe fn draw_text(dc: HDC, text: &str, r: RECT, font: HFONT, color: u32, flags: u32) {
    unsafe {
        let old = SelectObject(dc, font as _);
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT as _);
        let mut rc = r;
        let w = wide(text);
        DrawTextW(
            dc,
            w.as_ptr(),
            -1,
            &mut rc,
            flags | DT_NOPREFIX | DT_SINGLELINE,
        );
        SelectObject(dc, old);
    }
}

unsafe fn paint(h: HWND, state: RenderState) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(h, &mut ps);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(h, &mut rc);
        let dpi = state.dpi.max(96);
        let s = |v: i32| v * dpi / 96;
        // Dark translucent OSD card, independent of app theme, high contrast and readable.
        let card = theme::rgb(0x1E, 0x28, 0x36);
        let border = theme::rgb(0x45, 0x55, 0x6B);
        let ink = theme::rgb(0xF8, 0xFA, 0xFC);
        let sub = theme::rgb(0xA9, 0xB7, 0xCC);
        let accent = theme::accent_color();
        let bg = CreateSolidBrush(card);
        FillRect(dc, &rc, bg);
        DeleteObject(bg as _);
        let pen = CreatePen(PS_SOLID as _, s(2).max(1), border);
        let old_pen = SelectObject(dc, pen as _);
        let null_brush = GetStockObject(NULL_BRUSH);
        let old_brush = SelectObject(dc, null_brush);
        RoundRect(dc, 1, 1, rc.right - 1, rc.bottom - 1, s(16), s(16));
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        DeleteObject(pen as _);

        let elapsed = if state.reduced {
            0.0f32
        } else {
            state.started.elapsed().as_secs_f32()
        };
        let pulse = 0.5 - 0.5 * (elapsed * std::f32::consts::TAU * 1.2).cos();
        let title = make_font("Segoe UI Variable Display", 16, 600, dpi);
        let small = make_font("Segoe UI Variable Text", 11, 400, dpi);
        match state.mode {
            Mode::Group => {
                // Three stacked cards with a gentle breathing offset: a visual stack icon.
                let cx = rc.right / 2;
                let cy = s(38);
                let w = s(52);
                let h = s(26);
                for (i, dy) in [-s(10), 0, s(10)].into_iter().enumerate() {
                    let off = if i == 1 {
                        if state.reduced {
                            0
                        } else {
                            (pulse * s(3) as f32) as i32
                        }
                    } else {
                        0
                    };
                    let x0 = cx - w / 2 + (i as i32 - 1) * s(4);
                    let y0 = cy - h / 2 + dy + off;
                    let br = CreateSolidBrush(if i == 1 {
                        accent
                    } else {
                        theme::rgb(0x33, 0x45, 0x5C)
                    });
                    let old = SelectObject(dc, br as _);
                    RoundRect(dc, x0, y0, x0 + w, y0 + h, s(8), s(8));
                    SelectObject(dc, old);
                    DeleteObject(br as _);
                }
                draw_text(
                    dc,
                    TEXT,
                    RECT {
                        left: s(12),
                        top: s(70),
                        right: rc.right - s(12),
                        bottom: s(96),
                    },
                    title,
                    ink,
                    DT_CENTER | DT_VCENTER,
                );
                draw_text(
                    dc,
                    fling_subtitle(state.mode),
                    RECT {
                        left: s(12),
                        top: s(94),
                        right: rc.right - s(12),
                        bottom: s(116),
                    },
                    small,
                    sub,
                    DT_CENTER | DT_VCENTER,
                );
            }
            Mode::Fling(dx, dy) => {
                // Directional chevrons, sliding toward the destination screen.
                let cx = rc.right / 2;
                let cy = s(42);
                let (ux, uy): (f32, f32) = if dx.abs() >= dy.abs() {
                    (if dx >= 0 { 1.0 } else { -1.0 }, 0.0)
                } else {
                    (0.0, if dy >= 0 { 1.0 } else { -1.0 })
                };
                let (px, py) = (-uy, ux);
                let size = s(13) as f32;
                let gap = s(20) as f32;
                let slide = if state.reduced {
                    0.0
                } else {
                    (pulse - 0.5) * s(5) as f32
                };
                let pen = CreatePen(PS_SOLID as _, s(4).max(2), accent);
                let old_pen = SelectObject(dc, pen as _);
                for i in -1..=1 {
                    let base = i as f32 * gap + slide;
                    let (x0, y0) = (cx as f32 + ux * base, cy as f32 + uy * base);
                    let p1 = (
                        x0 - ux * size * 0.5 + px * size,
                        y0 - uy * size * 0.5 + py * size,
                    );
                    let tip = (x0 + ux * size * 0.5, y0 + uy * size * 0.5);
                    let p2 = (
                        x0 - ux * size * 0.5 - px * size,
                        y0 - uy * size * 0.5 - py * size,
                    );
                    let _ = MoveToEx(dc, p1.0 as i32, p1.1 as i32, std::ptr::null_mut());
                    let _ = LineTo(dc, tip.0 as i32, tip.1 as i32);
                    let _ = LineTo(dc, p2.0 as i32, p2.1 as i32);
                }
                SelectObject(dc, old_pen);
                DeleteObject(pen as _);
                let label = mode_label(state.mode);
                draw_text(
                    dc,
                    &label,
                    RECT {
                        left: s(12),
                        top: s(72),
                        right: rc.right - s(12),
                        bottom: s(98),
                    },
                    title,
                    ink,
                    DT_CENTER | DT_VCENTER,
                );
                draw_text(
                    dc,
                    fling_subtitle(state.mode),
                    RECT {
                        left: s(12),
                        top: s(96),
                        right: rc.right - s(12),
                        bottom: s(118),
                    },
                    small,
                    sub,
                    DT_CENTER | DT_VCENTER,
                );
            }
        }
        DeleteObject(title as _);
        DeleteObject(small as _);
        EndPaint(h, &ps);
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_PAINT => {
                let state = *render_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .unwrap_or(&RenderState {
                        mode: Mode::Group,
                        started: Instant::now(),
                        reduced: true,
                        dpi: 96,
                    });
                paint(h, state);
                0
            }
            WM_ERASEBKGND => 1,
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

fn run(rx: mpsc::Receiver<Cmd>) {
    crate::perf::register_thread("group_badge");
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("PlanorGroupBadge");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            class.as_ptr(),
            wide(TEXT).as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            crate::diag::trace("group badge: cannot create the window");
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, 238, LWA_ALPHA);
        let mut group: Option<Rect> = None;
        let mut fling: Option<(Rect, (i8, i8), Instant)> = None;
        let mut shown: Option<(Rect, Mode)> = None;
        let mut paint_mark = Instant::now();
        let mut last_phase = 0u64;
        loop {
            let mut changed = false;
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Group(m) => {
                        group = m;
                        changed = true;
                    }
                    Cmd::Fling(Some(m), dir) => {
                        fling = Some((m, dir, Instant::now() + Duration::from_millis(FLING_MS)));
                        changed = true;
                    }
                    Cmd::Fling(None, _) => {
                        fling = None;
                        changed = true;
                    }
                }
            }
            let now = Instant::now();
            if fling.is_some_and(|(_, _, until)| now >= until) {
                fling = None;
                changed = true;
            }
            let active: Option<(Rect, Mode)> = if let Some((m, dir, _)) = fling {
                Some((m, Mode::Fling(dir.0, dir.1)))
            } else {
                group.map(|m| (m, Mode::Group))
            };
            let reduced = !crate::win32::os_animations_enabled();
            // Animate while a card is visible and motion is allowed; repaint only when the phase changes.
            let animating = active.is_some() && !reduced;
            let phase = if animating {
                (now.duration_since(paint_mark).as_millis() / 33) as u64
            } else {
                0
            };
            if changed || active != shown || (animating && phase != last_phase) {
                match active {
                    Some((mon, mode)) => {
                        let d = monitor_dpi(mon);
                        let r = osd_rect_for_dpi(mon, d);
                        let label = mode_label(mode);
                        let title = wide(&label);
                        SetWindowTextW(hwnd, title.as_ptr());
                        // Re-arm the phase on a mode/monitor change so animations restart cleanly.
                        if active != shown || shown.is_none() {
                            paint_mark = now;
                        }
                        if shown.map(|s| s.0) != Some(r) {
                            SetWindowPos(
                                hwnd,
                                HWND_TOPMOST,
                                r.x,
                                r.y,
                                r.w,
                                r.h,
                                SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            );
                            // Rounded card corners through a window region.
                            let rgn = CreateRoundRectRgn(
                                0,
                                0,
                                r.w + 1,
                                r.h + 1,
                                16 * d / 96,
                                16 * d / 96,
                            );
                            SetWindowRgn(hwnd, rgn, 1);
                        }
                        *render_slot().lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(RenderState {
                                mode,
                                started: paint_mark,
                                reduced,
                                dpi: d,
                            });
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                        if !reduced {
                            UpdateWindow(hwnd);
                        }
                    }
                    None => {
                        if shown.is_some() {
                            ShowWindow(hwnd, SW_HIDE);
                        }
                        *render_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
                shown = active;
                last_phase = phase;
            }
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(if fling.is_some() { 12 } else { 24 }));
        }
    }
}
