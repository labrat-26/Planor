//! Diagnostics note box: Win+W opens a small input window so what was just seen can be typed down.
//! The text goes into the trace log with the same timestamp clock as everything else, so a recording
//! or log can be lined up with the note ("portrait just went black", "window jumped").
use super::*;
use std::sync::atomic::{AtomicBool, Ordering::*};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
static OPEN: AtomicBool = AtomicBool::new(false);
const SUBMIT: u32 = WM_APP + 1;
static OLD_EDIT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static NOTE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Dark or light, and the brush the edit field paints with.
static DARK: AtomicBool = AtomicBool::new(true);
static FIELD_BRUSH: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Logical size (96 dpi) of the box.
const BOX_W: i32 = 560;
const BOX_H: i32 = 168;

fn dpi_scale(v: i32) -> i32 {
    v * unsafe { GetDpiForSystem() }.max(96) as i32 / 96
}
unsafe fn make_font(face: &str, dp: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -dpi_scale(dp),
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
unsafe fn text_at(dc: HDC, f: HFONT, color: u32, text: &str, r: RECT, flags: u32) {
    unsafe {
        let old = SelectObject(dc, f as _);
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
unsafe fn round_box(dc: HDC, r: RECT, radius: i32, fill: u32, line: u32) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID as _, 1, line);
        let (ob, op) = (SelectObject(dc, brush as _), SelectObject(dc, pen as _));
        RoundRect(dc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
        SelectObject(dc, ob);
        SelectObject(dc, op);
        DeleteObject(brush as _);
        DeleteObject(pen as _);
    }
}
unsafe fn paint(h: HWND) {
    unsafe {
        let pal = crate::theme::palette(DARK.load(Relaxed));
        let accent = crate::theme::accent_color();
        let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
        let dc = BeginPaint(h, &mut ps);
        let mut rc = RECT::default();
        GetClientRect(h, &mut rc);
        let bg = CreateSolidBrush(pal.bg);
        FillRect(dc, &rc, bg);
        DeleteObject(bg as _);
        let s = dpi_scale;
        let title = make_font("Segoe UI Variable Display", 17, 600);
        let body = make_font("Segoe UI Variable Text", 13, 400);
        let small = make_font("Segoe UI Variable Text", 12, 400);
        let icons = make_font("Segoe Fluent Icons", 12, 400);
        text_at(
            dc,
            title,
            pal.text,
            "Add a note",
            RECT {
                left: s(24),
                top: s(16),
                right: rc.right - s(60),
                bottom: s(44),
            },
            DT_LEFT | DT_VCENTER,
        );
        // The confirmation line names the running build, so a saved note says which version filed it.
        let hint = format!(
            "Planor v{} ({}) · saved with a screenshot, the layout and the recent trace",
            crate::db::APP_VERSION,
            crate::db::BUILD_COMMIT
        );
        text_at(
            dc,
            small,
            pal.subtext,
            &hint,
            RECT {
                left: s(24),
                top: s(42),
                right: rc.right - s(24),
                bottom: s(62),
            },
            DT_LEFT | DT_VCENTER,
        );
        text_at(
            dc,
            icons,
            pal.subtext,
            "\u{E8BB}",
            RECT {
                left: rc.right - s(48),
                top: s(14),
                right: rc.right - s(8),
                bottom: s(46),
            },
            DT_CENTER | DT_VCENTER,
        );
        // The field: a rounded card with an accent line under it (it always has the focus).
        let field = RECT {
            left: s(20),
            top: s(72),
            right: rc.right - s(20),
            bottom: s(72) + s(42),
        };
        round_box(dc, field, s(6), pal.field, pal.border);
        let line = CreateSolidBrush(accent);
        FillRect(
            dc,
            &RECT {
                left: field.left + s(6),
                top: field.bottom - s(2),
                right: field.right - s(6),
                bottom: field.bottom,
            },
            line,
        );
        DeleteObject(line as _);
        // Key hints.
        let mut x = s(24);
        let y = s(126);
        for (key, what) in [("Enter", "save"), ("Esc", "cancel")] {
            let kw = s(8 + 8 * key.len() as i32);
            let cap = RECT {
                left: x,
                top: y,
                right: x + kw,
                bottom: y + s(24),
            };
            round_box(dc, cap, s(5), pal.card, pal.border);
            text_at(dc, body, pal.text, key, cap, DT_CENTER | DT_VCENTER);
            x += kw + s(8);
            let ww = s(10 + 7 * what.len() as i32);
            text_at(
                dc,
                body,
                pal.subtext,
                what,
                RECT {
                    left: x,
                    top: y,
                    right: x + ww,
                    bottom: y + s(24),
                },
                DT_LEFT | DT_VCENTER,
            );
            x += ww + s(14);
        }
        for f in [title, body, small, icons] {
            DeleteObject(f as _);
        }
        EndPaint(h, &ps);
    }
}
/// Show the box where the cursor is, on top, and give it focus.
unsafe fn present(h: HWND) {
    unsafe {
        let mut at = POINT::default();
        GetCursorPos(&mut at);
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as _,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info);
        let mut r = RECT::default();
        GetWindowRect(h, &mut r);
        let (w, hgt) = (r.right - r.left, r.bottom - r.top);
        let x = info.rcMonitor.left + (info.rcMonitor.right - info.rcMonitor.left - w) / 2;
        let y = info.rcMonitor.top + (info.rcMonitor.bottom - info.rcMonitor.top - hgt) / 3;
        SetWindowPos(h, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_SHOWWINDOW);
        ShowWindow(h, SW_SHOW);
        win32::activate(h as isize);
        SetFocus(GetDlgItem(h, 1));
        win32::request_holes_refresh();
    }
}
/// Open the box on its own thread (the hook that calls this must return at once). If one is already
/// open, bring that one to the cursor instead of ignoring the key: a box that ended up hidden or off
/// screen used to make Win+W do nothing for the rest of the session.
pub fn open() {
    if crate::test_mode() || !crate::db::current_diag().eff_win_w() {
        return;
    }
    if OPEN.swap(true, AcqRel) {
        let h = NOTE.load(Acquire);
        if h != 0 && unsafe { IsWindow(h as _) } != 0 {
            unsafe { present(h as _) };
            diag::trace("NOTE box brought forward");
        } else {
            OPEN.store(false, Release);
        }
        return;
    }
    std::thread::spawn(|| {
        unsafe { run() };
        OPEN.store(false, Release);
    });
}
unsafe extern "system" fn edit_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe {
        if m == WM_KEYDOWN && w as u32 == VK_RETURN as u32 {
            PostMessageW(GetParent(h), SUBMIT, 0, 0);
            return 0;
        }
        if m == WM_KEYDOWN && w as u32 == VK_ESCAPE as u32 {
            PostMessageW(GetParent(h), WM_CLOSE, 0, 0);
            return 0;
        }
        // Swallow the beep a handled Enter/Esc would make.
        if m == WM_CHAR && (w == 13 || w == 27) {
            return 0;
        }
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(OLD_EDIT.load(Acquire)),
            h,
            m,
            w,
            l,
        )
    }
}
unsafe extern "system" fn proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe {
        match m {
            SUBMIT => {
                let edit = GetDlgItem(h, 1);
                let mut buf = [0u16; 2048];
                let n = GetWindowTextW(edit, buf.as_mut_ptr(), 2048).max(0) as usize;
                let text = String::from_utf16_lossy(&buf[..n]);
                let trimmed = text.trim().replace('\n', " ");
                if !trimmed.is_empty() {
                    diag::trace(format!("NOTE {trimmed}"));
                }
                DestroyWindow(h);
                win32::request_holes_refresh();
                if !trimmed.is_empty() && !crate::test_mode() {
                    std::thread::spawn(move || save_note_bundle(&trimmed));
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(h);
                win32::request_holes_refresh();
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            WM_SETFOCUS => {
                SetFocus(GetDlgItem(h, 1));
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                paint(h);
                0
            }
            WM_CTLCOLOREDIT => {
                let pal = crate::theme::palette(DARK.load(Relaxed));
                SetTextColor(w as HDC, pal.text);
                SetBkColor(w as HDC, pal.field);
                FIELD_BRUSH.load(Acquire)
            }
            // Drag the box by its heading; the field and the hints are not handles.
            WM_NCHITTEST => {
                let hit = DefWindowProcW(h, m, w, l);
                if hit == HTCLIENT as isize {
                    let mut p = POINT {
                        x: (l & 0xFFFF) as i16 as i32,
                        y: ((l >> 16) & 0xFFFF) as i16 as i32,
                    };
                    ScreenToClient(h, &mut p);
                    let mut rc = RECT::default();
                    GetClientRect(h, &mut rc);
                    if p.y < dpi_scale(64) && p.x < rc.right - dpi_scale(48) {
                        return HTCAPTION as isize;
                    }
                }
                hit
            }
            WM_LBUTTONUP => {
                let mut rc = RECT::default();
                GetClientRect(h, &mut rc);
                let (x, y) = (
                    (l & 0xFFFF) as i16 as i32,
                    ((l >> 16) & 0xFFFF) as i16 as i32,
                );
                if x > rc.right - dpi_scale(48) && y < dpi_scale(48) {
                    DestroyWindow(h);
                    win32::request_holes_refresh();
                }
                0
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}
pub(crate) unsafe fn run() {
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide("Planor.Note");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        });
        let mut at = POINT::default();
        GetCursorPos(&mut at);
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as _,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info);
        let dark = crate::theme::system_is_dark();
        DARK.store(dark, Relaxed);
        let pal = crate::theme::palette(dark);
        let s = dpi_scale;
        let (w, hgt) = (s(BOX_W), s(BOX_H));
        let x = info.rcMonitor.left + (info.rcMonitor.right - info.rcMonitor.left - w) / 2;
        let y = info.rcMonitor.top + (info.rcMonitor.bottom - info.rcMonitor.top - hgt) / 3;
        let title = wide("Planor note");
        let h = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            w,
            hgt,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if h.is_null() {
            return;
        }
        let font = make_font("Segoe UI Variable Text", 14, 400);
        FIELD_BRUSH.store(CreateSolidBrush(pal.field) as isize, Release);
        crate::theme::apply_window(h, dark);
        crate::theme::round_popup(h, pal.border);
        let edit_class = wide("EDIT");
        let empty = wide("");
        let edit = CreateWindowExW(
            0,
            edit_class.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            s(32),
            s(72) + s(10),
            w - s(64),
            s(22),
            h,
            1 as _,
            inst,
            null(),
        );
        SendMessageW(edit, WM_SETFONT, font as usize, 1);
        OLD_EDIT.store(
            SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize),
            Release,
        );
        NOTE.store(h as isize, Release);
        present(h);
        diag::trace("NOTE box opened");
        let mut m = MSG::default();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        UnregisterClassW(class.as_ptr(), inst);
    }
}

fn sanitize_slug(text: &str) -> String {
    let mut slug: String = text
        .chars()
        .take(36)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "note".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Capture the virtual desktop as top-down RGBA pixels `(width, height, bytes)`.
pub fn capture_desktop_rgb() -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw <= 0 || vh <= 0 {
            return None;
        }
        let screen = GetDC(null_mut());
        if screen.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, vw, vh);
        let mut rgba = None;
        if !mem.is_null() && !bmp.is_null() {
            let old = SelectObject(mem, bmp);
            if BitBlt(mem, 0, 0, vw, vh, screen, vx, vy, SRCCOPY) != 0 {
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: vw,
                        biHeight: -vh,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bgra = vec![0u8; (vw as usize) * (vh as usize) * 4];
                let rows = GetDIBits(
                    mem,
                    bmp,
                    0,
                    vh as u32,
                    bgra.as_mut_ptr().cast(),
                    &mut bi,
                    DIB_RGB_COLORS,
                );
                if rows > 0 {
                    for px in bgra.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                        px[3] = 255;
                    }
                    rgba = Some((vw as u32, vh as u32, bgra));
                }
            }
            SelectObject(mem, old);
        }
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        if !mem.is_null() {
            DeleteDC(mem);
        }
        ReleaseDC(null_mut(), screen);
        rgba
    }
}

#[cfg(test)]
fn encode_png_rgba(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) -> io::Result<()> {
    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(io::BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(io::Error::other)?;
    writer.write_image_data(rgba).map_err(io::Error::other)?;
    Ok(())
}

/// Write a self-contained diagnostic bundle (`note.txt`, `state.json`, `perf.json`,
/// `perf.trace.json`, `obs.jsonl`, and optional `screenshot.png`) under `base_dir/bundles/`.
#[cfg(test)]
pub fn write_bundle(
    base_dir: &std::path::Path,
    text: &str,
    state_json: &str,
    perf_json: &str,
    perf_trace_json: &str,
    obs_jsonl: &str,
    screenshot_rgba: Option<(u32, u32, &[u8])>,
) -> io::Result<PathBuf> {
    let stamp = diag::stamp().replace([':', '.'], "");
    let bundle_dir = base_dir
        .join("bundles")
        .join(format!("{stamp}-{}", sanitize_slug(text)));
    fs::create_dir_all(&bundle_dir)?;
    fs::write(
        bundle_dir.join("note.txt"),
        format!(
            "stamp={}\ntext={text}\nqpc_us={}\n",
            diag::stamp(),
            perf::qpc_us()
        ),
    )?;
    fs::write(bundle_dir.join("state.json"), state_json)?;
    fs::write(bundle_dir.join("perf.json"), perf_json)?;
    fs::write(bundle_dir.join("perf.trace.json"), perf_trace_json)?;
    if !obs_jsonl.is_empty() {
        fs::write(bundle_dir.join("obs.jsonl"), obs_jsonl)?;
    }

    if let Some((w, h, rgba)) = screenshot_rgba {
        encode_png_rgba(&bundle_dir.join("screenshot.png"), w, h, rgba)?;
    }
    Ok(bundle_dir)
}

fn encode_png_rgba_bytes(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    drop(writer);
    Some(out)
}

fn save_note_bundle(text: &str) {
    let trigger_qpc_us = perf::qpc_us();
    // Allow DestroyWindow repaint to settle so the note input box does not occlude the desktop screenshot.
    std::thread::sleep(std::time::Duration::from_millis(80));
    let shot = capture_desktop_rgb();
    let (screenshot_png, screenshot_w, screenshot_h) = match shot {
        Some((w, h, rgba)) => (encode_png_rgba_bytes(w, h, &rgba), Some(w), Some(h)),
        None => (None, None, None),
    };
    let state_json = client(&pipe_name(), &Command::State { json: true })
        .unwrap_or_else(|e| format!("{{\"error\":{e:?}}}"));
    let perf_json = serde_json::to_string_pretty(&perf::build_report(None))
        .unwrap_or_else(|_| "{}".to_string());
    let slug = sanitize_slug(text);
    perf::record_instant("NOTE", "note", text.to_string());
    match crate::db::record_incident(crate::db::IncidentRequest {
        kind: "note".to_string(),
        slug: slug.clone(),
        note_text: Some(text.to_string()),
        trigger_qpc_us,
        state_json: Some(state_json),
        perf_json: Some(perf_json),
        screenshot_png,
        screenshot_w,
        screenshot_h,
        thread_name: None,
        stall_ms: None,
        stall_span: None,
    }) {
        Ok(id) => diag::trace(format!("NOTE_INCIDENT id={id} slug={slug}")),
        Err(e) => diag::trace(format!("NOTE_INCIDENT failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_writes_note_state_perf_trace_and_png() {
        let dir = std::env::temp_dir().join(format!("planor-note-bundle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rgba = vec![0xffu8; 4 * 4 * 4];
        let obs_sample = "{\"k\":\"obs.start\",\"t\":1}\n{\"k\":\"trace\",\"t\":2,\"tid\":1,\"line\":\"PLACE 1\"}\n{\"k\":\"obs.end\",\"t\":3}\n";
        let bundle = write_bundle(
            &dir,
            "jumpy scroll right!!",
            "{\"schema_version\":1,\"tiles\":[]}",
            "{\"schema_version\":1,\"budgets\":{\"all_pass\":true}}",
            "{\"traceEvents\":[]}",
            obs_sample,
            Some((4, 4, &rgba)),
        )
        .unwrap();

        assert!(bundle.join("note.txt").is_file());
        assert!(
            fs::read_to_string(bundle.join("note.txt"))
                .unwrap()
                .contains("jumpy scroll right!!")
        );
        assert!(bundle.join("state.json").is_file());
        assert!(bundle.join("perf.json").is_file());
        assert!(bundle.join("perf.trace.json").is_file());
        let obs = fs::read_to_string(bundle.join("obs.jsonl")).unwrap();
        assert!(obs.contains("PLACE 1"));
        let png_bytes = fs::read(bundle.join("screenshot.png")).unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let _ = fs::remove_dir_all(&dir);
    }
}
