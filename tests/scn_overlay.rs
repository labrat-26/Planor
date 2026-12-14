#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// Regression for the user's notes "border was above the task manager" and "focus border does not go onto
// the top window": an unmanaged window (an elevated Task Manager, a rule-ignored app) must never be painted
// over by Planor's border, whatever the z-order does, and the border must come back when it goes away.

/// Planor focus border colour (planor.example.toml [borders].focused_color = #3B82F6), as 0x00RRGGBB.
const FOCUS_RGB: u32 = 0x003b82f6;
/// A colour nothing else on the desktop uses, for the unmanaged cover window.
const COVER_RGB: u32 = 0x00123456;

/// (pixels equal to `a`, pixels equal to `b`) in one captured frame of the primary output; None when no new
/// frame arrived (desktop duplication delivers nothing while the screen does not change).
fn count_two(cap: &Capture, a: u32, b: u32) -> Option<(usize, usize)> {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(250, &mut info, &mut res).is_err() {
            return None;
        }
        let result = (|| -> windows::core::Result<(usize, usize)> {
            let tex: ID3D11Texture2D = res.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            let mut copy = None;
            cap.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
            let copy = copy.unwrap();
            cap.ctx.CopyResource(&copy, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            cap.ctx
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let (mut na, mut nb) = (0usize, 0usize);
            for y in 0..desc.Height as usize {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(y * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    desc.Width as usize,
                );
                na += row.iter().filter(|px| **px & 0xffffff == a).count();
                nb += row.iter().filter(|px| **px & 0xffffff == b).count();
            }
            cap.ctx.Unmap(&copy, 0);
            Ok((na, nb))
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.ok()
    }
}

/// A normal (not topmost), non-tiled window covering the whole primary monitor, in COVER_RGB.
/// Dropping it closes the window.
struct Cover {
    hwnd: isize,
    join: Option<thread::JoinHandle<()>>,
}
impl Cover {
    fn new() -> Self {
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        Self::at(0, 0, w, h, false)
    }
    /// A normal, not topmost, non-tiled window in COVER_RGB at `(x, y, w, h)`. Shown without activation, or with
    /// `activate` it takes the foreground like an app window the user opened.
    fn at(x: i32, y: i32, w: i32, h: i32, activate: bool) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide("ExternalTestCover");
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush(0x0056_3412); // COLORREF is 0x00BBGGRR
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: inst,
                hbrBackground: brush,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                0, // not topmost, like Task Manager: the topmost overlay is above it unless Planor cuts it out
                name.as_ptr(),
                name.as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            if activate {
                ShowWindow(hwnd, SW_SHOWNORMAL);
            } else {
                // Shown without activation: focus stays on a managed window, so the only thing that can
                // keep the border off the screen is the cut-out under test, not the "unmanaged window has
                // focus" rule.
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                // Shown without activation it lands just above the foreground window, which is a sentinel when the
                // desktop is as the scenario expects. Under a foreground lock (#93) the foreground window is an unrelated
                // one covering the primary, so put the cover on top of the non-topmost windows, still without activating it.
                SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            tx.send(hwnd as isize).unwrap();
            let mut m = MSG::default();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
            UnregisterClassW(name.as_ptr(), inst);
            DeleteObject(brush);
        });
        Self {
            hwnd: rx.recv().unwrap(),
            join: Some(join),
        }
    }
}
impl Drop for Cover {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.hwnd as _, WM_CLOSE, 0, 0) };
        unsafe { PostMessageW(self.hwnd as _, WM_QUIT, 0, 0) };
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[test]
#[ignore]
fn border_never_paints_over_an_unmanaged_window() {
    aware();
    let _ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication");
    let mut d = Daemon::new("overlay-holes");
    // SAFETY: single-threaded test setup; the daemon child inherits the variable.
    unsafe { std::env::set_var("PLANOR_HOLES", "ExternalTestCover") };
    d.start();
    assert!(
        wait_settled(&d, 2, Duration::from_millis(2500)),
        "overlay-holes daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    // Control: with nothing covering it the focus border is on screen, so a zero below means something.
    assert!(
        eventually(4, || count_two(&cap, FOCUS_RGB, COVER_RGB)
            .is_some_and(|c| c.0 > 0)),
        "control: expected the focus border colour #3B82F6 on screen before any cover window exists"
    );
    let cover = Cover::new();
    // Frames must show the cover (so frames are arriving) and, in the same frame, no focus border pixels.
    let mut checked = 0;
    let until = Instant::now() + Duration::from_secs(6);
    let mut worst = 0;
    while Instant::now() < until && checked < 8 {
        if let Some((border, covered)) = count_two(&cap, FOCUS_RGB, COVER_RGB) {
            if covered > 100_000 && checked == 0 && border > 0 {
                // The overlay is rebuilt on the daemon tick (200 ms); give it time before judging.
                thread::sleep(Duration::from_millis(600));
                continue;
            }
            if covered > 100_000 {
                checked += 1;
                worst = worst.max(border);
            }
        }
        // Desktop duplication only delivers a frame when something on screen changes. Once the border is cut out
        // nothing does, unless unrelated windows happen to animate (#93: on a quiet desktop only one covered frame
        // ever arrived). Repaint the cover so the next frame is a fresh composition of the whole desktop.
        unsafe {
            RedrawWindow(
                cover.hwnd as _,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        checked >= 3,
        "no captured frame showed the cover window; cannot judge the border"
    );
    assert_eq!(
        worst, 0,
        "an unmanaged always-on-top window covers the screen: expected 0 focus-border pixels over it, observed up to {worst}"
    );
    // The border must return once the unmanaged window is gone.
    drop(cover);
    assert!(
        eventually(6, || count_two(&cap, FOCUS_RGB, COVER_RGB)
            .is_some_and(|c| c.0 > 0 && c.1 == 0)),
        "after the unmanaged window closed the focus border did not come back"
    );
    d.stop();
}

/// Colour counts inside desktop rect `r` of one captured frame, above the taskbar:
/// `[cover, sentinel 0, sentinel 1, sentinel 2]` (exact 0x00RRGGBB). None when no new frame arrived.
fn counts_in_rects(cap: &Capture, rects: &[(i32, i32, i32, i32)]) -> Option<Vec<[usize; 4]>> {
    let work = primary_work();
    let wanted = [COVER_RGB, SENTINEL_RGB[0], SENTINEL_RGB[1], SENTINEL_RGB[2]];
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(250, &mut info, &mut res).is_err() {
            return None;
        }
        let result = (|| -> windows::core::Result<Vec<[usize; 4]>> {
            let tex: ID3D11Texture2D = res.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            let mut copy = None;
            cap.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
            let copy = copy.unwrap();
            cap.ctx.CopyResource(&copy, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            cap.ctx
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut out = Vec::with_capacity(rects.len());
            for &r in rects {
                let (x0, x1) = (
                    r.0.max(0).min(desc.Width as i32),
                    r.2.min(work.right - work.left).min(desc.Width as i32),
                );
                let (y0, y1) = (
                    r.1.max(0),
                    r.3.min(work.bottom - work.top).min(desc.Height as i32),
                );
                let mut n = [0usize; 4];
                for y in y0..y1 {
                    let row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8)
                            .add(y as usize * mapped.RowPitch as usize)
                            .cast::<u32>(),
                        desc.Width as usize,
                    );
                    for px in &row[x0.max(0) as usize..x1.max(0) as usize] {
                        if let Some(k) = wanted.iter().position(|&c| px & 0xffffff == c) {
                            n[k] += 1;
                        }
                    }
                }
                out.push(n);
            }
            cap.ctx.Unmap(&copy, 0);
            Ok(out)
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.ok()
    }
}

/// A parked tile's stand-in (the visible part of a clipped tile, a DWM thumbnail when one is available) must never
/// paint over an unmanaged window that lies on it, also when the unmanaged window appears while the stand-in is
/// already visible: the overlay must cut the unmanaged window's hole out of the region the thumbnail is drawn in.
/// Win+W 2026-12-14 #1 / GitHub #169: the Settings window's left part was covered by a clipped left tile's thumbnail
/// (tile -54..1223, thumbnail clip 0..1223, scene hole 858,270,1086,753) although the scene listed its hole.
#[test]
#[ignore]
fn a_parked_tiles_thumbnail_never_paints_over_an_unmanaged_window() {
    aware();
    let ws: Vec<Sentinel> = (0..4).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open_primary_auto().expect("desktop duplication");
    // Only the unmanaged cover window is a hole class for the test daemon.
    // SAFETY: single-threaded test setup; the daemon child inherits the variable.
    unsafe { std::env::set_var("PLANOR_HOLES", "ExternalTestCover") };
    let mut d = Daemon::new("overlay-peek-thumb");
    d.start();
    assert!(
        wait_settled(&d, 4, Duration::from_millis(2500)),
        "peek-thumb daemon did not settle with 4 windows within 2.5 s"
    );
    thread::sleep(Duration::from_millis(150));
    // With four half-width columns the strip is wider than the monitor. Focus sentinel 1: the reveal leaves its left
    // neighbour as a 48 px peek sliver and its right neighbour clipped off the right edge, its visible part drawn by
    // the overlay as a stand-in (a DWM thumbnail when one is available).
    assert_eq!(
        fg_index(&ws),
        Some(3),
        "precondition: the last window has focus"
    );
    press(&[ALT], LEFT);
    press(&[ALT], LEFT);
    assert_eq!(fg_index(&ws), Some(1), "focus moved to sentinel 1");
    let state: serde_json::Value = {
        let out = d.call_output(&["state", "--json"]);
        serde_json::from_slice(&out.stdout).expect("state json")
    };
    let mon = &state["monitors"][0]["bounds"];
    let (mx, mw) = (mon["x"].as_i64().unwrap(), mon["w"].as_i64().unwrap());
    let work = primary_work();
    // The clipped visible tile: parked, and its expected rect overlaps the monitor by more than a peek sliver.
    let clipped: Vec<(usize, (i32, i32, i32, i32))> = ws
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            state["tiles"].as_array()?.iter().find_map(|t| {
                let x = t["expected_rect"]["x"].as_i64()? as i32;
                let tw = t["expected_rect"]["w"].as_i64()? as i32;
                let visible = (x + tw).min(mx as i32 + mw as i32) - x.max(mx as i32);
                (t["id"].as_i64() == Some(w.hwnd as i64)
                    && t["parked"].as_bool() == Some(true)
                    && visible > 200)
                    .then_some((
                        i,
                        (
                            x.max(0),
                            0,
                            (x + tw).min(mx as i32 + mw as i32) - 1,
                            work.bottom - 1,
                        ),
                    ))
            })
        })
        .collect();
    assert!(
        !clipped.is_empty(),
        "precondition: expected a clipped tile with a visible part drawn as a stand-in, state {state}"
    );
    let (i, clip) = clipped[0];
    let rgb = SENTINEL_RGB[i];
    // The unmanaged window sits inside the clipped tile's visible part, like the Settings window over the left tile.
    let (cw, ch) = (500, 600);
    let (cx, cy) = (
        clip.0 + ((clip.2 - clip.0) - cw).max(0) / 2,
        clip.1 + ((clip.3 - clip.1) - ch).max(0) / 2,
    );
    let rect = (cx, cy, cx + cw, cy + ch);
    // A second rect in the same clipped tile, beside the unmanaged window: the tile's stand-in must still be drawn
    // there (the clipped tile switches from the DWM thumbnail to the captured picture so the hole is masked).
    let side = if clip.2 - (cx + cw) >= 120 {
        let sx = cx + cw + 10;
        Some((sx, cy, sx + (clip.2 - sx - 5).min(150), cy + ch))
    } else if cx - clip.0 >= 120 {
        let sx = cx - 10;
        Some(((sx - 150).max(clip.0 + 5), cy, sx, cy + ch))
    } else {
        None
    };
    let stand_in_pixels = |n: &[usize; 4]| {
        SENTINEL_RGB
            .iter()
            .enumerate()
            .filter(|(_, c)| **c == rgb)
            .map(|(k, _)| n[k + 1])
            .sum::<usize>()
    };
    let rects = match side {
        Some(s) => vec![rect, s],
        None => vec![rect],
    };
    assert!(
        eventually(4, || counts_in_rects(&cap, &rects[..1]).is_some_and(
            |n| stand_in_pixels(&n[0]) > (cw * ch) as usize * 6 / 10
        )),
        "control: expected the clipped tile {i}'s stand-in to fill {rect:?} before any unmanaged window exists"
    );
    thread::sleep(Duration::from_millis(300));
    // The unmanaged window takes the foreground, as the Settings window did.
    let cover = Cover::at(cx, cy, cw, ch, true);
    let mut warmed = false;
    let mut checked = 0;
    let mut worst = 0;
    let mut side_worst = usize::MAX;
    let mut side_samples = 0usize;
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until && checked < 8 {
        if let Some(n) = counts_in_rects(&cap, &rects)
            && n[0][0] > (cw * ch) as usize * 6 / 10
        {
            if !warmed {
                // The overlay is rebuilt on the daemon tick (200 ms); give it time before judging.
                warmed = true;
                thread::sleep(Duration::from_millis(600));
                continue;
            }
            checked += 1;
            worst = worst.max(stand_in_pixels(&n[0]));
            if let Some(sn) = n.get(1) {
                side_worst = side_worst.min(stand_in_pixels(sn));
                side_samples += 1;
            }
        }
        // Desktop duplication delivers a frame only when the screen changes: repaint the cover for a fresh one.
        unsafe {
            RedrawWindow(
                cover.hwnd as _,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        checked >= 3,
        "no captured frame showed the unmanaged window inside {rect:?}; cannot judge the thumbnail cut-out"
    );
    assert_eq!(
        worst, 0,
        "the clipped tile's stand-in painted over the unmanaged window at {rect:?}: up to {worst} stand-in pixels"
    );
    if let Some(s) = side {
        let area = ((s.2 - s.0) * (s.3 - s.1)) as usize;
        assert!(
            side_samples > 0 && side_worst > area * 6 / 10,
            "the clipped tile's stand-in must stay visible beside the unmanaged window at {s:?}: at least {side_worst} of {area} pixels"
        );
    }
    drop(cover);
    assert!(
        eventually(6, || counts_in_rects(&cap, &rects[..1]).is_some_and(
            |n| stand_in_pixels(&n[0]) > (cw * ch) as usize * 6 / 10
        )),
        "after the unmanaged window closed the clipped tile's stand-in did not come back"
    );
    d.stop();
}
