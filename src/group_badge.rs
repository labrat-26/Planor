//! The small "Group mode" pill at the top centre of a monitor while group mode is on. A click-through, topmost,
//! non-activating layered window on its own thread; the daemon only sends it the monitor bounds to sit on (or
//! `None` to hide it), so it never touches the engine and never blocks tiling.
use crate::wide;
use planor::Rect;
use std::sync::{Mutex, OnceLock, mpsc};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::GetDpiForSystem, WindowsAndMessaging::*},
};

pub const TEXT: &str = "Group mode";

/// Where the pill goes on a monitor: centred along the top edge, `margin` below it. Sizes are in physical pixels.
pub fn pill_rect(monitor: Rect, w: i32, h: i32, margin: i32) -> Rect {
    Rect {
        x: monitor.x + (monitor.w - w) / 2,
        y: monitor.y + margin,
        w,
        h,
    }
}

static TX: OnceLock<Mutex<mpsc::Sender<Option<Rect>>>> = OnceLock::new();

/// Show the pill on the monitor with these bounds, or hide it (`None`).
pub fn set(monitor: Option<Rect>) {
    if crate::test_mode() {
        return;
    }
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || run(rx));
        Mutex::new(tx)
    });
    if let Ok(tx) = tx.lock() {
        let _ = tx.send(monitor);
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(h, &mut ps);
                let mut rc = RECT::default();
                GetClientRect(h, &mut rc);
                let brush = CreateSolidBrush(0x0046_3B2A); // BGR of a dark slate
                FillRect(dc, &rc, brush);
                DeleteObject(brush as _);
                SetBkMode(dc, TRANSPARENT as _);
                SetTextColor(dc, 0x00FF_FFFF);
                let dpi = GetDpiForSystem().max(96) as i32;
                let face = wide("Segoe UI");
                let font = CreateFontW(
                    -(14 * dpi / 96),
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    face.as_ptr(),
                );
                let old = SelectObject(dc, font as _);
                let text = wide(TEXT);
                DrawTextW(
                    dc,
                    text.as_ptr(),
                    -1,
                    &mut rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(dc, old);
                DeleteObject(font as _);
                EndPaint(h, &ps);
                0
            }
            WM_ERASEBKGND => 1,
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

fn run(rx: mpsc::Receiver<Option<Rect>>) {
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
        SetLayeredWindowAttributes(hwnd, 0, 235, LWA_ALPHA);
        let mut want: Option<Rect> = None;
        let mut shown: Option<Rect> = None;
        loop {
            // Drain pending commands (keep only the newest), then pump messages for ~30 ms.
            while let Ok(m) = rx.try_recv() {
                want = m;
            }
            if want != shown {
                match want {
                    Some(mon) => {
                        let dpi = GetDpiForSystem().max(96) as i32;
                        let r = pill_rect(mon, 130 * dpi / 96, 32 * dpi / 96, 12 * dpi / 96);
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            r.x,
                            r.y,
                            r.w,
                            r.h,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                        InvalidateRect(hwnd, std::ptr::null(), 1);
                    }
                    None => {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                }
                shown = want;
            }
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_sits_centred_at_the_top_of_the_monitor() {
        let m = Rect {
            x: -1440,
            y: 100,
            w: 1440,
            h: 2512,
        };
        let r = pill_rect(m, 130, 32, 12);
        assert_eq!((r.w, r.h), (130, 32));
        assert_eq!(r.x + r.w / 2, m.x + m.w / 2, "centred horizontally");
        assert_eq!(r.y, m.y + 12, "just below the top edge");
    }
}
