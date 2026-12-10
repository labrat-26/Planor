#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// Window animations Planor draws itself (docs/ANIMATION_DECISIONS.md). Live: real windows, DXGI capture.
// Run with: cargo test --test scn_animation -- --ignored --test-threads=1 --nocapture
// Colour boxes come from `Capture::boxes`: sentinel i has colour SENTINEL_RGB[i % 3], so at most 3 sentinels.

const N: usize = 3;

type Boxes = [BBox; N];

fn bw(b: BBox) -> i32 {
    b.map_or(0, |r| r.2 - r.0)
}

/// A daemon with animations and the replacement switch on.
fn animated_daemon(label: &str) -> Daemon {
    let d = Daemon::new_animated(label);
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    assert!(
        cfg.contains("native_replacement = true"),
        "example config key missing"
    );
    // 1500 ms instead of 180: the capture loop reads whole frames on the CPU (~25 ms each), and the colour boxes only
    // see a window above ~78% opacity. A slower run samples the same animation more densely; its shape is unchanged.
    let cfg = cfg
        .replace(
            "native_replacement = true",
            if std::env::var_os("PLANOR_ANIM_BASELINE").is_some() {
                "native_replacement = false"
            } else {
                "native_replacement = true"
            },
        )
        .replace(
            "duration_ms = 180",
            &format!(
                "duration_ms = {}",
                std::env::var("PLANOR_ANIM_MS").unwrap_or_else(|_| "1500".into())
            ),
        );
    // These tests measure the animation itself, so they must not depend on the machine's Windows "Animation effects"
    // setting (reduced motion would otherwise suppress every slide).
    let cfg = cfg.replace(
        "follow_reduced_motion = true",
        "follow_reduced_motion = false",
    );
    let ms = std::env::var("PLANOR_ANIM_MS").unwrap_or_else(|_| "1500".into());
    assert!(
        cfg.contains(&format!("duration_ms = {ms}")),
        "example duration key missing"
    );
    fs::write(&path, cfg).unwrap();
    d
}

/// Sample the primary output for `ms` and return every frame's boxes.
fn frames(cap: &Capture, ms: u64) -> Vec<Boxes> {
    // Only the part of the output above the taskbar: its icons would otherwise widen every window's box.
    // One row through the middle of the work area, every 2nd pixel: a window's width along that line.
    let work = primary_work();
    let top = primary_monitor().0.top;
    let mid = (work.top + work.bottom) / 2 - top;
    let until = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < until {
        if let Ok((_t, _w, _h, boxes)) = cap.boxes_rows(mid, mid + 1, 2) {
            out.push(boxes);
        }
    }
    out
}

/// Two settled windows; returns them with the daemon and a capture of the primary output.
fn two_settled(label: &str) -> (Vec<Sentinel>, Daemon, Capture) {
    aware();
    // Whatever screens are left, the test finds the primary one itself and keeps the cursor on it.
    cursor_to_primary();
    let (mon, hz) = primary_monitor();
    eprintln!(
        "primary monitor {}x{} at ({}, {}), {hz} Hz",
        mon.right - mon.left,
        mon.bottom - mon.top,
        mon.left,
        mon.top
    );
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = animated_daemon(label);
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "animation daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(300));
    let cap = Capture::open_primary_auto().expect("DXGI duplication of the primary monitor");
    (ws, d, cap)
}

#[test]
#[ignore]
fn fullscreen_grows_the_snapshot_to_the_monitor_and_back() {
    let (ws, mut d, cap) = two_settled("anim-fullscreen");
    let (mon, _) = primary_monitor();
    let screen_w = mon.right - mon.left;
    let h = ws[1].hwnd as HWND;
    unsafe {
        keybd_event_tap();
        SetForegroundWindow(h);
    }
    thread::sleep(Duration::from_millis(400));
    let tile = bw(frames(&cap, 100).last().unwrap()[1]);
    assert!(
        tile > 100 && tile < screen_w * 3 / 4,
        "precondition: window 1 is a half-screen tile, observed width {tile}"
    );
    unsafe {
        SetWindowLongPtrW(h, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
        SetWindowPos(
            h,
            null_mut(),
            mon.left,
            mon.top,
            screen_w,
            mon.bottom - mon.top,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
        );
    }
    // Enter: the snapshot stays 1:1 at the tile size while the neighbour slides away, then the real window lands.
    let seen = frames(&cap, 4000);
    assert_one_to_one_then_land(&widths_of(&seen, 1), tile, screen_w, "enter fullscreen");

    unsafe {
        SetWindowLongPtrW(h, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize);
        SetWindowPos(
            h,
            null_mut(),
            mon.left + screen_w / 2,
            mon.top,
            screen_w / 2,
            mon.bottom - mon.top,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
        );
    }
    let seen = frames(&cap, 4000);
    let widths = widths_of(&seen, 1);
    let end = *widths.last().unwrap();
    assert!(
        end < screen_w * 3 / 4,
        "expected the window back to a tile after leaving fullscreen, observed width {end}"
    );
    assert!(
        !widths[1..].contains(&0),
        "leaving fullscreen: the window went blank: {widths:?}"
    );
    d.stop();
}

/// Alt tap so Windows lets this process take the foreground.
unsafe fn keybd_event_tap() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, VK_MENU, keybd_event};
    unsafe {
        keybd_event(VK_MENU as u8, 0, 0, 0);
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

#[test]
#[ignore]
fn animations_stay_inside_the_gpu_and_frame_budgets() {
    let (mut ws, mut d, cap) = two_settled("anim-budget");
    assert!(d.call_args(&["perf", "--reset"]));
    // Play every effect once: open, minimize, restore, close.
    ws.push(Sentinel::new(2, 0));
    frames(&cap, 900);
    let w2 = ws.pop().unwrap();
    show(&w2, SW_MINIMIZE);
    frames(&cap, 900);
    show(&w2, SW_RESTORE);
    frames(&cap, 900);
    drop(w2);
    frames(&cap, 900);

    let out = d.call_output(&["perf", "--json"]);
    assert!(out.status.success(), "planor perf --json failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid perf JSON");
    let span = |name: &str| {
        v["spans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .cloned()
    };
    let budget = v["budgets"]["draw_budget_ms"].as_f64().unwrap();
    let gpu = span("gpu.draw").expect("no gpu.draw span: the overlay did not draw on the GPU");
    let gpu_p99 = gpu["p99_us"].as_f64().unwrap() / 1000.0;
    eprintln!(
        "gpu.draw: n={} p99={gpu_p99:.3} ms (budget {budget:.2} ms, one 120 Hz frame)",
        gpu["count"]
    );
    assert!(
        gpu["count"].as_u64().unwrap_or(0) >= 20,
        "expected the animations to cause overlay draws, observed {gpu}"
    );
    assert!(
        gpu_p99 < budget,
        "gpu.draw p99 {gpu_p99:.3} ms is over the {budget:.2} ms frame budget"
    );
    let draw = span("render.draw").expect("no render.draw span");
    let draw_p99 = draw["p99_us"].as_f64().unwrap() / 1000.0;
    assert!(
        draw_p99 < budget,
        "render.draw p99 {draw_p99:.3} ms is over the {budget:.2} ms frame budget"
    );
    let all = v["animation"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["action"] == "all"))
        .cloned()
        .expect("no animation frame stats");
    let (frames_n, dropped) = (
        all["frames"].as_u64().unwrap(),
        all["dropped"].as_u64().unwrap(),
    );
    eprintln!("animation frames: {all}");
    assert!(frames_n >= 20, "expected animated frames, observed {all}");
    assert!(
        dropped * 20 <= frames_n,
        "more than 5% of animated frames lost two or more refreshes: {dropped} of {frames_n} ({all})"
    );
    d.stop();
}

/// Every sentinel in `ws` is either parked at park_x or sits where the daemon expects it (state --json).
fn assert_placed_as_expected(d: &Daemon, ws: &[Sentinel], when: &str) {
    let out = d.call_output(&["state", "--json"]);
    assert!(out.status.success(), "{when}: planor state --json failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("state json");
    let tiles = v["tiles"].as_array().expect("tiles array");
    let park_x = v["park_x"].as_i64().expect("park_x") as i32;
    assert_eq!(
        tiles.len(),
        ws.len(),
        "{when}: expected {} tiles in the state, observed {}",
        ws.len(),
        tiles.len()
    );
    for (i, w) in ws.iter().enumerate() {
        let tile = tiles
            .iter()
            .find(|t| t["id"].as_i64() == Some(w.hwnd as i64))
            .unwrap_or_else(|| panic!("{when}: sentinel {i} missing from the state tiles"));
        let vis = w.visible();
        if tile["parked"].as_bool().unwrap() {
            assert!(
                vis.left >= park_x - 2,
                "{when}: parked sentinel {i} expected at x >= {park_x}, observed {}",
                vis.left
            );
        } else {
            let er = &tile["expected_rect"];
            let want = (
                er["x"].as_i64().unwrap() as i32,
                er["y"].as_i64().unwrap() as i32,
                er["w"].as_i64().unwrap() as i32,
                er["h"].as_i64().unwrap() as i32,
            );
            let got = (
                vis.left,
                vis.top,
                vis.right - vis.left,
                vis.bottom - vis.top,
            );
            assert!(
                (got.0 - want.0).abs() <= 2
                    && (got.1 - want.1).abs() <= 2
                    && (got.2 - want.2).abs() <= 2
                    && (got.3 - want.3).abs() <= 2,
                "{when}: sentinel {i} visible rect {got:?} != expected {want:?}"
            );
        }
    }
}

#[test]
#[ignore]
fn opening_and_closing_many_windows_at_once_ends_with_every_window_placed() {
    let (mut ws, mut d, cap) = two_settled("anim-bulk");
    // Eight windows in a burst: only the first few animate, the rest snap; every one must end up placed.
    for i in 2..10 {
        ws.push(Sentinel::new(i, 0));
    }
    frames(&cap, 2000);
    assert_placed_as_expected(&d, &ws, "after opening 8 windows at once");
    // Close six of them in a burst.
    ws.truncate(4);
    frames(&cap, 2000);
    assert_placed_as_expected(&d, &ws, "after closing 6 windows at once");
    d.stop();
}

// ---- the animations as the owner specified them (docs/animation.html) -------------------------------------------------
// A slide keeps the window's size and moves it, so its colour box keeps its WIDTH while its HEIGHT grows (sliding in
// from above, clipped by the monitor edge) or shrinks (sliding down past the taskbar). Boxes cover the whole work area.

/// Frames over the work area (above the taskbar), every 8th pixel.
fn frames_area(cap: &Capture, ms: u64) -> Vec<Boxes> {
    let bottom = primary_work().bottom - primary_monitor().0.top;
    let until = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < until {
        if let Ok((_t, _w, _h, boxes)) = cap.boxes_sampled(bottom, 8) {
            out.push(boxes);
        }
    }
    out
}
fn bh(b: BBox) -> i32 {
    b.map_or(0, |r| r.3 - r.1)
}
/// Frames of window `i` whose box is partly in view (taller than a tenth, shorter than 95% of `full_h`).
fn partial_h(seen: &[Boxes], i: usize, full_h: i32) -> Vec<(i32, i32)> {
    seen.iter()
        .map(|f| (bw(f[i]), bh(f[i])))
        .filter(|&(_, h)| h > full_h / 10 && h < full_h * 95 / 100)
        .collect()
}
fn assert_pure_slide(part: &[(i32, i32)], full_w: i32, what: &str) {
    for &(w, _) in part {
        assert!(
            (w - full_w).abs() <= 24,
            "{what}: the window changed width ({w} vs {full_w}) while sliding: {part:?}"
        );
    }
}

#[test]
#[ignore]
fn a_new_window_slides_in_from_above_at_full_size() {
    let (mut ws, mut d, cap) = two_settled("anim-open");
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(100));
        Sentinel::new(2, 0)
    });
    let seen = frames_area(&cap, 2200);
    ws.push(maker.join().unwrap());
    let last = seen.last().expect("no frames captured");
    let (full_w, full_h) = (bw(last[2]), bh(last[2]));
    assert!(
        full_w > 100 && full_h > 100,
        "expected window 2 in view when settled, observed {last:?}"
    );
    let part = partial_h(&seen, 2, full_h);
    assert!(
        part.len() >= 2,
        "expected at least 2 frames with the window partly slid in, observed {} of {}; heights {:?}",
        part.len(),
        seen.len(),
        seen.iter().map(|f| bh(f[2])).collect::<Vec<_>>()
    );
    if part.iter().any(|&(w, _)| (w - full_w).abs() > 24) {
        let first = seen.iter().position(|f| bh(f[2]) > 0).unwrap_or(0);
        eprintln!("OPEN_FRAMES first visible = {first}");
        for (n, f) in seen
            .iter()
            .enumerate()
            .skip(first.saturating_sub(1))
            .take(6)
        {
            eprintln!("OPEN_FRAME {n}: w0={:?} w1={:?} w2={:?}", f[0], f[1], f[2]);
        }
    }
    assert_pure_slide(&part, full_w, "open");
    let hs: Vec<i32> = seen.iter().map(|f| bh(f[2])).filter(|&h| h > 0).collect();
    assert!(
        hs.windows(2).all(|p| p[1] + 16 >= p[0]),
        "open: the window must only slide in, never back out: {hs:?}"
    );
    d.stop();
}

#[test]
#[ignore]
fn a_closing_window_slides_back_out_through_the_top() {
    // Closing slides the window sideways back under its neighbour (4bc3455): its width narrows, its height never changes.
    let (mut ws, mut d, cap) = two_settled("anim-close");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(1800));
    let settled = frames_area(&cap, 150);
    let (full_w, full_h) = (
        bw(settled.last().unwrap()[2]),
        bh(settled.last().unwrap()[2]),
    );
    assert!(
        full_w > 100 && full_h > 100,
        "precondition: window 2 in view, observed {:?}",
        settled.last()
    );
    drop(ws.pop().unwrap());
    let seen = frames_area(&cap, 2200);
    assert_sideways_slide(&seen, 2, full_w, full_h, "close");
    let narrowing: Vec<i32> = widths_of(&seen, 2).into_iter().filter(|&w| w > 0).collect();
    assert!(
        narrowing.windows(2).all(|p| p[1] <= p[0] + 16),
        "close: the window must only slide away, never back out: {narrowing:?}"
    );
    assert_eq!(
        bh(seen.last().unwrap()[2]),
        0,
        "expected the closed window gone when settled"
    );
    d.stop();
}

#[test]
#[ignore]
fn minimize_slides_down_past_the_taskbar_and_unminimize_slides_back_up() {
    let (mut ws, mut d, cap) = two_settled("anim-minimize");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(1800));
    let settled = frames_area(&cap, 150);
    let (full_w, full_h) = (
        bw(settled.last().unwrap()[2]),
        bh(settled.last().unwrap()[2]),
    );
    assert!(
        full_w > 100 && full_h > 100,
        "precondition: window 2 in view, observed {:?}",
        settled.last()
    );
    let w2 = ws.pop().unwrap();
    show(&w2, SW_MINIMIZE);
    let seen = frames_area(&cap, 2200);
    let part = partial_h(&seen, 2, full_h);
    assert!(
        part.len() >= 2,
        "expected at least 2 frames with the window partly slid down, observed {} of {}; heights {:?}",
        part.len(),
        seen.len(),
        seen.iter().map(|f| bh(f[2])).collect::<Vec<_>>()
    );
    assert_pure_slide(&part, full_w, "minimize");
    assert_eq!(
        bh(seen.last().unwrap()[2]),
        0,
        "expected the minimized window gone when settled"
    );
    show(&w2, SW_RESTORE);
    let seen = frames_area(&cap, 2200);
    let part = partial_h(&seen, 2, full_h);
    assert!(
        part.len() >= 2,
        "expected at least 2 frames with the window partly slid up, observed {} of {}; heights {:?}",
        part.len(),
        seen.len(),
        seen.iter().map(|f| bh(f[2])).collect::<Vec<_>>()
    );
    assert_pure_slide(&part, full_w, "unminimize");
    let end = bh(seen.last().unwrap()[2]);
    assert!(
        end > full_h * 9 / 10,
        "expected the window back in view (~{full_h}), observed {end}"
    );
    ws.push(w2);
    d.stop();
}

#[test]
#[ignore]
fn the_maximize_button_resizes_the_window_smoothly_and_back() {
    let (ws, mut d, cap) = two_settled("anim-maxbtn");
    let w1 = &ws[1];
    unsafe {
        keybd_event_tap();
        SetForegroundWindow(w1.hwnd as _);
    }
    thread::sleep(Duration::from_millis(500));
    let tile = bw(frames_area(&cap, 150).last().unwrap()[1]);
    let work_w = primary_work().right - primary_work().left;
    assert!(
        tile > 100 && tile < work_w * 3 / 4,
        "precondition: window 1 is a half-screen tile, observed {tile}"
    );
    show(w1, SW_MAXIMIZE);
    let seen = frames_area(&cap, 3500);
    assert_one_to_one_then_land(&widths_of(&seen, 1), tile, work_w, "maximize");
    // The neighbour slides out of the way smoothly meanwhile.
    let slide = widths_of(&seen, 0)
        .into_iter()
        .filter(|&w| w > 40 && w < tile - 40)
        .count();
    assert!(
        slide >= 2,
        "maximize: expected the neighbour to slide away over several frames, saw {slide}"
    );
    show(w1, SW_MAXIMIZE);
    let seen = frames_area(&cap, 3500);
    let end = bw(seen.last().unwrap()[1]);
    assert!(
        (end - tile).abs() <= 24,
        "expected the previous size ({tile}) back, observed {end}"
    );
    assert!(
        !widths_of(&seen, 1).contains(&0),
        "unmaximize: the window went blank: {:?}",
        widths_of(&seen, 1)
    );
    d.stop();
}

fn show(w: &Sentinel, cmd: i32) {
    unsafe { ShowWindow(w.hwnd as _, cmd) };
}

/// The focus border (a solid blue) must travel WITH a sliding window: during the slide its box may not reach beyond the
/// window's own colour box (the border used to sit at the final slot while the picture was still on its way in).
fn border_vs_window(cap: &Capture, ms: u64, win: usize, column: (i32, i32)) -> Vec<(BBox, BBox)> {
    let bottom = primary_work().bottom - primary_monitor().0.top;
    let until = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < until {
        // The border and the window are read from ONE frame (two captures a frame apart disagree by a frame of travel),
        // and the border only inside the window's own column (after a close the border moves to the neighbour).
        let Ok((boxes, border)) = cap.boxes_and_colour(bottom, 4, 0x3b82f6, 40, column) else {
            continue;
        };
        out.push((border, boxes[win]));
    }
    out
}
/// For every frame where the window is partly slid (not absent, not settled) a border in its column must not be taller
/// than the window itself. Returns how many such frames there were.
fn assert_border_follows(frames: &[(BBox, BBox)], full_h: i32, what: &str) {
    let mut mid_slide = 0;
    for (border, win) in frames {
        let Some(w) = win else { continue };
        let wh = w.3 - w.1;
        if wh <= 0 || wh > full_h * 95 / 100 {
            continue;
        }
        mid_slide += 1;
        if let Some(b) = border {
            let bh = b.3 - b.1;
            assert!(
                bh <= wh + 24,
                "{what}: the border ({bh} px tall, {border:?}) reaches beyond the sliding window ({wh} px tall, {win:?})"
            );
        }
    }
    assert!(
        mid_slide >= 2,
        "{what}: expected at least 2 frames mid-slide, saw {mid_slide} of {}",
        frames.len()
    );
}

/// Widths of window `i` over a capture, in frame order.
fn widths_of(seen: &[Boxes], i: usize) -> Vec<i32> {
    seen.iter().map(|f| bw(f[i])).collect()
}
/// Maximize and fullscreen keep the window's snapshot at its own size (1:1, never scaled) until the real window lands.
/// Before the landing every frame shows window `i` at the tile width (a couple of native-flash frames at the very start
/// are tolerated, a blank frame is not); after it every frame shows the window at full width.
fn assert_one_to_one_then_land(widths: &[i32], tile: i32, full: i32, what: &str) {
    let last_tile = widths
        .iter()
        .rposition(|&w| (w - tile).abs() <= 24)
        .unwrap_or_else(|| {
            panic!("{what}: the window was never seen at its tile width {tile}: {widths:?}")
        });
    let before = &widths[..=last_tile];
    let off: Vec<i32> = before
        .iter()
        .copied()
        .filter(|&w| (w - tile).abs() > 24)
        .collect();
    assert!(
        off.len() <= 3,
        "{what}: the snapshot was not held 1:1 at {tile} px; {} frames differed: {off:?}",
        off.len()
    );
    assert!(
        !before.contains(&0),
        "{what}: the window went blank before landing: {widths:?}"
    );
    // The single bare frame at the landing is tracked separately (entering_fullscreen_never_vanishes_on_landing).
    let after: Vec<i32> = widths[last_tile + 1..]
        .iter()
        .copied()
        .filter(|&w| w > 8)
        .collect();
    assert!(
        !after.is_empty() && after.iter().all(|&w| w > full - 60),
        "{what}: expected the window at full width ({full}) once landed: {after:?}"
    );
}
/// Once a window is on screen it must never vanish for a frame (a landing handoff that drops its overlay early).
fn assert_never_vanishes(widths: &[i32], what: &str) {
    if let Some(first) = widths.iter().position(|&w| w > 8) {
        let blank: Vec<usize> = widths[first..]
            .iter()
            .enumerate()
            .filter(|&(_, &w)| w <= 8)
            .map(|(i, _)| i + first)
            .collect();
        assert!(
            blank.is_empty(),
            "{what}: the window vanished for a frame at {blank:?} (of {}): {widths:?}",
            widths.len()
        );
    }
}

/// A window that slides sideways from or under its neighbour keeps its full height the whole time.
fn assert_sideways_slide(seen: &[Boxes], i: usize, full_w: i32, full_h: i32, what: &str) -> usize {
    let part: Vec<(i32, i32)> = seen
        .iter()
        .map(|f| (bw(f[i]), bh(f[i])))
        .filter(|&(w, _)| w > 8 && w < full_w * 95 / 100)
        .collect();
    assert!(
        part.len() >= 2,
        "{what}: expected at least 2 frames with the window partly slid, saw {} of {}",
        part.len(),
        seen.len()
    );
    for &(w, h) in &part {
        assert!(
            (h - full_h).abs() <= 24,
            "{what}: the window changed height ({h} vs {full_h}) while sliding sideways at width {w}: {part:?}"
        );
    }
    part.len()
}
/// While a window slides, the focus border must never appear as a tall slice across it.
fn assert_border_never_slices(frames: &[(BBox, BBox)], full_w: i32, full_h: i32, what: &str) {
    let mut mid = 0;
    for (border, win) in frames {
        let Some(w) = win else { continue };
        let ww = w.2 - w.0;
        if ww < 24 || ww > full_w * 95 / 100 {
            continue;
        }
        mid += 1;
        if let Some(b) = border {
            assert!(
                b.3 - b.1 <= full_h / 2,
                "{what}: a focus border ({b:?}) slices across the sliding window ({w:?})"
            );
        }
    }
    assert!(
        mid >= 2,
        "{what}: expected at least 2 mid-slide frames, saw {mid} of {}",
        frames.len()
    );
}

/// Entering fullscreen must never show a bare or wrong frame when the real window lands. FAILS intermittently (about 1
/// run in 3): window 0 shows in window 1's slot for one frame at the landing (first bad commit 5156e25).
#[test]
#[ignore]
fn entering_fullscreen_never_vanishes_on_landing() {
    let (ws, mut d, cap) = two_settled("anim-fs-vanish");
    let (mon, _) = primary_monitor();
    let screen_w = mon.right - mon.left;
    let h = ws[1].hwnd as HWND;
    unsafe {
        keybd_event_tap();
        SetForegroundWindow(h);
    }
    thread::sleep(Duration::from_millis(400));
    unsafe {
        SetWindowLongPtrW(h, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
        SetWindowPos(
            h,
            null_mut(),
            mon.left,
            mon.top,
            screen_w,
            mon.bottom - mon.top,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
        );
    }
    let seen = frames(&cap, 4000);
    d.stop();
    assert_never_vanishes(&widths_of(&seen, 1), "enter fullscreen");
}

#[test]
#[ignore]
fn the_border_travels_with_a_window_sliding_in() {
    let (mut ws, mut d, cap) = two_settled("anim-border-open");
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(100));
        Sentinel::new(2, 0)
    });
    // Window 2 will take the right half: its column is x 960..1920 on a 1920 px work area.
    let seen = border_vs_window(&cap, 2200, 2, (900, 1930));
    ws.push(maker.join().unwrap());
    let full_h = seen
        .iter()
        .filter_map(|(_, w)| w.map(|w| w.3 - w.1))
        .max()
        .unwrap_or(0);
    assert!(
        full_h > 100,
        "expected window 2 to come into view, observed {:?}",
        seen.last()
    );
    assert_border_follows(&seen, full_h, "open");
    d.stop();
}

#[test]
#[ignore]
fn the_border_travels_with_a_window_sliding_out() {
    let (mut ws, mut d, cap) = two_settled("anim-border-close");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(1800));
    let (full_w, full_h) = {
        let f = frames_area(&cap, 150);
        (bw(f.last().unwrap()[2]), bh(f.last().unwrap()[2]))
    };
    assert!(full_h > 100, "precondition: window 2 in view");
    drop(ws.pop().unwrap());
    let seen = border_vs_window(&cap, 2200, 2, (900, 1930));
    assert_border_never_slices(&seen, full_w, full_h, "close");
    d.stop();
}

/// A window that was already on screen and only moves (a neighbour opens or closes) must stay fully visible for the whole
/// animation. Right after the animation starts it used to vanish for 3 or 4 frames (the wallpaper showed through): the
/// moving neighbours were parked before the overlay's first frame was composed.
fn assert_never_blank(seen: &[Boxes], i: usize, full_w: i32, what: &str) {
    let widths: Vec<i32> = seen.iter().map(|f| bw(f[i])).collect();
    let bad: Vec<(usize, i32)> = widths
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, w)| w < full_w * 9 / 10)
        .collect();
    assert!(
        bad.is_empty(),
        "{what}: window {i} (a window that only moves, {full_w} px wide) went blank or shrank in {} frames: {bad:?}\nall widths: {widths:?}",
        bad.len()
    );
}

#[test]
#[ignore]
fn a_window_that_only_moves_never_flashes_blank_when_a_neighbour_opens() {
    let (mut ws, mut d, cap) = two_settled("anim-noflash-open");
    let full_w = bw(frames_area(&cap, 150).last().unwrap()[1]);
    assert!(
        full_w > 100,
        "precondition: window 1 in view, observed {full_w}"
    );
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(60));
        Sentinel::new(2, 0)
    });
    let seen = frames_area(&cap, 2200);
    ws.push(maker.join().unwrap());
    assert_never_blank(&seen, 1, full_w, "open");
    d.stop();
}

#[test]
#[ignore]
fn a_window_that_only_moves_never_flashes_blank_when_a_neighbour_closes() {
    let (mut ws, mut d, cap) = two_settled("anim-noflash-close");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(1800));
    let full_w = bw(frames_area(&cap, 150).last().unwrap()[1]);
    assert!(
        full_w > 100,
        "precondition: window 1 in view, observed {full_w}"
    );
    drop(ws.pop().unwrap());
    let seen = frames_area(&cap, 2200);
    assert_never_blank(&seen, 1, full_w, "close");
    d.stop();
}

#[test]
#[ignore]
fn closing_sprite_is_never_sliced_by_neighbour_focus_border() {
    let (mut ws, mut d, cap) = two_settled("anim-border-layer-close");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(1800));
    let (full_w, full_h) = {
        let f = frames_area(&cap, 150);
        (bw(f.last().unwrap()[2]), bh(f.last().unwrap()[2]))
    };
    assert!(
        full_h > 100,
        "precondition: window 2 settled in view, observed {full_h}"
    );
    drop(ws.pop().unwrap());
    // Window 1 takes focus and slides underneath window 2: its blue focus border must render behind the closing sprite.
    let seen = border_vs_window(&cap, 2200, 2, (980, 1900));
    assert_border_never_slices(&seen, full_w, full_h, "close under focus border");
    d.stop();
}

/// Evidence: writes the frames of an open (and a close) to PLANOR_FRAMES_DIR as BMPs.
#[test]
#[ignore]
fn dump_open_and_close_frames() {
    let Some(dir) = std::env::var_os("PLANOR_FRAMES_DIR").map(PathBuf::from) else {
        eprintln!("PLANOR_FRAMES_DIR is not set: nothing to dump");
        return;
    };
    fs::create_dir_all(&dir).unwrap();
    let (mut ws, mut d, cap) = two_settled("anim-dump");
    let work = primary_work();
    let (y0, y1) = (0, work.bottom - primary_monitor().0.top);
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(60));
        Sentinel::new(2, 0)
    });
    for i in 0..44 {
        let _ = cap.save_bmp(&dir.join(format!("open-{i:02}.bmp")), 4, y0, y1);
    }
    ws.push(maker.join().unwrap());
    thread::sleep(Duration::from_millis(2500));
    let w2 = ws.pop().unwrap();
    drop(w2);
    for i in 0..44 {
        let _ = cap.save_bmp(&dir.join(format!("close-{i:02}.bmp")), 4, y0, y1);
    }
    d.stop();
}

/// A launching app shows itself, then restores its own saved position and size a moment later (Chrome, Electron,
/// most Win32 apps: the `NEWBORN ... moved itself` lines in the diagnostics). Until the daemon has parked and
/// animated it, the real window must never be visible at the app's own place or size.
/// Owner report 2026-12-10: "flashing, especially when launching an app".
#[test]
#[ignore]
fn a_launching_app_that_moves_itself_never_shows_at_its_own_place_or_size() {
    let (mut ws, mut d, cap) = two_settled("anim-launch-flash");
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(100));
        let s = Sentinel::new(2, 0); // shows at (170, 70), 360x240
        thread::sleep(Duration::from_millis(60));
        unsafe {
            SetWindowPos(
                s.hwnd as HWND,
                null_mut(),
                700,
                300,
                820,
                560,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        s
    });
    let seen = frames_area(&cap, 2600);
    ws.push(maker.join().unwrap());
    let last = seen.last().expect("no frames captured");
    let (full_w, full_h) = (bw(last[2]), bh(last[2]));
    assert!(
        full_w > 100 && full_h > 100,
        "expected window 2 in view when settled, observed {last:?}"
    );
    // A frame showing window 2 at the app's own sizes (360 wide at launch, 820 after its own move) is a flash.
    let native: Vec<(usize, BBox)> = seen
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            let w = bw(f[2]);
            w > 8 && ((w - 360).abs() <= 24 || (w - 820).abs() <= 24) && (w - full_w).abs() > 60
        })
        .map(|(i, f)| (i, f[2]))
        .collect();
    assert!(
        native.is_empty(),
        "launch: the real window showed at its own size in {} frames (of {}): {:?}",
        native.len(),
        seen.len(),
        &native[..native.len().min(8)]
    );
    d.stop();
}
