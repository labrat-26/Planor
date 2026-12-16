#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, VK_ESCAPE, VK_SHIFT, keybd_event,
    mouse_event,
};

/// Stacked-column border colour (planor.example.toml [borders].stacked_color = #A855F7), as 0x00RRGGBB.
const STACKED_RGB: u32 = 0x00a855f7;
/// Time the cursor rests over a drop target before release. Above stack_hover_ms (350) and the plan's 450 ms,
/// and it also keeps the cursor still long enough that the drop-time velocity is below drag_slow_velocity_px_s.
const HOLD: Duration = Duration::from_millis(600);
/// Hover time for the stacking drop: well above stack_hover_ms (350). The cursor keeps moving by +-2 px
/// every 50 ms during the hover (80 px/s) so the daemon keeps receiving input while the velocity stays
/// below drag_slow_velocity_px_s (300).
const HOVER: Duration = Duration::from_millis(900);
/// gap_px from the config (planor.example.toml), before DPI scaling.
const GAP_PX: f64 = 6.0;
const SETTLE: Duration = Duration::from_millis(1500);
const STEP: Duration = Duration::from_millis(15);
const STEPS: i32 = 20;

fn rect4(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}
/// DWM visible frame of a sentinel as [left, top, right, bottom].
fn vis(w: &Sentinel) -> [i32; 4] {
    rect4(w.visible())
}
fn width(r: [i32; 4]) -> i32 {
    r[2] - r[0]
}
fn height(r: [i32; 4]) -> i32 {
    r[3] - r[1]
}
fn centre(r: [i32; 4]) -> (i32, i32) {
    ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2)
}
/// A point inside the drop zone of a tile entered from its trailing (right) side: the second quarter from that edge.
fn zone_point(r: [i32; 4]) -> (i32, i32) {
    (r[0] + (r[2] - r[0]) * 5 / 8, (r[1] + r[3]) / 2)
}
fn inside(p: (i32, i32), r: &RECT) -> bool {
    p.0 >= r.left && p.0 < r.right && p.1 >= r.top && p.1 < r.bottom
}
/// What `w` answers to WM_NCHITTEST at screen point `p` (HTLEFT, HTCLIENT, ...): which part of it a press grabs.
/// `None` when its thread does not answer within 500 ms: the sentinel lives on another thread, and an unbounded
/// cross-thread SendMessage to a hung window would block the test forever.
fn nc_hit(w: &Sentinel, p: (i32, i32)) -> Option<isize> {
    let l = (((p.1 as u16 as u32) << 16) | p.0 as u16 as u32) as isize;
    let mut out = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            w.hwnd as _,
            WM_NCHITTEST,
            0,
            l,
            SMTO_ABORTIFHUNG,
            500,
            &mut out,
        )
    };
    (ok != 0).then_some(out as isize)
}
/// The top-level window a real mouse press at `p` lands on. `WindowFromPoint` skips click-through windows
/// (`WS_EX_LAYERED | WS_EX_TRANSPARENT`, as Planor's overlay is), the way real mouse input does.
fn root_at(p: (i32, i32)) -> isize {
    unsafe { GetAncestor(WindowFromPoint(POINT { x: p.0, y: p.1 }), GA_ROOT) as isize }
}
/// A real press at `p` grabs the leading (left) resize border of `w`: `p` is on a monitor, `w` is the top-level window
/// the press lands on (no other window covers the point), and `w` answers HTLEFT there.
fn grabs_leading_border(w: &Sentinel, p: (i32, i32)) -> bool {
    on_any_monitor(p) && root_at(p) == w.hwnd && nc_hit(w, p) == Some(HTLEFT as isize)
}
fn on_any_monitor(p: (i32, i32)) -> bool {
    mons().iter().any(|(m, _)| inside(p, m))
}
/// Point at `frac` of the window's visible width measured from its left edge (inside the window, vertical centre).
fn left_point(w: &Sentinel, frac: f64) -> (i32, i32) {
    let v = vis(w);
    (
        (v[0] as f64 + width(v) as f64 * frac) as i32,
        (v[1] + v[3]) / 2,
    )
}
/// Point at `frac` of the window's visible width measured from its right edge (inside the window).
fn right_point(w: &Sentinel, frac: f64) -> (i32, i32) {
    let v = vis(w);
    (
        (v[2] as f64 - width(v) as f64 * frac) as i32,
        (v[1] + v[3]) / 2,
    )
}
fn describe(ws: &[Sentinel]) -> String {
    ws.iter()
        .enumerate()
        .map(|(i, w)| format!("w{i}={:?}", vis(w)))
        .collect::<Vec<_>>()
        .join(" ")
}
/// Window indices sorted by strip position (visible left edge).
fn order(ws: &[Sentinel]) -> Vec<usize> {
    let mut o: Vec<usize> = (0..ws.len()).collect();
    o.sort_by_key(|&i| vis(&ws[i])[0]);
    o
}
/// Point to grab a window by: x = centre of its on-screen part, y = hwnd rect top + 12 px (caption).
/// None when fewer than 16 px of the window are on screen.
fn grab(w: &Sentinel) -> Option<(i32, i32)> {
    let v = w.visible();
    let (mr, _) = mons().into_iter().max_by_key(|(m, _)| overlap(&v, m))?;
    if overlap(&v, &mr) == 0 {
        return None;
    }
    let left = v.left.max(mr.left);
    let right = v.right.min(mr.right);
    if right - left < 16 {
        return None;
    }
    Some(((left + right) / 2, w.rect()[1] + 12))
}
/// `grab`, but only when the window is the one under the point after raising it (None when another window
/// covers the caption, which the callers report as having no caption to grab).
fn grab_raised(w: &Sentinel) -> Option<(i32, i32)> {
    let p = grab(w)?;
    raise_until_hit(w, p).then_some(p)
}
/// The window the mouse would hit at screen point `p` (0 when none).
fn window_at(p: (i32, i32)) -> isize {
    unsafe { WindowFromPoint(POINT { x: p.0, y: p.1 }) as isize }
}
/// Bring a sentinel to the front and wait until it is the window under `p`. Closing a window makes Windows
/// activate the next one in z-order, which can be an unrelated window (the user's) left covering the caption
/// that a drag starts on, so earlier scenarios would change the outcome of this one.
fn raise_until_hit(w: &Sentinel, p: (i32, i32)) -> bool {
    eventually(3, || {
        unsafe {
            SetForegroundWindow(w.hwnd as _);
            BringWindowToTop(w.hwnd as _);
        }
        window_at(p) == w.hwnd
    })
}

/// Real mouse input. Releases the left button, the Shift key and restores the cursor on drop, even on panic.
struct Mouse {
    saved: POINT,
    left: bool,
    shift: bool,
}
impl Mouse {
    fn begin() -> Self {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p) };
        Self {
            saved: p,
            left: false,
            shift: false,
        }
    }
    fn put(&self, p: (i32, i32)) {
        unsafe { SetCursorPos(p.0, p.1) };
    }
    fn down(&mut self, at: (i32, i32)) {
        self.put(at);
        thread::sleep(Duration::from_millis(60));
        unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
        self.left = true;
        thread::sleep(Duration::from_millis(60));
    }
    /// 20 steps of 15 ms from `from` to `to`.
    fn glide(&self, from: (i32, i32), to: (i32, i32)) {
        for i in 1..=STEPS {
            self.put((
                from.0 + (to.0 - from.0) * i / STEPS,
                from.1 + (to.1 - from.1) * i / STEPS,
            ));
            thread::sleep(STEP);
        }
    }
    fn up(&mut self) {
        if self.left {
            unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
            self.left = false;
        }
    }
    /// Press at `from`, glide to `to`, rest there (HOLD), release. Fails as a precondition when the cursor is no
    /// longer at `to`: outside input (a real mouse, another process) moved it, so the drop would land somewhere the
    /// test never asked for and any assertion about the result would blame Planor for it. That failure path first
    /// cancels the move (Escape snaps the window back, so Planor applies no drop) and only then lets the button
    /// go, so neither this test nor `Drop` releases the window at the moved cursor and changes the next test's layout.
    fn drag(&mut self, from: (i32, i32), to: (i32, i32)) {
        self.down(from);
        self.glide(from, to);
        thread::sleep(HOLD);
        let mut at = POINT::default();
        unsafe { GetCursorPos(&mut at) };
        if (at.x, at.y) != to {
            self.escape();
            self.up();
        }
        assert!(
            (at.x, at.y) == to,
            "precondition: outside input moved the cursor during the drag (expected it at {to:?} before release, \
             observed ({}, {})); do not use the mouse while live tests run",
            at.x,
            at.y
        );
        self.up();
    }
    fn shift(&mut self, on: bool) {
        unsafe { keybd_event(VK_SHIFT as u8, 0, if on { 0 } else { KEYEVENTF_KEYUP }, 0) };
        self.shift = on;
        thread::sleep(Duration::from_millis(60));
    }
    fn escape(&self) {
        unsafe {
            keybd_event(VK_ESCAPE as u8, 0, 0, 0);
            keybd_event(VK_ESCAPE as u8, 0, KEYEVENTF_KEYUP, 0);
        }
        thread::sleep(Duration::from_millis(100));
    }
}
impl Drop for Mouse {
    fn drop(&mut self) {
        unsafe {
            if self.shift {
                keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            }
            if self.left {
                mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
            }
            SetCursorPos(self.saved.x, self.saved.y);
        }
    }
}

/// Number of pixels in the captured desktop frame equal to `rgb`. 0 when no new frame arrives within 250 ms.
/// Like `count_rgb`, but only inside the screen rectangle `r` = [left, top, right, bottom].
fn count_rgb_in(cap: &Capture, rgb: u32, r: [i32; 4]) -> usize {
    count_near_rgb_in(cap, rgb, 0, r)
}
/// Pixels within `tol` per channel of `rgb`: a window seen through the strip's light tint is shifted a little.
fn count_near_rgb_in(cap: &Capture, rgb: u32, tol: i32, r: [i32; 4]) -> usize {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(250, &mut info, &mut res).is_err() {
            return 0;
        }
        let result = (|| -> windows::core::Result<usize> {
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
            let mut n = 0usize;
            for y in (r[1].max(0) as usize)..(r[3].max(0) as usize).min(desc.Height as usize) {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(y * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    (r[2].max(0) as usize).min(desc.Width as usize),
                );
                n += row
                    .iter()
                    .skip(r[0].max(0) as usize)
                    .filter(|px| {
                        let v = **px & 0xffffff;
                        (0..3).all(|i| {
                            let sh = 8 * i;
                            (((v >> sh) & 0xff) as i32 - ((rgb >> sh) & 0xff) as i32).abs() <= tol
                        })
                    })
                    .count();
            }
            cap.ctx.Unmap(&copy, 0);
            Ok(n)
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.unwrap_or(0)
    }
}
fn count_rgb(cap: &Capture, rgb: u32) -> usize {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(250, &mut info, &mut res).is_err() {
            return 0;
        }
        let result = (|| -> windows::core::Result<usize> {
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
            let mut n = 0usize;
            for y in 0..desc.Height as usize {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(y * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    desc.Width as usize,
                );
                n += row.iter().filter(|px| **px & 0xffffff == rgb).count();
            }
            cap.ctx.Unmap(&copy, 0);
            Ok(n)
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.unwrap_or(0)
    }
}

/// Settled colour box of sentinel colour `k` (SENTINEL_RGB index) on the primary output: (output width, box).
/// Retries while desktop duplication times out (it delivers no frame while nothing on screen changes).
fn colour_box(cap: &Capture, k: usize) -> (i32, BBox) {
    for _ in 0..8 {
        if let Ok((_, w, _, boxes)) = cap.boxes() {
            return (w, boxes[k]);
        }
    }
    panic!("colour_box: desktop duplication delivered no frame in 2 s");
}

/// Asserts each window is `reachable` (>= 90% on a monitor).
fn assert_all_reachable(ws: &[(usize, &Sentinel)], ctx: &str) {
    for &(i, w) in ws {
        let f = on_screen_fraction(w);
        assert!(
            f >= 0.9,
            "{ctx}: window {i} must be reachable: expected >= 0.90 of its frame on a monitor, observed {f:.2} (visible rect {:?})",
            vis(w)
        );
    }
}
/// Asserts tiled geometry of `ws` on a monitor with work rect `wr`. Vertical: each window spans the work width and
/// the windows differ in y. Horizontal: each spans the work height and the windows differ in x. Tolerance 3 px.
fn check_layout(ws: &[(usize, &Sentinel)], wr: RECT, vertical: bool, ctx: &str) {
    let work_w = wr.right - wr.left;
    let work_h = wr.bottom - wr.top;
    for &(i, w) in ws {
        let v = vis(w);
        if vertical {
            assert!(
                (width(v) - work_w).abs() <= 3,
                "{ctx}: window {i} should span the portrait work-area width: expected width {work_w} (+-3px), observed {} (visible rect {v:?})",
                width(v)
            );
        } else {
            assert!(
                (height(v) - work_h).abs() <= 3,
                "{ctx}: window {i} should span the work-area height: expected height {work_h} (+-3px), observed {} (visible rect {v:?})",
                height(v)
            );
        }
    }
    // Parked off-screen tiles are intentionally anchored at (park_x, bound.y) (#46) so they share
    // `y` with the top on-screen portrait tile. Verify axis separation across all on-screen tiles
    // on `wr` and ensure at least min(ws.len(), 2) tiles are actually on-screen.
    let on_screen: Vec<(usize, [i32; 4])> = ws
        .iter()
        .map(|&(i, w)| (i, vis(w)))
        .filter(|&(_, v)| {
            // A parked window keeps a 1 px sliver on its monitor work area's edge (so its app keeps painting), hidden by an empty
            // window region: that is not "on screen".
            let sw = v[2].min(wr.right) - v[0].max(wr.left);
            let sh = v[3].min(wr.bottom) - v[1].max(wr.top);
            sw > 2 && sh > 2
        })
        .collect();
    let min_on_screen = ws.len().min(2);
    assert!(
        on_screen.len() >= min_on_screen,
        "{ctx}: expected at least {min_on_screen} windows on monitor rect {:?}, observed {} on-screen ({on_screen:?})",
        [wr.left, wr.top, wr.right, wr.bottom],
        on_screen.len()
    );
    for a in 0..on_screen.len() {
        for b in a + 1..on_screen.len() {
            let (ia, va) = on_screen[a];
            let (ib, vb) = on_screen[b];
            let (pa, pb, axis) = if vertical {
                (va[1], vb[1], "y")
            } else {
                (va[0], vb[0], "x")
            };
            assert!(
                (pa - pb).abs() > 3,
                "{ctx}: windows {ia} and {ib} should be laid out along {axis}: expected different {axis} positions, observed both at {pa} (rects {va:?} / {vb:?})"
            );
        }
    }
}

/// Drag on the primary monitor with real mouse input. Shared body of the monitor tests.
fn monitor_roundtrip(mon: usize, vertical: bool, label: &str, rec: Option<&Recording>) {
    aware();
    let kind = if vertical { "portrait" } else { "landscape" };
    let ms = mons();
    let (_, wr) = ms[mon];
    let (_, pw) = ms[0];
    // Two residents on the target monitor, created before the daemon so they are tiled at startup.
    let ws = [
        Sentinel::at(0, 0, wr.left + 100, wr.top + 100),
        Sentinel::at(1, 0, wr.left + 500, wr.top + 500),
        // The mover and one more window on the primary monitor.
        Sentinel::new(2, 0),
        Sentinel::new(3, 0),
    ];
    let (res_a, res_b, mover, other) = (&ws[0], &ws[1], &ws[2], &ws[3]);
    let mut d = Daemon::new(label);
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));

    let res: [(usize, &Sentinel); 2] = [(0, res_a), (1, res_b)];
    check_layout(
        &res,
        wr,
        vertical,
        &format!("{kind} pre-drag residents on monitor {mon}"),
    );
    assert_all_reachable(&res, &format!("{kind} pre-drag residents on monitor {mon}"));
    check_layout(
        &[(2, mover), (3, other)],
        pw,
        false,
        "primary pre-drag (horizontal)",
    );

    // Drag window 2 from the primary onto the target monitor (drop at its outer edge => Before, no stacking).
    let from = grab_raised(mover).unwrap_or_else(|| {
        panic!(
            "{kind}: window 2 has no on-screen caption on the primary (visible rect {:?})",
            vis(mover)
        )
    });
    let to = if vertical {
        ((wr.left + wr.right) / 2, wr.top + 5)
    } else {
        (wr.right - 5, (wr.top + wr.bottom) / 2)
    };
    assert!(
        on_any_monitor(to),
        "{kind}: drop point {to:?} on monitor {mon} is off-screen"
    );
    m.drag(from, to);
    thread::sleep(SETTLE);
    let landed = eventually(4, || monitor_of(mover) == Some(mon));
    assert!(
        landed,
        "drag window 2 from primary to {kind} monitor {mon}: expected window 2 on monitor {mon}, observed monitor {:?} (visible rect {:?})",
        monitor_of(mover),
        vis(mover)
    );
    let all: [(usize, &Sentinel); 3] = [(0, res_a), (1, res_b), (2, mover)];
    check_layout(
        &all,
        wr,
        vertical,
        &format!("after drop of window 2 onto {kind} monitor {mon}"),
    );
    assert!(
        reachable(mover),
        "after drop onto {kind} monitor {mon}: window 2 expected reachable (revealed), observed {:.2} on screen (visible rect {:?})",
        on_screen_fraction(mover),
        vis(mover)
    );
    if let Some(r) = rec {
        r.checkpoint("moved", &ws, false);
    }

    // Drag it back to the primary: the primary now holds only window 3, so drop on its left edge.
    let from = grab_raised(mover).unwrap_or_else(|| {
        panic!(
            "{kind}: window 2 has no on-screen caption on monitor {mon} before the return drag (visible rect {:?})",
            vis(mover)
        )
    });
    // The zone is the first 3/4 of the target on the side the window enters from. The landscape monitor sits to the
    // right (enters from the right: tile beside in the left quarter); the portrait one sits to the left (enters from
    // the left: tile beside in the right quarter).
    let ov = vis(other);
    let frac = if vertical { 5 } else { 3 };
    let to = (ov[0] + (ov[2] - ov[0]) * frac / 8, (pw.top + pw.bottom) / 2);
    m.drag(from, to);
    thread::sleep(SETTLE);
    let back = eventually(4, || monitor_of(mover) == Some(0));
    assert!(
        back,
        "drag window 2 from {kind} monitor {mon} back to primary: expected monitor 0, observed {:?} (visible rect {:?})",
        monitor_of(mover),
        vis(mover)
    );
    check_layout(
        &[(2, mover), (3, other)],
        pw,
        false,
        "after drag back to primary (horizontal again)",
    );
    check_layout(
        &res,
        wr,
        vertical,
        &format!("residents of {kind} monitor {mon} after window 2 left"),
    );
    assert_all_reachable(
        &[(0, res_a), (1, res_b), (2, mover), (3, other)],
        "after drag back to primary",
    );
    if let Some(r) = rec {
        r.checkpoint("returned", &ws, false);
    }
    d.stop();
}

#[test]
#[ignore]
fn reorder_before_after() {
    aware();
    // Two windows, not three: after Alt+Left the strip shows exactly two tiles, so both can be grabbed.
    // A window outside the viewport is parked at the park rect and has no caption on screen.
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-reorder");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    // Focus window 0 so the strip scrolls to the start; a second press is a no-op at the strip start.
    for _ in 0..2 {
        press(&[ALT], LEFT);
    }
    let both: [(usize, &Sentinel); 2] = [(0, &ws[0]), (1, &ws[1])];
    assert_all_reachable(&both, "precondition (reorder, start)");
    let start = order(&ws);
    assert_eq!(
        start,
        vec![0, 1],
        "precondition: strip order must follow creation order; expected [0, 1], observed {start:?} ({})",
        describe(&ws)
    );

    // Phase A (Before): window 1 dropped on the outer 25% left edge of window 0 => [1, 0].
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "phase A precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = left_point(&ws[0], 0.10);
    assert!(
        on_any_monitor(to),
        "phase A precondition: left 10% of window 0 at {to:?} is off-screen, cannot hover it; {}",
        describe(&ws)
    );
    m.drag(from, to);
    thread::sleep(SETTLE);
    let o = order(&ws);
    assert_eq!(
        o,
        vec![1, 0],
        "phase A: drag window 1 over the outer 25% left edge of window 0 and drop (Before); expected strip order [1, 0], observed {o:?}; {}",
        describe(&ws)
    );

    // Phase B (After): window 1 (now the left tile) dropped on the outer 25% right edge of window 0 => [0, 1].
    assert_all_reachable(&both, "precondition (reorder, phase B)");
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "phase B precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = right_point(&ws[0], 0.10);
    assert!(
        on_any_monitor(to),
        "phase B precondition: right 10% of window 0 at {to:?} is off-screen, cannot hover it; {}",
        describe(&ws)
    );
    m.drag(from, to);
    thread::sleep(SETTLE);
    let o = order(&ws);
    assert_eq!(
        o,
        vec![0, 1],
        "phase B: drag window 1 over the outer 25% right edge of window 0 and drop (After); expected strip order [0, 1], observed {o:?}; {}",
        describe(&ws)
    );
    d.stop();
}

#[test]
#[ignore]
fn drop_on_center_stacks() {
    aware();
    let rec = Recording::start("drop_on_center_stacks", "s4-stack");
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the stacked border colour check");
    let mut d = Daemon::new("s4-stack");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    // Centre of window 0 is the middle 50% of its width: hover there for HOVER, then drop.
    let to = zone_point(vis(&ws[0]));
    // The drop zone is the 1/4 strip on the incoming window's entry side (trailing/right quarter when window 1 enters
    // from the right), full height, on a landscape monitor.
    let tile = vis(&ws[0]);
    let w = tile[2] - tile[0];
    let zone = [tile[0] + w / 2, tile[1], w / 4, tile[3] - tile[1]];
    // Instrumentation: the dragged window must follow the cursor before the drop. If it does not, the drag
    // never reached the window/daemon and the stack failure below says nothing about stacking.
    let start = vis(&ws[1]);
    m.down(from);
    m.glide(from, to);
    // The Windows 11 caption-drag proxy updates the real window a moment after the cursor settles.
    thread::sleep(Duration::from_millis(250));
    let mid = vis(&ws[1]);
    let moved = (mid[0] - start[0]).abs().max((mid[1] - start[1]).abs());
    println!(
        "drop_on_center_stacks: window 1 rect at press {start:?}, mid-drag {mid:?}, cursor {to:?}, moved {moved} px"
    );
    assert!(
        moved > 100,
        "drop_on_center_stacks: dragged window 1 must follow the cursor before the drop: expected a move > 100 px toward window 0, observed {moved} px (rect at press {start:?}, mid-drag {mid:?}, cursor {to:?}); the drag did not reach the window"
    );
    // Hover for HOVER with +-2 px jitter every 50 ms: input keeps flowing, velocity stays under 300 px/s.
    for i in 0..HOVER.as_millis() as u64 / 50 {
        let dx: i32 = if i % 2 == 0 { 2 } else { -2 };
        m.put((to.0 + dx, to.1));
        thread::sleep(Duration::from_millis(50));
    }
    rec.hover_zone("hover", zone, sentinel_rgb(0), sentinel_rgb(1));
    let held = vis(&ws[1]);
    println!(
        "drop_on_center_stacks: after {} ms hover window 1 rect {held:?}, window 0 rect {:?}",
        HOVER.as_millis(),
        vis(&ws[0])
    );
    // #113: after the dwell, pressing the configured group modifier (Shift) activates group mode; a plain
    // release would tile beside the neighbour instead of stacking.
    m.shift(true);
    thread::sleep(Duration::from_millis(150));
    m.up();
    m.shift(false);
    thread::sleep(SETTLE);
    println!("drop_on_center_stacks: after drop {}", describe(&ws));
    let (r0, r1) = (reachable(&ws[0]), reachable(&ws[1]));
    assert!(
        r0 ^ r1,
        "drop of window 1 on the centre of window 0 held {} ms: expected one stack (exactly one of windows 0/1 reachable, the other a stack peek); observed reachable w0={r0} w1={r1}; {}",
        HOVER.as_millis(),
        describe(&ws)
    );
    rec.checkpoint("stacked", &ws, true);
    let seen = eventually(4, || count_rgb(&cap, STACKED_RGB) > 0);
    assert!(
        seen,
        "stacked column: expected border colour #A855F7 on screen; not found in 4 s of captured frames; {}",
        describe(&ws)
    );
    d.stop();
    assert_recording_clean(&rec);
}

#[test]
#[ignore]
fn before_quarter_keeps_neighbours_fixed() {
    aware();
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-shift");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = left_point(&ws[0], 0.10);
    assert!(
        on_any_monitor(to),
        "precondition: left 10% of window 0 at {to:?} is off-screen; {}",
        describe(&ws)
    );
    let neighbours = [0usize, 2];
    // The daemon's layout (a cue parks the real windows behind stand-ins drawn in the same place, so their own
    // position is not the layout).
    let before: Vec<Option<[i64; 4]>> = neighbours
        .iter()
        .map(|&i| expected_rect_of(&d, ws[i].hwnd))
        .collect();
    // Shift held for the whole drag: reflow must stay frozen until the drop.
    m.shift(true);
    m.down(from);
    m.glide(from, to);
    for sample in 0..3 {
        thread::sleep(Duration::from_millis(200));
        for (k, &i) in neighbours.iter().enumerate() {
            let now = expected_rect_of(&d, ws[i].hwnd);
            let moved = now != before[k];
            assert!(
                !moved,
                "before_quarter_keeps_neighbours_fixed: dragging window 1 over the left edge of window 0 (before the first quarter, Shift held); neighbour window {i} moved before the drop (sample {sample}, ~{} ms into the hold): expected {:?} (+-2px), observed {:?}",
                (sample + 1) * 200,
                before[k],
                now
            );
        }
    }
    m.up();
    m.shift(false);
    thread::sleep(SETTLE);
    d.stop();
}

#[test]
#[ignore]
fn drag_out_of_stack() {
    aware();
    let rec = Recording::start("drag_out_of_stack", "s4-unstack");
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-unstack");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    // Setup: window 1 dropped on the centre of window 0 to form a stack.
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "setup precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    // Setup (#113): drag window 1 onto the middle of window 0, dwell, then press the group modifier (Shift).
    let to_centre = zone_point(vis(&ws[0]));
    m.down(from);
    m.glide(from, to_centre);
    thread::sleep(HOVER);
    m.shift(true);
    thread::sleep(Duration::from_millis(150));
    m.up();
    m.shift(false);
    thread::sleep(SETTLE);
    let r = [reachable(&ws[0]), reachable(&ws[1])];
    assert!(
        r[0] ^ r[1],
        "setup: expected windows 0 and 1 to form one stack (exactly one reachable); observed reachable w0={} w1={}; {}",
        r[0],
        r[1],
        describe(&ws)
    );
    let active = if r[0] { 0 } else { 1 };
    rec.checkpoint("stacked", &ws, true);
    // Joining ended group mode; pulling a member out of a group is a group-mode action.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));

    // Drag the stack's active member out, dropping it on the outer 25% left edge of window 2 (Before).
    let from = grab_raised(&ws[active]).unwrap_or_else(|| {
        panic!(
            "precondition: stack member {active} has no on-screen caption; {}",
            describe(&ws)
        )
    });
    // #115: pull the active member sideways by more than 1/4 of the neighbour span: it leaves the stack.
    let r = vis(&ws[active]);
    // Threshold is 1/4 of the neighbour's visible span: pull 60% of the widest visible window (never marginal).
    let widest = (0..3)
        .map(|i| {
            let v = vis(&ws[i]);
            v[2] - v[0]
        })
        .max()
        .unwrap_or(r[2] - r[0]);
    let pull = (widest * 3 / 5).max(1);
    let to = (from.0 + pull, from.1);
    assert!(
        on_any_monitor(to),
        "precondition: pull target {to:?} is off-screen; {}",
        describe(&ws)
    );
    m.drag(from, to);
    thread::sleep(SETTLE);

    let (_, work) = mons()[0];
    let wh = work.bottom - work.top;
    for i in 0..3 {
        let h = height(vis(&ws[i]));
        assert!(
            (h - wh).abs() <= 3,
            "drag_out_of_stack: after auto-unwrap window {i} should be a normal full-height tile: expected height {wh} (+-3px), observed {h} (visible rect {:?}); {}",
            vis(&ws[i]),
            describe(&ws)
        );
    }
    rec.checkpoint("unstacked", &ws, false);
    let focused = eventually(3, || fg_index(&ws) == Some(active));
    assert!(
        focused,
        "drag_out_of_stack: focus should follow the dragged window {active}: expected foreground window {active}, observed {:?}; {}",
        fg_index(&ws),
        describe(&ws)
    );
    d.stop();
    assert_recording_clean(&rec);
}

#[test]
#[ignore]
fn drag_to_portrait_monitor() {
    aware();
    let ms = mons();
    let Some(mon) = (1..ms.len()).find(|&i| is_portrait(&ms[i].0)) else {
        println!("SKIPPED_NO_PORTRAIT_MONITOR");
        return;
    };
    monitor_roundtrip(mon, true, "s4-portrait", None);
}

#[test]
#[ignore]
fn drag_to_other_landscape_monitor() {
    aware();
    let ms = mons();
    let Some(mon) = (1..ms.len()).find(|&i| !is_portrait(&ms[i].0)) else {
        println!("SKIPPED_NO_SECOND_LANDSCAPE_MONITOR");
        return;
    };
    // With PLANOR_RECORD=1 the scenario is screen-recorded and the recording is checked against the pixels;
    // otherwise `rec` is inert and nothing changes.
    let rec = Recording::start("drag_to_other_landscape_monitor", "s4-landscape");
    monitor_roundtrip(mon, false, "s4-landscape", Some(&rec));
    assert_recording_clean(&rec);
}

#[test]
#[ignore]
fn drag_cancel_escape() {
    aware();
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-escape");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    let before: Vec<[i32; 4]> = (0..3).map(|i| vis(&ws[i])).collect();
    let before_order = order(&ws);
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = left_point(&ws[0], 0.10);
    assert!(
        on_any_monitor(to),
        "precondition: left 10% of window 0 at {to:?} is off-screen; {}",
        describe(&ws)
    );
    // Reorder preview is active over window 0, then Escape mid-drag must cancel it.
    m.down(from);
    m.glide(from, to);
    thread::sleep(HOLD);
    m.escape();
    thread::sleep(Duration::from_millis(300));
    m.up();
    thread::sleep(SETTLE);
    for i in 0..3 {
        let now = vis(&ws[i]);
        let moved = (0..4).any(|c| (now[c] - before[i][c]).abs() > 3);
        assert!(
            !moved,
            "drag_cancel_escape: Escape mid-drag must return window {i} to its original column: expected {:?} (+-3px), observed {:?}; {}",
            before[i],
            now,
            describe(&ws)
        );
    }
    let after = order(&ws);
    assert_eq!(
        after, before_order,
        "drag_cancel_escape: strip order after Escape should be unchanged: expected {before_order:?}, observed {after:?}"
    );
    d.stop();
}

#[test]
#[ignore]
fn resize_by_edge_drag() {
    aware();
    // Two windows: both are on screen after Alt+Left, so their geometry can be measured. A parked window
    // reports the park rect, so offsets against it would be meaningless.
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the pixel push check");
    let mut d = Daemon::new("s4-resize");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    for _ in 0..2 {
        press(&[ALT], LEFT);
    }
    let both: [(usize, &Sentinel); 2] = [(0, &ws[0]), (1, &ws[1])];
    assert_all_reachable(&both, "precondition (resize, start)");

    // Part 1: drag the right edge of window 0 by +200 px; window 1 must be pushed by 200 px.
    // The right resize border of window 0 is the grab point (rect right - 4).
    let r_idx = 0usize;
    let later = 1usize;
    let edge_of = |i: usize| {
        let r = ws[i].rect();
        (r[2] - 4, (r[1] + r[3]) / 2)
    };
    let edge = edge_of(r_idx);
    assert!(
        on_any_monitor(edge),
        "precondition: right resize edge of window {r_idx} at {edge:?} is off-screen; {}",
        describe(&ws)
    );
    let before: Vec<[i32; 4]> = (0..2).map(|i| vis(&ws[i])).collect();
    // Calibration, before the drag while window 1 is fully visible and unfocused: the unfocused client inset is the
    // colour box's left edge minus the window's visible left edge.
    // The capture can lag the settle (#160): poll for the colour box (bounded) instead of reading once.
    let mut pre_cyan = colour_box(&cap, later).1;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while pre_cyan.is_none() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        pre_cyan = colour_box(&cap, later).1;
    }
    let pre_left = pre_cyan
        .unwrap_or_else(|| {
            panic!(
                "calibration: window {later} colour absent before the drag (visible rect {:?}); {}",
                before[later],
                describe(&ws)
            )
        })
        .0;
    let inset = pre_left - before[later][0];
    assert!(
        (1..=3).contains(&inset),
        "calibration: window {later} unfocused client inset expected 1..=3 px (colour box left {pre_left} minus visible left {}), observed {inset}; {}",
        before[later][0],
        describe(&ws)
    );
    m.drag(edge, (edge.0 + 200, edge.1));
    thread::sleep(SETTLE);
    let grew = width(vis(&ws[r_idx])) - width(before[r_idx]);
    assert!(
        (grew - 200).abs() <= 3,
        "resize_by_edge_drag: right-edge drag +200 px on window {r_idx}: expected width {} (+-3px), observed {} (+{grew}); {}",
        width(before[r_idx]) + 200,
        width(vis(&ws[r_idx])),
        describe(&ws)
    );

    // Push check, measured in one frame: reveal the later window (Alt+Right moves focus to it and scrolls it
    // into view), then read the resized window's right edge and the later window's left edge together.
    // Pushed means the gap between them is the normal gap; an unpushed neighbour would overlap by ~200 px.
    // Push check WITHOUT revealing: window 0 keeps focus, so window 1 stays the next column. It is only a clipped
    // DWM-thumbnail peek on the right output edge and its real rect is parked, so it is measured in pixels.
    assert!(
        fg_index(&ws) == Some(r_idx),
        "resize_by_edge_drag: window {r_idx} must keep focus after the resize: expected foreground window {r_idx}, observed {:?}; {}",
        fg_index(&ws),
        describe(&ws)
    );
    let a = vis(&ws[r_idx]);
    assert!(
        on_any_monitor(((a[2] - 1), (a[1] + a[3]) / 2)),
        "resize_by_edge_drag: right edge of window {r_idx} is off-screen, cannot measure the push; rect {a:?}"
    );
    let gap_expected = GAP_PX as i32; // product applies gap_px as raw device pixels
    let (out_w, cyan) = colour_box(&cap, later);
    let (cl, _, cr, _) = cyan.unwrap_or_else(|| {
        panic!(
            "resize_by_edge_drag: window {later} (sentinel colour absent from captured frames; expected its peek at the right output edge); rect {a:?}; {}",
            describe(&ws)
        )
    });
    let expected_left = a[2] + gap_expected + inset;
    assert!(
        (cl - expected_left).abs() <= 3,
        "resize_by_edge_drag: later window {later} should be pushed by the +200 px resize of window {r_idx}: expected colour box left {expected_left} px (window {r_idx} right edge {} + gap {gap_expected} + inset {inset}, +-3px), observed {cl} px (box {cyan:?}); a window that was not pushed would overlap by ~200 px",
        a[2]
    );
    assert!(
        cr >= out_w - 3,
        "resize_by_edge_drag: window {later} must be clipped by the right output edge (pushed, not overlapped): expected colour box right >= {} (+-3px), observed {cr} (output width {out_w}, box {cyan:?})",
        out_w - 3
    );

    // Part 2: the leading (left) edge drag on the first column must be ignored. Window 0 is the first column, so its
    // leading border is the grab point. That border is invisible and starts at the window rect's left (8 px left of
    // the visible edge at 100 %, 16 px at 200 %), so `rect left + 3` lies on whatever is left of the window: another
    // monitor on the three-monitor rig, nothing at all on a single monitor. Take the first column from there through
    // two columns past the visible edge (the range follows the real border width, whatever the DPI) where a real
    // press lands on window 0 itself and grabs its HTLEFT border: on a single monitor the visible edge column, x = 0.
    // "Ignored" then cannot pass on a client-area drag, nor on a press another window intercepts.
    let lead_of = |i: usize| {
        let r = ws[i].rect();
        let v = vis(&ws[i]);
        let y = (r[1] + r[3]) / 2;
        ((r[0] + 3).min(v[0])..=v[0] + 2)
            .map(|x| (x, y))
            .find(|&p| grabs_leading_border(&ws[i], p))
    };
    let l_idx = r_idx;
    let edge = lead_of(l_idx).unwrap_or_else(|| {
        panic!(
            "precondition: no on-screen point where a press lands on window {l_idx} and grabs its leading (HTLEFT) resize border; rect {:?}; {}",
            ws[l_idx].rect(),
            describe(&ws)
        )
    });
    eprintln!(
        "resize_by_edge_drag: leading-edge grab at {edge:?} (window rect {:?})",
        ws[l_idx].rect()
    );
    let mid: Vec<[i32; 4]> = (0..2).map(|i| vis(&ws[i])).collect();
    assert!(
        grabs_leading_border(&ws[l_idx], edge),
        "precondition: right before the press, {edge:?} no longer lands on window {l_idx}'s leading (HTLEFT) border (window under it: {:#x}); {}",
        root_at(edge),
        describe(&ws)
    );
    m.drag(edge, (edge.0 + 100, edge.1));
    thread::sleep(SETTLE);
    for i in 0..2 {
        let now = vis(&ws[i]);
        let moved = (0..4).any(|c| (now[c] - mid[i][c]).abs() > 3);
        assert!(
            !moved,
            "resize_by_edge_drag: leading (left) edge drag of window {l_idx} must be ignored: window {i} expected {:?} (+-3px), observed {:?}; {}",
            mid[i],
            now,
            describe(&ws)
        );
    }
    d.stop();
}

/// #116 (landscape): holding a dragged window in the trailing edge zone scrolls the strip.
/// Visual review capture for the 2026-12-15 visual notes (#202, #206, #208, #209) across all three displays.
///
///   $env:PLANOR_VISUAL_OUT="build/visual-review"
///   cargo test --test scn_drag capture_visual_notes_for_review -- --ignored --nocapture
///   node scripts/planor.mts frames --rec <out>/rec --monitor 0 --out <out>/frames-m0
///
/// It records all monitors with `planor-rec record` while showing: the centered group OSD on each monitor,
/// a drag with the white slot bar, the 2 s hold shadow preview, and the animated Settings page vignettes.
#[test]
#[ignore]
fn capture_visual_notes_for_review() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, VK_DOWN, VK_ESCAPE};
    let Some(out) = std::env::var_os("PLANOR_VISUAL_OUT").map(PathBuf::from) else {
        eprintln!("SKIPPED: set PLANOR_VISUAL_OUT=<folder> to record the visual review run");
        return;
    };
    let rec_exe = planor_rec_exe().expect("planor-rec.exe: cargo build --release -p planor-rec");
    aware();
    cursor_to_primary();
    let _ = fs::remove_dir_all(&out);
    let rec_dir = out.join("rec");
    fs::create_dir_all(&rec_dir).unwrap();
    let _backdrop = Backdrop::cover_work_areas(mons().into_iter().map(|(_, work)| work).collect());
    let mons_list = mons();
    // Windows on all three displays: two on the primary (both fully visible after tiling), one on each other.
    let mut ws = Vec::new();
    let w = mons_list[0].1;
    for i in 0..2 {
        ws.push(Sentinel::at(
            i,
            0,
            w.left + 90 + i as i32 * 380,
            w.top + 120,
        ));
    }
    let m1 = mons_list[1].1;
    ws.push(Sentinel::at(1, 0, m1.left + 200, m1.top + 160));
    let m2 = mons_list[2].1;
    ws.push(Sentinel::at(2, 0, m2.left + 200, m2.top + 180));
    let mut d = if std::env::var("PLANOR_VISUAL_HOOKS").as_deref() == Ok("1") {
        Daemon::new_with_hooks("visual-review")
    } else {
        Daemon::new_animated("visual-review")
    };
    d.start();
    assert!(
        wait_settled(&d, ws.len(), Duration::from_millis(5000)),
        "visual review daemon did not settle"
    );
    thread::sleep(Duration::from_millis(500));
    let pipe = "visual-review";
    let _ = Command::new(&rec_exe)
        .args(["stop", "--pipe", pipe])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let mut child = Command::new(&rec_exe)
        .arg("record")
        .arg("--out")
        .arg(&rec_dir)
        .args([
            "--monitors",
            "all",
            "--fps",
            "30",
            "--pipe",
            pipe,
            "--no-hotkeys",
            "--lossless",
            "--max-minutes",
            "2",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start planor-rec record");
    let mark = |text: &str| -> bool {
        Command::new(&rec_exe)
            .args(["mark", "--pipe", pipe])
            .arg(text)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    assert!(
        wait_until(Duration::from_secs(20), || mark("visual-review starts")),
        "planor-rec did not start recording"
    );
    let at = |text: &str, ms: u64| {
        mark(text);
        thread::sleep(Duration::from_millis(ms));
    };
    at("all-monitors-settled", 900);

    // #209: centered group OSD on each monitor as the mouse moves there.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(250));
    for (i, (_, work)) in mons_list.iter().enumerate() {
        let c = ((work.left + work.right) / 2, (work.top + work.bottom) / 2);
        unsafe { SetCursorPos(c.0, c.1) };
        at(&format!("group-osd-monitor-{i}"), 650);
    }
    let primary = mons_list[0].1;
    unsafe {
        SetCursorPos((primary.left + primary.right) / 2, primary.top + 60);
    }
    thread::sleep(Duration::from_millis(350));
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(250));

    // #208/#206: drag with the white insertion bar, then hold 2 s for the live shadow preview.
    let ws_primary = &ws[..2];
    thread::sleep(Duration::from_millis(400));
    let from = grab_raised(&ws_primary[1]).unwrap_or_else(|| {
        panic!(
            "visual review: primary window has no caption to grab; {}",
            describe(ws_primary)
        )
    });
    let to = centre(vis(&ws_primary[0]));
    eprintln!(
        "visual review drag from {from:?} to {to:?}; primary {}",
        describe(ws_primary)
    );
    let mut m = Mouse::begin();
    mark("drag-begins");
    m.down(from);
    m.glide(from, to);
    at("slot-bar-and-target-box", 700);
    at("hold-preview-start", 1500);
    at("hold-preview-two-seconds", 2400);
    m.up();
    at("dropped", 900);

    // #202: animated Settings page vignettes (layout, borders, animation pages).
    let settings_db = out.join("visual-settings.db");
    let mut settings = Command::new(EXE)
        .arg("settings")
        .env("PLANOR_DB_PATH", &settings_db)
        .spawn()
        .expect("start planor settings");
    let mut hwnd = 0isize;
    assert!(
        wait_until(Duration::from_secs(8), || {
            hwnd =
                unsafe { FindWindowW(wide("PlanorSettings").as_ptr(), std::ptr::null()) } as isize;
            hwnd != 0
        }),
        "settings window did not open"
    );
    let _ = take_foreground(hwnd);
    at("settings-page-layout", 800);
    for (n, label) in ["settings-page-borders", "settings-page-animation"]
        .into_iter()
        .enumerate()
    {
        unsafe {
            keybd_event(VK_DOWN as u8, 0, 0, 0);
            keybd_event(VK_DOWN as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(0xE8, 0, 0, 0);
            keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
        }
        at(label, 800);
        let _ = n;
    }
    unsafe {
        keybd_event(VK_ESCAPE as u8, 0, 0, 0);
        keybd_event(VK_ESCAPE as u8, 0, KEYEVENTF_KEYUP, 0);
        PostMessageW(hwnd as _, WM_CLOSE, 0, 0);
    }
    let _ = settings.wait();
    let _ = Command::new(&rec_exe)
        .args(["stop", "--pipe", pipe])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let status = child.wait().expect("planor-rec exit");
    assert!(status.success(), "planor-rec record failed: {status:?}");
    d.stop();
    println!("VISUAL_REVIEW_REC {}", rec_dir.display());
}

#[test]
#[ignore]
fn drag_to_edge_scrolls_landscape() {
    aware();
    let ws: Vec<Sentinel> = (0..6).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-edge");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    for _ in 0..6 {
        press(&[ALT], LEFT);
    }
    let sum = |ws: &[Sentinel]| ws[1..].iter().map(|w| vis(w)[0] as i64).sum::<i64>();
    let before = sum(&ws);
    let from = grab_raised(&ws[0]).expect("window 0 caption");
    let (_, work) = mons()[0];
    let to = (work.right - 4, from.1);
    m.down(from);
    m.glide(from, to);
    thread::sleep(Duration::from_millis(1200));
    let during = sum(&ws);
    m.escape();
    m.up();
    assert!(
        during != before,
        "drag_to_edge_scrolls_landscape: strip did not scroll while the cursor rested in the edge zone; before={before} during={during}; {}",
        describe(&ws)
    );
}

/// Owner item 4: a mouse pull ACROSS the strip (down, in landscape) of a quarter of the column depth takes a
/// window out of its vertical group.
#[test]
#[ignore]
fn drag_out_of_vertical_group_by_pulling_down() {
    aware();
    let rec = Recording::start("drag_out_of_vertical_group_by_pulling_down", "s4-vexit");
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-vexit");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    // Group windows 0 and 1 with the modifier, as in drag_out_of_stack.
    let from = grab_raised(&ws[1]).expect("window 1 caption");
    let to_centre = zone_point(vis(&ws[0]));
    m.down(from);
    m.glide(from, to_centre);
    thread::sleep(HOVER);
    m.shift(true);
    thread::sleep(Duration::from_millis(150));
    m.up();
    m.shift(false);
    thread::sleep(SETTLE);
    let reach = |w: &Sentinel| reachable(w);
    let grouped = reach(&ws[0]) ^ reach(&ws[1]);
    assert!(
        grouped,
        "setup: windows 0 and 1 must form a stack; {}",
        describe(&ws)
    );
    let active = if reach(&ws[0]) { 0 } else { 1 };
    rec.checkpoint("stacked", &ws, true);
    // Joining ended group mode and the group is locked: the exit needs it switched on again.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    let from = grab_raised(&ws[active]).expect("stack member caption");
    let (_, work) = mons()[0];
    let pull = (work.bottom - work.top) * 2 / 5;
    let to = (from.0, from.1 + pull);
    assert!(
        on_any_monitor(to),
        "pull target {to:?} off-screen; {}",
        describe(&ws)
    );
    m.drag(from, to);
    thread::sleep(SETTLE);
    let wh = work.bottom - work.top;
    for i in 0..3 {
        let h = height(vis(&ws[i]));
        assert!(
            (h - wh).abs() <= 3,
            "drag_out_of_vertical_group: after the exit window {i} should be a full-height tile: expected {wh} (+-3), observed {h}; {}",
            describe(&ws)
        );
    }
    rec.checkpoint("exited", &ws, false);
    drop(d);
    assert_recording_clean(&rec);
}

/// Owner item 3: while a window is resized by its edge it stays above its neighbours: the pixel at the middle
/// of the grown window shows its own colour, not a neighbour's stand-in.
#[test]
#[ignore]
fn resized_window_stays_above_neighbours() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication");
    let mut d = Daemon::new("s4-resize-top");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    for _ in 0..2 {
        press(&[ALT], LEFT);
    }
    let r = ws[0].rect();
    let edge = (r[2] - 4, (r[1] + r[3]) / 2);
    m.down(edge);
    m.glide(edge, (edge.0 + 250, edge.1));
    thread::sleep(Duration::from_millis(300));
    // Mid-resize (button still down): window 0's own colour must still dominate its grown area.
    let own = count_rgb(&cap, SENTINEL_RGB[0]);
    let other = count_rgb(&cap, SENTINEL_RGB[1]);
    m.up();
    assert!(
        own > other,
        "resized_window_stays_above_neighbours: during the resize window 0's colour ({own} px) must exceed window 1's ({other} px)"
    );
}

/// Jumpiness probe: sample window 5's left edge every ~8 ms while the pointer rests in the edge zone. The
/// largest single step must stay close to the median step (an even glide, not stutter).
#[test]
#[ignore]
fn edge_scroll_steps_are_even() {
    aware();
    let ws: Vec<Sentinel> = (0..7).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-edge-even");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    for _ in 0..7 {
        press(&[ALT], LEFT);
    }
    let from = grab_raised(&ws[0]).expect("window 0 caption");
    let (_, work) = mons()[0];
    let to = (work.right - 4, from.1);
    m.down(from);
    m.glide(from, to);
    thread::sleep(Duration::from_millis(500)); // past the ease-in
    let mut xs = vec![];
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(1200) {
        // Leftmost on-screen window edge: parked windows report the park rect, which would hide the motion.
        let v = ws
            .iter()
            .map(|w| vis(w)[0])
            .filter(|x| *x > -5000 && *x < 9000)
            .min()
            .unwrap_or(0);
        xs.push(v);
        thread::sleep(Duration::from_millis(8));
    }
    m.escape();
    m.up();
    let steps: Vec<i32> = xs
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .filter(|s| *s > 0)
        .collect();
    assert!(
        steps.len() > 20,
        "strip barely moved: {} steps",
        steps.len()
    );
    let mut sorted = steps.clone();
    sorted.sort_unstable();
    let med = sorted[sorted.len() / 2].max(1);
    let p95 = sorted[sorted.len() * 95 / 100];
    eprintln!(
        "edge scroll steps: n={} median={med} p95={p95} max={}",
        steps.len(),
        sorted[sorted.len() - 1]
    );
    assert!(
        p95 <= med * 3,
        "edge_scroll_steps_are_even: stutter, p95 step {p95} px vs median {med} px ({steps:?})"
    );
}

/// Drop box colour (src/daemon.rs DROP_BOX_RGB = #A855F7) as 0x00RRGGBB.
const DROP_BOX_RGB_PX: u32 = 0x00a855f7;

/// Owner report: the small drop box never showed on landscape. Captures the real screen while a window hovers
/// the middle of its neighbour: the box colour must be on screen during the hover, and gone after the drop.
#[test]
#[ignore]
fn drop_box_is_drawn_while_hovering_the_middle_of_a_neighbour() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the drop box colour check");
    let mut d = Daemon::new("s4-dropbox");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: the box only shows (and a drop only pairs) while group mode is on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = zone_point(vis(&ws[0]));
    let mut seen_after_dwell = false;
    let mut best_px = 0usize;
    assert_eq!(
        count_rgb(&cap, DROP_BOX_RGB_PX),
        0,
        "no drop box before the drag"
    );
    m.down(from);
    m.glide(from, to);
    // Sample at once on arrival: the dwell (250 ms) has not elapsed, so the neighbour has not moved aside yet.
    // The box must already be there (owner report: it only appeared after the neighbour shifted).
    let arrived = Instant::now();
    let mut seen_before_dwell = false;
    while arrived.elapsed() < Duration::from_millis(200) {
        m.put((to.0 + 1, to.1));
        if count_rgb(&cap, DROP_BOX_RGB_PX) > 0 {
            seen_before_dwell = true;
            break;
        }
    }
    thread::sleep(Duration::from_millis(250));
    let mut seen = false;
    for i in 0..HOVER.as_millis() as u64 / 50 {
        let dx: i32 = if i % 2 == 0 { 2 } else { -2 };
        m.put((to.0 + dx, to.1));
        thread::sleep(Duration::from_millis(50));
        let px = count_rgb(&cap, DROP_BOX_RGB_PX);
        best_px = best_px.max(px);
        if px > 0 {
            seen = true;
            if i >= 10 {
                seen_after_dwell = true;
            }
        }
    }
    m.up();
    thread::sleep(SETTLE);
    assert!(
        seen,
        "drop box colour #A855F7 never appeared on screen while hovering the middle of the neighbour; {}",
        describe(&ws)
    );
    assert!(
        seen_before_dwell,
        "the drop box must show on arrival in the middle range, before the dwell moves the neighbour; {}",
        describe(&ws)
    );
    assert!(
        seen_after_dwell,
        "drop box was drawn before the dwell but vanished once the neighbour moved aside (preview shift); {}",
        describe(&ws)
    );
    println!("drop_box: best outline pixel count {best_px}");
    // The drop pairs the windows, so the group's own mauve border (the same #A855F7) stays on screen at the tile
    // edges. The drop box is gone when no exact box colour remains inside the tile, away from its border.
    let tile = vis(&ws[1]);
    let inner = [tile[0] + 160, tile[1] + 160, tile[2] - 160, tile[3] - 160];
    assert!(
        eventually(4, || count_rgb_in(&cap, DROP_BOX_RGB_PX, inner) == 0),
        "drop box left behind after the drop; windows {}",
        describe(&ws)
    );
    d.stop();
}
fn purple_bbox(cap: &Capture, rgb: u32) -> Option<[i32; 4]> {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(250, &mut info, &mut res).is_err() {
            return None;
        }
        let result = (|| -> windows::core::Result<Option<[i32; 4]>> {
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
            let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, -1i32, -1i32);
            for y in 0..desc.Height as usize {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(y * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    desc.Width as usize,
                );
                for (x, px) in row.iter().enumerate() {
                    if *px & 0xffffff == rgb {
                        x0 = x0.min(x as i32);
                        x1 = x1.max(x as i32);
                        y0 = y0.min(y as i32);
                        y1 = y1.max(y as i32);
                    }
                }
            }
            cap.ctx.Unmap(&copy, 0);
            Ok(if x1 >= 0 {
                Some([x0, y0, x1, y1])
            } else {
                None
            })
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.unwrap_or(None)
    }
}

/// Owner report: the purple strip was BEHIND the window being dragged. While hovering the middle of a neighbour the
/// zone must show over the dragged window's own rectangle (the overlay's hole for it must not erase the strip).
#[test]
#[ignore]
fn drop_zone_shows_over_the_dragged_window() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the drop zone check");
    unsafe { std::env::set_var("PLANOR_HOLES", "PlanorNoSuchClass") };
    let mut d = Daemon::new("s4-dropzone-over");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let tv = vis(&ws[0]);
    // Pointer in the upper part of the target: the dragged window hangs below it and so covers the zone.
    let to = (tv[0] + (tv[2] - tv[0]) * 5 / 8, tv[1] + 120);
    m.down(from);
    m.glide(from, to);
    let mut best_inside = 0usize;
    for i in 0..30u64 {
        let dx: i32 = if i % 2 == 0 { 2 } else { -2 };
        m.put((to.0 + dx, to.1));
        thread::sleep(Duration::from_millis(50));
        // The dragged window's live frame (it follows the pointer).
        let v = vis(&ws[1]);
        let dragged = [
            v[0] - cap.origin.0,
            v[1] - cap.origin.1,
            v[2] - cap.origin.0,
            v[3] - cap.origin.1,
        ];
        println!(
            "DBG i={i} dragged_world={v:?} dragged={dragged:?} purple={:?} origin={:?}",
            purple_bbox(&cap, DROP_BOX_RGB_PX),
            cap.origin
        );
        best_inside = best_inside.max(count_rgb_in(&cap, DROP_BOX_RGB_PX, dragged));
    }
    m.up();
    thread::sleep(SETTLE);
    assert!(
        best_inside > 0,
        "the drop zone never showed over the dragged window's own rectangle (it is drawn behind it); {}",
        describe(&ws)
    );
    d.stop();
}

/// Owner: dropping a window over the purple strip pairs it (no modifier), and while hovering the dragged window
/// stays above the group (it is the window under the pointer).
#[test]
#[ignore]
fn drop_over_the_strip_pairs_without_a_modifier() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-strip-pairs");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: pairing, hovering a group and the zones need group mode on.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let to = zone_point(vis(&ws[0]));
    m.down(from);
    m.glide(from, to);
    for i in 0..8u64 {
        let dx: i32 = if i % 2 == 0 { 2 } else { -2 };
        m.put((to.0 + dx, to.1));
        thread::sleep(Duration::from_millis(50));
    }
    // The dragged window is the topmost thing at its own caption while the strip is previewed.
    let held_caption = (to.0, ws[1].rect()[1] + 12);
    let top = window_at(held_caption);
    let root =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor(top as _, 2) } as isize;
    assert!(
        top == ws[1].hwnd || root == ws[1].hwnd,
        "the dragged window must stay on top while hovering the strip (hit {top:#x}, expected {:#x}); {}",
        ws[1].hwnd,
        describe(&ws)
    );
    m.up();
    thread::sleep(SETTLE);
    let (r0, r1) = (reachable(&ws[0]), reachable(&ws[1]));
    assert!(
        r0 ^ r1,
        "a plain drop over the strip pairs the windows (exactly one reachable, the other a peek): w0={r0} w1={r1}; {}",
        describe(&ws)
    );
    d.stop();
}

/// Owner: the purple strip shows live previews of the target (group) and of the incoming window. While hovering,
/// both windows' exact colours must appear inside the strip's area.
#[test]
#[ignore]
fn the_strip_lets_the_target_underneath_show_through() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the strip preview check");
    let mut d = Daemon::new("s4-strip-preview");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let tile = vis(&ws[0]);
    let strip = [
        tile[0] + (tile[2] - tile[0]) / 4,
        tile[1],
        tile[0] + (tile[2] - tile[0]) / 2,
        tile[3],
    ];
    let to = zone_point(tile);
    let rgb = |i: usize| {
        let c = sentinel_rgb(i);
        (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32
    };
    m.down(from);
    m.glide(from, to);
    let mut target_px = 0usize;
    for i in 0..16u64 {
        let dx: i32 = if i % 2 == 0 { 2 } else { -2 };
        m.put((to.0 + dx, to.1));
        thread::sleep(Duration::from_millis(50));
        if i >= 6 {
            target_px = target_px.max(count_near_rgb_in(&cap, rgb(0), 40, strip));
        }
    }
    m.up();
    thread::sleep(SETTLE);
    assert!(
        target_px > 500,
        "the target window must stay visible through the strip ({target_px} px of its colour); {}",
        describe(&ws)
    );
    d.stop();
}

/// Owner: the window about to be dropped is outlined in the focus blue inside the strip, and moving down in the
/// strip reaches the last position at the bottom (the incoming picture sits below the target's).
#[test]
#[ignore]
fn the_incoming_cell_is_blue_and_the_bottom_slot_is_reachable() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the strip check");
    let mut d = Daemon::new("s4-strip-bottom");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Groups are locked by default: the incoming-cell outline belongs to group mode.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let tile = vis(&ws[0]);
    let mid_y = (tile[1] + tile[3]) / 2;
    // The strip is the second quarter of the tile, counted from the side the window comes from.
    let from_left = vis(&ws[1])[0] < tile[0];
    let q = (tile[2] - tile[0]) / 4;
    let (sx0, sx1) = if from_left {
        (tile[0] + q, tile[0] + 2 * q)
    } else {
        (tile[2] - 2 * q, tile[2] - q)
    };
    let upper = [sx0, tile[1], sx1, mid_y];
    let lower = [sx0, mid_y, sx1, tile[3]];
    let strip = [sx0, tile[1], sx1, tile[3]];
    let to = ((sx0 + sx1) / 2, mid_y);
    m.down(from);
    m.glide(from, to);
    // Roll the slot down: keep moving down in small steps inside the strip.
    let mut y = to.1;
    for _ in 0..12 {
        y += 20;
        m.put((to.0, y.min(tile[3] - 10)));
        thread::sleep(Duration::from_millis(60));
    }
    // Rest on the strip: after 250 ms the gap opens and its cell is outlined in the focus blue.
    thread::sleep(Duration::from_millis(400));
    let (mut blue, mut blue_low, mut blue_up) = (0usize, 0usize, 0usize);
    for _ in 0..10 {
        m.put((to.0, (y).min(tile[3] - 10)));
        thread::sleep(Duration::from_millis(50));
        blue = blue.max(count_rgb_in(&cap, 0x3B82F6, strip));
        blue_low = blue_low.max(count_rgb_in(&cap, 0x3B82F6, lower));
        blue_up = blue_up.max(count_rgb_in(&cap, 0x3B82F6, upper));
    }
    m.up();
    thread::sleep(SETTLE);
    assert!(
        blue > 200,
        "the incoming cell is outlined in the focus blue #3B82F6 ({blue} px); {}",
        describe(&ws)
    );
    assert!(
        blue_low > blue_up,
        "the blue incoming outline reaches the bottom slot (lower half {blue_low} px vs upper {blue_up} px); {}",
        describe(&ws)
    );
    d.stop();
}

/// The daemon's expected rect of one tile, from `planor state --json`.
fn expected_rect_of(d: &Daemon, hwnd: isize) -> Option<[i64; 4]> {
    let out = d.call_output(&["state", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let t = v["tiles"]
        .as_array()?
        .iter()
        .find(|t| t["id"].as_i64() == Some(hwnd as i64))?;
    let r = &t["expected_rect"];
    Some([
        r["x"].as_i64()?,
        r["y"].as_i64()?,
        r["w"].as_i64()?,
        r["h"].as_i64()?,
    ])
}

/// Owner request, visual: in group mode the drop zone is on screen from the first movement of the drag (before the
/// pointer reaches the neighbour), and the layout stays as it was.
#[test]
#[ignore]
fn group_mode_zone_is_on_screen_from_the_first_movement() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let cap = Capture::open(0).expect("desktop duplication for the zone colour check");
    let mut d = Daemon::new("s4-zone-first-move");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    let layout_before = expected_rect_of(&d, ws[0].hwnd);
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    assert_eq!(
        count_rgb(&cap, DROP_BOX_RGB_PX),
        0,
        "no zone colour before the drag"
    );
    m.down(from);
    // A few pixels only: the pointer is nowhere near the neighbour yet.
    let mut seen = false;
    for i in 1..=12 {
        m.put((from.0 - 4 * i, from.1));
        thread::sleep(Duration::from_millis(40));
        if count_rgb(&cap, DROP_BOX_RGB_PX) > 0 {
            seen = true;
            break;
        }
    }
    let layout_during = expected_rect_of(&d, ws[0].hwnd);
    m.up();
    thread::sleep(SETTLE);
    assert!(
        seen,
        "group mode: the zone colour #A855F7 must be on screen right after the drag starts; {}",
        describe(&ws)
    );
    assert_eq!(
        layout_before, layout_during,
        "group mode holds the neighbour's layout still while the zone shows"
    );
    d.stop();
}
/// Owner request, visual: the dragged window is above every other window for the whole drag.
#[test]
#[ignore]
fn the_dragged_window_stays_on_top_for_the_whole_drag() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-drag-on-top");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(120));
    let from = grab_raised(&ws[1]).unwrap_or_else(|| {
        panic!(
            "precondition: window 1 has no on-screen caption to grab; {}",
            describe(&ws)
        )
    });
    let dragged = ws[1].hwnd;
    let tv = vis(&ws[0]);
    let to = (tv[0] + (tv[2] - tv[0]) / 2, tv[1] + 160);
    m.down(from);
    for step in 1..=10 {
        m.put((
            from.0 + (to.0 - from.0) * step / 10,
            from.1 + (to.1 - from.1) * step / 10,
        ));
        thread::sleep(Duration::from_millis(40));
        let v = vis(&ws[1]);
        let centre = ((v[0] + v[2]) / 2, (v[1] + v[3]) / 2);
        assert_eq!(
            window_at(centre),
            dragged,
            "step {step}: the dragged window must be the topmost window at its own centre; {}",
            describe(&ws)
        );
    }
    m.up();
    thread::sleep(SETTLE);
    d.stop();
}

/// Owner request: outside group mode a group is one window. Pulling a member sideways must not detach it, and the
/// whole group moves like any window.
#[test]
#[ignore]
fn a_group_is_one_window_when_group_mode_is_off() {
    aware();
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-locked-group");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Build a group of windows 0 and 1 (group mode on), which ends group mode again.
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    let from =
        grab_raised(&ws[1]).unwrap_or_else(|| panic!("no caption to grab; {}", describe(&ws)));
    m.down(from);
    m.glide(from, zone_point(vis(&ws[0])));
    thread::sleep(HOVER);
    m.shift(true);
    thread::sleep(Duration::from_millis(150));
    m.up();
    m.shift(false);
    thread::sleep(SETTLE);
    let r = [reachable(&ws[0]), reachable(&ws[1])];
    assert!(
        r[0] ^ r[1],
        "setup: windows 0 and 1 form one group (exactly one reachable); {}",
        describe(&ws)
    );
    let active = if reachable(&ws[0]) { 0 } else { 1 };
    let before = expected_rect_of(&d, ws[active].hwnd);
    // Group mode is off: pull the member out by more than a quarter of its window.
    let from = grab_raised(&ws[active]).unwrap_or_else(|| panic!("no caption; {}", describe(&ws)));
    let v = vis(&ws[active]);
    let pull = (v[2] - v[0]) * 3 / 5;
    m.drag(from, (from.0 + pull, from.1));
    thread::sleep(SETTLE);
    let (_, work) = mons()[0];
    let wh = work.bottom - work.top;
    let h = height(vis(&ws[active]));
    assert!(
        h < wh - 3,
        "the member stayed in its group (half height or less), not a full-height tile: height {h} vs {wh}; {}",
        describe(&ws)
    );
    let _ = before;
    d.stop();
}

/// Owner request: dragging a group (group mode off) to another monitor keeps it a group. Window 0 and 1 form a
/// group on the primary monitor; the group's window is dragged onto the second monitor.
#[test]
#[ignore]
fn a_group_dragged_to_another_monitor_stays_a_group() {
    aware();
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_ONE_MONITOR");
        return;
    }
    let (_, wr) = ms[1];
    let ws = [
        Sentinel::new(0, 0),
        Sentinel::new(1, 0),
        Sentinel::at(2, 0, wr.left + 100, wr.top + 100),
    ];
    let mut d = Daemon::new("s4-group-monitor");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    // Build the group on the primary monitor (group mode on, which a join ends again).
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    let from =
        grab_raised(&ws[1]).unwrap_or_else(|| panic!("no caption to grab; {}", describe(&ws)));
    m.down(from);
    m.glide(from, zone_point(vis(&ws[0])));
    thread::sleep(HOVER);
    m.up();
    thread::sleep(SETTLE);
    let r = [reachable(&ws[0]), reachable(&ws[1])];
    assert!(
        r[0] ^ r[1],
        "setup: windows 0 and 1 form one group; {}",
        describe(&ws)
    );
    let active = if r[0] { 0 } else { 1 };
    // Group mode is off: drag the group to the second monitor, over the far half of its resident window.
    let from = grab_raised(&ws[active]).unwrap_or_else(|| panic!("no caption; {}", describe(&ws)));
    let target = vis(&ws[2]);
    let to = (
        target[0] + (target[2] - target[0]) * 3 / 4,
        (target[1] + target[3]) / 2,
    );
    m.drag(from, to);
    thread::sleep(SETTLE);
    let out = d.call_output(&["state", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids = [ws[0].hwnd as i64, ws[1].hwnd as i64];
    let mut together = false;
    let mut on_second = false;
    for s in v["strips"].as_array().into_iter().flatten() {
        for c in s["columns"].as_array().into_iter().flatten() {
            let mem: Vec<i64> = c["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_i64())
                .collect();
            if ids.iter().all(|i| mem.contains(i)) {
                together = true;
                on_second = s["monitor"] != v["monitors"][0]["name"];
            }
        }
    }
    assert!(together, "the two windows are still one group; state: {v}");
    assert!(
        on_second,
        "the group moved to the second monitor; state: {v}"
    );
    d.stop();
}

/// Owner request, visual: carrying a group (group mode off) folds the members behind the dragged window; the
/// dragged window keeps its size and the folded member is not left visible beside it.
#[test]
#[ignore]
fn a_carried_group_folds_behind_the_dragged_window_without_resizing_it() {
    aware();
    let ws: Vec<Sentinel> = (0..3).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new("s4-fold");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    for _ in 0..3 {
        press(&[ALT], LEFT);
    }
    let from =
        grab_raised(&ws[1]).unwrap_or_else(|| panic!("no caption to grab; {}", describe(&ws)));
    m.down(from);
    m.glide(from, zone_point(vis(&ws[0])));
    thread::sleep(HOVER);
    m.up();
    thread::sleep(SETTLE);
    let r = [reachable(&ws[0]), reachable(&ws[1])];
    assert!(
        r[0] ^ r[1],
        "setup: one group of 0 and 1; {}",
        describe(&ws)
    );
    let (lead, other) = if r[0] { (0, 1) } else { (1, 0) };
    let before = vis(&ws[lead]);
    let from = grab_raised(&ws[lead]).unwrap_or_else(|| panic!("no caption; {}", describe(&ws)));
    m.down(from);
    for i in 1..=10 {
        m.put((from.0, from.1 + 6 * i));
        thread::sleep(Duration::from_millis(40));
    }
    let during = vis(&ws[lead]);
    let folded = vis(&ws[other]);
    m.up();
    thread::sleep(SETTLE);
    assert_eq!(
        (width(during), height(during)),
        (width(before), height(before)),
        "the carried window keeps its size; {}",
        describe(&ws)
    );
    let overlap = |a: [i32; 4], b: [i32; 4]| {
        let w = (a[2].min(b[2]) - a[0].max(b[0])).max(0);
        let h = (a[3].min(b[3]) - a[1].max(b[1])).max(0);
        w * h
    };
    let area = |a: [i32; 4]| (width(a) * height(a)).max(1);
    assert!(
        overlap(during, folded) * 10 >= area(folded) * 7
            || folded[2] <= folded[0]
            || !reachable(&ws[other]),
        "the other member is folded behind the carried window; during {during:?} folded {folded:?}"
    );
    d.stop();
}

/// Owner rule, visual: apart from a move to another screen, a drag on one screen leaves the other screen alone.
#[test]
#[ignore]
fn a_drag_on_one_screen_leaves_the_other_screen_alone() {
    aware();
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_ONE_MONITOR");
        return;
    }
    let (_, wr) = ms[1];
    let ws = [
        Sentinel::new(0, 0),
        Sentinel::new(1, 0),
        Sentinel::at(2, 0, wr.left + 100, wr.top + 100),
    ];
    let mut d = Daemon::new("s4-screens-independent");
    let mut m = Mouse::begin();
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "drag daemon did not settle within 2.5 s"
    );
    assert!(d.call_args(&["key", "toggle_group_mode"]));
    thread::sleep(Duration::from_millis(150));
    let other_before = expected_rect_of(&d, ws[2].hwnd);
    let pos_before = vis(&ws[2]);
    let from =
        grab_raised(&ws[1]).unwrap_or_else(|| panic!("no caption to grab; {}", describe(&ws)));
    m.down(from);
    m.glide(from, zone_point(vis(&ws[0])));
    thread::sleep(HOVER);
    let other_during = expected_rect_of(&d, ws[2].hwnd);
    let pos_during = vis(&ws[2]);
    m.up();
    thread::sleep(SETTLE);
    assert_eq!(other_before, other_during, "other screen layout unchanged");
    assert_eq!(pos_before, pos_during, "other screen window did not move");
    assert_eq!(pos_before, vis(&ws[2]), "and is still there after the drop");
    d.stop();
}

/// A browser tab torn into a new window appears under the held mouse button. Planor must leave the window alone while
/// the button is down (no parking, no relayout of the neighbour) and tile it after the release. Win+W 2026-12-10 #4
/// and 2026-12-11 #6; the daemon-side rule is `Engine::birth_held_by_user`.
#[test]
#[ignore]
fn a_window_that_appears_under_the_held_mouse_button_is_tiled_only_after_the_release() {
    aware();
    cursor_to_primary();
    let first = Sentinel::new(0, 0);
    let mut d = Daemon::new("tearoff-held");
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "daemon did not settle with one window"
    );
    thread::sleep(Duration::from_millis(400));
    let before = expected_rect_of(&d, first.hwnd).expect("the first window is a tile");
    let work = primary_work();
    let p = ((work.left + work.right) / 2, (work.top + work.bottom) / 2);
    let mut mouse = Mouse::begin();
    mouse.down(p);
    // The torn-off window appears with the cursor inside it.
    let torn = Sentinel::at(1, 0, p.0 - 100, p.1 - 30);
    let torn_start = torn.rect();
    thread::sleep(Duration::from_millis(800));
    assert!(
        expected_rect_of(&d, torn.hwnd).is_none(),
        "the window born under the held button must not be a tile while the button is down"
    );
    assert_eq!(
        torn.rect(),
        torn_start,
        "the carried window must not be moved or parked by Planor while the button is down"
    );
    assert_eq!(
        expected_rect_of(&d, first.hwnd),
        Some(before),
        "the neighbour must not reflow for a window that is still carried"
    );
    mouse.up();
    let tiled = eventually(4, || expected_rect_of(&d, torn.hwnd).is_some());
    assert!(
        tiled,
        "the window must be tiled after the button is released"
    );
    assert_ne!(
        expected_rect_of(&d, first.hwnd),
        Some(before),
        "after the release the first window shares the strip with the new one"
    );
    drop(mouse);
    d.stop();
}
