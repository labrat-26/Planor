//! Deterministic scenario tests for the two pixel checker rules in `flagger.rs`:
//! `pixel_tile_blank` (`evaluate_blank_tiles`) and `pixel_black_flash` (`BlackFlashWatch`).
//!
//! The helpers here are private copies: the helpers of `flagger::tests` are private to that module
//! and cannot be imported. Every frame is synthetic and every timestamp is passed in, so the
//! tests never depend on the wall clock, a screen capture or a real desktop.

use super::*;

/// Half-size capture width of the 1920x1200 primary monitor used by most cases.
const FW: u32 = 960;
/// Half-size capture height of the 1920x1200 primary monitor.
const FH: u32 = 600;
/// Native width of the primary monitor.
const NW: u32 = 1920;
/// Native height of the primary monitor (work area plus taskbar).
const NH: u32 = 1200;
/// `COLOR_DESKTOP` of the test configuration.
const DESKTOP: [u8; 3] = [0, 0, 90];
/// A picture that is clearly neither the desktop colour nor pure black.
const PICTURE: [u8; 3] = [30, 30, 30];

fn mon0() -> MonitorSnap {
    let bounds = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1200,
    };
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    MonitorSnap {
        index: 0,
        name: "mon0".into(),
        bounds,
        work,
        taskbar_rects: taskbar_rects_for_monitor(bounds, work),
    }
}

/// A second landscape monitor left of the primary: negative desktop origin, index 1.
fn mon_left() -> MonitorSnap {
    let bounds = Rect {
        x: -1920,
        y: 0,
        w: 1920,
        h: 1200,
    };
    let work = Rect {
        x: -1920,
        y: 0,
        w: 1920,
        h: 1140,
    };
    MonitorSnap {
        index: 1,
        name: "mon1".into(),
        bounds,
        work,
        taskbar_rects: taskbar_rects_for_monitor(bounds, work),
    }
}

fn tile_on(hwnd: isize, mon: &MonitorSnap, r: Rect) -> TileSnap {
    TileSnap {
        hwnd,
        monitor_index: mon.index,
        monitor_name: mon.name.clone(),
        expected: r,
        actual_os: Some(r),
        parked: false,
        hidden: false,
        fullscreen: false,
        focused: false,
        stacked_inactive: false,
        process_name: Some("app.exe".into()),
        rule_action: Some("tile".into()),
        is_elevated: Some(false),
        is_cloaked: false,
        is_minimized: false,
        is_alive: true,
        is_on_current_desktop: true,
    }
}

fn scene(settled: bool, monitors: Vec<MonitorSnap>, tiles: Vec<TileSnap>) -> SceneSnapshot {
    SceneSnapshot {
        qpc_us: 1,
        seq: 1,
        settled,
        monitors,
        tiles,
        borders: vec![],
        holes: vec![],
        unmanaged_above: vec![],
    }
}

/// A flat BGRA frame of `w` x `h` pixels, every pixel `fill`.
fn frame_of(w: u32, h: u32, fill: [u8; 3]) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..w * h {
        v.extend_from_slice(&[fill[2], fill[1], fill[0], 255]);
    }
    v
}

/// A solid half-size (960x600) frame of the 1920x1200 primary monitor.
fn solid_frame(fill: [u8; 3]) -> Vec<u8> {
    frame_of(FW, FH, fill)
}

/// Byte offset of desktop point (`x`, `y`) in a `frame`-sized capture of a `native`-sized monitor
/// at `origin`; the same floor mapping the checker uses (test copy, not an import).
fn frame_idx(
    x: i32,
    y: i32,
    origin: (i32, i32),
    native: (u32, u32),
    frame: (u32, u32),
) -> Option<usize> {
    if native.0 == 0 || native.1 == 0 {
        return None;
    }
    let fx = (x as i64 - origin.0 as i64) * frame.0 as i64 / native.0 as i64;
    let fy = (y as i64 - origin.1 as i64) * frame.1 as i64 / native.1 as i64;
    if fx < 0 || fy < 0 || fx >= frame.0 as i64 || fy >= frame.1 as i64 {
        return None;
    }
    Some((fy as usize * frame.0 as usize + fx as usize) * 4)
}

fn put(frame: &mut [u8], idx: usize, rgb: [u8; 3]) {
    frame[idx..idx + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
}

/// Paint `rgb` at every sample point of the blank-tile grid that maps inside the frame.
fn paint_points(
    frame: &mut [u8],
    frame_size: (u32, u32),
    origin: (i32, i32),
    native: (u32, u32),
    pts: &[(i32, i32)],
    rgb: [u8; 3],
) -> usize {
    let mut painted = 0;
    for &(x, y) in pts {
        if let Some(idx) = frame_idx(x, y, origin, native, frame_size) {
            put(frame, idx, rgb);
            painted += 1;
        }
    }
    painted
}

/// The 16 x 12 sample points `evaluate_blank_tiles` takes in a visible tile rectangle `vis`
/// (8 px inset, cell centres), in desktop coordinates.
fn tile_sample_points(vis: Rect) -> Vec<(i32, i32)> {
    let (x0, y0) = (vis.x + 8, vis.y + 8);
    let (w, h) = (vis.w - 16, vis.h - 16);
    let mut pts = Vec::with_capacity(192);
    for gy in 0..12 {
        for gx in 0..16 {
            pts.push((x0 + (w * (2 * gx + 1)) / 32, y0 + (h * (2 * gy + 1)) / 24));
        }
    }
    pts
}

/// The 48 x 30 sample points `BlackFlashWatch` takes in a monitor work area, in desktop
/// coordinates (cell centres).
fn black_flash_points(work: Rect) -> Vec<(i32, i32)> {
    let mut pts = Vec::with_capacity(48 * 30);
    for gy in 0..30 {
        for gx in 0..48 {
            pts.push((
                work.x + (work.w * (2 * gx + 1)) / 96,
                work.y + (work.h * (2 * gy + 1)) / 60,
            ));
        }
    }
    pts
}

fn in_rect(r: Rect, x: i32, y: i32) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

/// Run `evaluate_blank_tiles` on monitor 0 (origin (0,0), half-size frame, native 1920x1200) with
/// the desktop colour of the test configuration and one `shown` answer for every window.
fn blank_flags(
    snap: &SceneSnapshot,
    monitor_index: i64,
    origin: (i32, i32),
    frame: &[u8],
    frame_size: (u32, u32),
    native: (u32, u32),
    shown: bool,
) -> Vec<FlagCandidate> {
    evaluate_blank_tiles(
        snap,
        monitor_index,
        origin,
        frame,
        frame_size.0,
        frame_size.1,
        native.0,
        native.1,
        DESKTOP,
        &|_| shown,
    )
}

/// A frame for `work` (at `origin`, `native` -> `frame_size`) that is `fill` everywhere except the
/// first `black_samples` black-flash sample points, which are pure black. Panics when a sample
/// point cannot be placed in the frame, so a geometry mistake in a test cannot hide a weak assert.
fn black_frame(
    work: Rect,
    origin: (i32, i32),
    native: (u32, u32),
    frame_size: (u32, u32),
    fill: [u8; 3],
    black_samples: usize,
) -> Vec<u8> {
    let mut f = frame_of(frame_size.0, frame_size.1, fill);
    let pts = black_flash_points(work);
    assert!(
        black_samples <= pts.len(),
        "asked for {black_samples} black samples but the grid has only {} points",
        pts.len()
    );
    let painted = paint_points(
        &mut f,
        frame_size,
        origin,
        native,
        &pts[..black_samples],
        [0, 0, 0],
    );
    assert_eq!(
        painted, black_samples,
        "all {black_samples} black sample points must map inside the {}x{} frame of work {work:?} at origin {origin:?}",
        frame_size.0, frame_size.1
    );
    f
}

#[allow(clippy::too_many_arguments)]
fn flash_eval_at(
    watch: &mut BlackFlashWatch,
    snap: &SceneSnapshot,
    monitor_index: i64,
    origin: (i32, i32),
    frame: &[u8],
    frame_size: (u32, u32),
    native: (u32, u32),
    t0: Instant,
    ms: u64,
    overlay_frame_id: u64,
) -> Vec<FlagCandidate> {
    watch.evaluate(
        snap,
        monitor_index,
        origin,
        frame,
        frame_size.0,
        frame_size.1,
        native.0,
        native.1,
        overlay_frame_id,
        t0 + Duration::from_millis(ms),
    )
}

/// Every helper frame follows an overlay render frame; tests that need a static overlay call
/// `flash_eval_at` with an unchanged overlay frame id.
#[allow(clippy::too_many_arguments)]
fn flash_eval(
    watch: &mut BlackFlashWatch,
    snap: &SceneSnapshot,
    monitor_index: i64,
    origin: (i32, i32),
    frame: &[u8],
    frame_size: (u32, u32),
    native: (u32, u32),
    t0: Instant,
    ms: u64,
) -> Vec<FlagCandidate> {
    flash_eval_at(
        watch,
        snap,
        monitor_index,
        origin,
        frame,
        frame_size,
        native,
        t0,
        ms,
        ms + 1,
    )
}

/// The black-flash sample points of `work` inside `r`.
fn black_points_in_rect(work: Rect, r: Rect) -> Vec<(i32, i32)> {
    black_flash_points(work)
        .into_iter()
        .filter(|&(x, y)| in_rect(r, x, y))
        .collect()
}

/// A tile whose visible part shows the desktop colour over 84 % of its samples is not flagged,
/// at 85 % (102 of 120 considered samples) it is flagged, and at 86 % it is flagged as well.
/// Two carve-outs (a hole and an unmanaged window would carve the same sample points) remove 72
/// of the 192 sample points, leaving 120 considered samples, so 85 % falls on a whole sample.
#[test]
fn blank_tile_threshold_flags_at_85_percent_and_not_at_84_percent() {
    let m = mon0();
    let work = m.work;
    let mut snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let all = tile_sample_points(work);
    assert_eq!(
        all.len(),
        192,
        "the blank-tile grid is 16 x 12 samples, got {}",
        all.len()
    );
    let carve_low = Rect {
        x: 0,
        y: 760,
        w: 1920,
        h: 400,
    };
    let carve_band = Rect {
        x: 0,
        y: 700,
        w: 960,
        h: 20,
    };
    snap.holes = vec![carve_low, carve_band];
    let masked: Vec<(i32, i32)> = all
        .iter()
        .copied()
        .filter(|&(x, y)| in_rect(carve_low, x, y) || in_rect(carve_band, x, y))
        .collect();
    let considered: Vec<(i32, i32)> = all
        .iter()
        .copied()
        .filter(|&(x, y)| !(in_rect(carve_low, x, y) || in_rect(carve_band, x, y)))
        .collect();
    assert_eq!(
        considered.len(),
        120,
        "the two carve-outs must hide 72 of the 192 samples (64 rows + 8 points), left {} considered",
        considered.len()
    );
    for (blank, pct, flagged) in [
        (101usize, "84.2", false),
        (102, "85.0", true),
        (103, "85.8", true),
    ] {
        let mut frame = solid_frame(PICTURE);
        // Everything the carve-outs hide is the desktop colour too: a masked sample counts neither way.
        paint_points(&mut frame, (FW, FH), (0, 0), (NW, NH), &masked, DESKTOP);
        paint_points(
            &mut frame,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &considered[..blank],
            DESKTOP,
        );
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "blank tile at {pct} % coverage ({blank} of 120 considered samples): expected flagged={flagged}, got {flags:?}"
        );
        if flagged {
            assert_eq!(
                flags[0].rule_code, "pixel_tile_blank",
                "blank tile at {pct} %: expected rule_code pixel_tile_blank, got {:?}",
                flags[0]
            );
            assert_eq!(
                flags[0].window_hwnd,
                Some(7),
                "blank tile at {pct} %: expected the flag on hwnd 7, got {:?}",
                flags[0]
            );
        }
    }
}

/// Sample points that lie inside a carved hole or under an unmanaged window are not considered.
/// A tile whose masked samples and 101 of its 120 considered samples show the desktop colour is
/// 84 % of the considered samples and must not be flagged; counting the 72 masked samples would
/// give 173 of 192 (90 %) and a false flag. The same scene flagged through `unmanaged_above`
/// behaves the same, 102 considered blank samples (85 %) still flag, and a tile with fewer than
/// 60 considered samples is never flagged.
#[test]
fn blank_tile_sampling_excludes_holes_and_unmanaged_windows() {
    let m = mon0();
    let work = m.work;
    let base = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let all = tile_sample_points(work);
    let carve_low = Rect {
        x: 0,
        y: 760,
        w: 1920,
        h: 400,
    };
    let carve_band = Rect {
        x: 0,
        y: 700,
        w: 960,
        h: 20,
    };
    let masked: Vec<(i32, i32)> = all
        .iter()
        .copied()
        .filter(|&(x, y)| in_rect(carve_low, x, y) || in_rect(carve_band, x, y))
        .collect();
    let considered: Vec<(i32, i32)> = all
        .iter()
        .copied()
        .filter(|&(x, y)| !(in_rect(carve_low, x, y) || in_rect(carve_band, x, y)))
        .collect();
    assert_eq!(
        masked.len(),
        72,
        "the carve-outs hide 72 sample points, got {}",
        masked.len()
    );
    assert_eq!(
        considered.len(),
        120,
        "120 sample points stay considered, got {}",
        considered.len()
    );
    let mut with_holes = base.clone();
    with_holes.holes = vec![carve_low, carve_band];
    let mut with_unmanaged = base.clone();
    with_unmanaged.unmanaged_above = vec![
        UnmanagedSnap {
            hwnd: 99,
            rect: carve_low,
            process_name: None,
        },
        UnmanagedSnap {
            hwnd: 98,
            rect: carve_band,
            process_name: None,
        },
    ];
    for (case, snap) in [
        ("carved holes", with_holes.clone()),
        ("unmanaged windows above", with_unmanaged),
    ] {
        let mut frame = solid_frame(PICTURE);
        paint_points(&mut frame, (FW, FH), (0, 0), (NW, NH), &masked, DESKTOP);
        paint_points(
            &mut frame,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &considered[..101],
            DESKTOP,
        );
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert!(
            flags.is_empty(),
            "{case}: 101 of 120 considered samples are the desktop colour (84.2 %; the 72 masked samples must not count, they would make 173/192 = 90 %): expected no flag, got {flags:?}"
        );
        paint_points(
            &mut frame,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &considered[101..102],
            DESKTOP,
        );
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert_eq!(
            flags.len(),
            1,
            "{case}: 102 of 120 considered samples are the desktop colour (85 %): expected 1 flag, got {flags:?}"
        );
    }
    // Fewer than 60 considered samples: 9 of the 12 rows hidden leaves 48, never flagged.
    let mut few = base.clone();
    few.holes = vec![Rect {
        x: 0,
        y: 330,
        w: 1920,
        h: 900,
    }];
    let left: Vec<(i32, i32)> = all
        .iter()
        .copied()
        .filter(|&(x, y)| !in_rect(few.holes[0], x, y))
        .collect();
    assert_eq!(
        left.len(),
        48,
        "the row carve-out must leave 3 rows = 48 considered samples, got {}",
        left.len()
    );
    let frame = solid_frame(DESKTOP);
    let flags = blank_flags(&few, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert!(
        flags.is_empty(),
        "48 considered samples is below the 60-sample minimum: expected no flag, got {flags:?}"
    );
}

/// A visible tile smaller than 160 px in either direction is not judged; 160 px is judged.
#[test]
fn blank_tile_smaller_than_160_px_is_skipped() {
    let m = mon0();
    let frame = solid_frame(DESKTOP);
    for (label, r, flagged) in [
        (
            "159 px wide",
            Rect {
                x: 0,
                y: 0,
                w: 159,
                h: 1140,
            },
            false,
        ),
        (
            "159 px tall",
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 159,
            },
            false,
        ),
        (
            "160 px wide",
            Rect {
                x: 0,
                y: 0,
                w: 160,
                h: 1140,
            },
            true,
        ),
        (
            "160 x 160 px",
            Rect {
                x: 0,
                y: 0,
                w: 160,
                h: 160,
            },
            true,
        ),
    ] {
        let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, r)]);
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "tile {r:?} ({label}) on an all-desktop frame: expected flagged={flagged}, got {flags:?}"
        );
    }
}

/// A tile on a portrait monitor with a negative desktop origin (index 1, x -1440..0) is judged
/// against that monitor's own capture and origin, and only that monitor's tiles are considered.
#[test]
fn blank_tile_on_a_negative_origin_portrait_monitor_is_judged_per_monitor() {
    let m0 = mon0();
    let bounds = Rect {
        x: -1440,
        y: 0,
        w: 1440,
        h: 2560,
    };
    let work = Rect {
        x: -1440,
        y: 0,
        w: 1440,
        h: 2512,
    };
    let m1 = MonitorSnap {
        index: 1,
        name: "MON2".into(),
        bounds,
        work,
        taskbar_rects: taskbar_rects_for_monitor(bounds, work),
    };
    let (fw, fh) = (720u32, 1280u32);
    let native = (1440u32, 2560u32);
    let origin = (-1440, 0);
    // A half-size portrait frame that shows the desktop colour everywhere.
    let snap = scene(
        true,
        vec![m0.clone(), m1.clone()],
        vec![tile_on(7, &m0, m0.work), tile_on(8, &m1, work)],
    );
    let frame = frame_of(fw, fh, DESKTOP);
    let flags = evaluate_blank_tiles(
        &snap,
        1,
        origin,
        &frame,
        fw,
        fh,
        native.0,
        native.1,
        DESKTOP,
        &|_| true,
    );
    assert_eq!(
        flags.len(),
        1,
        "monitor 1 (origin {origin:?}) with two tiles in the scene: expected exactly the tile on monitor 1 to be flagged, got {flags:?}"
    );
    assert_eq!(
        flags[0].window_hwnd,
        Some(8),
        "monitor 1: expected hwnd 8 (the tile on monitor 1), got {:?}",
        flags[0]
    );
    assert_eq!(
        flags[0].monitor_index, 1,
        "monitor 1: expected monitor_index 1, got {:?}",
        flags[0]
    );
    // Left half of the portrait monitor (desktop x -1440..-720, frame x 0..360) shows a picture,
    // right half (desktop x -720..0, frame x 360..720) shows the desktop colour.
    let mut frame = frame_of(fw, fh, DESKTOP);
    for y in 0..fh {
        for x in 0..(fw / 2) {
            put(&mut frame, ((y * fw + x) * 4) as usize, PICTURE);
        }
    }
    let snap = scene(
        true,
        vec![m0.clone(), m1.clone()],
        vec![
            tile_on(
                11,
                &m1,
                Rect {
                    x: -1440,
                    y: 0,
                    w: 720,
                    h: 2512,
                },
            ),
            tile_on(
                12,
                &m1,
                Rect {
                    x: -720,
                    y: 0,
                    w: 720,
                    h: 2512,
                },
            ),
        ],
    );
    let flags = evaluate_blank_tiles(
        &snap,
        1,
        origin,
        &frame,
        fw,
        fh,
        native.0,
        native.1,
        DESKTOP,
        &|_| true,
    );
    assert_eq!(
        flags.len(),
        1,
        "portrait monitor with a picture on its left half and the desktop colour on its right half: expected only the right tile (hwnd 12) to be flagged, got {flags:?}"
    );
    assert_eq!(
        flags[0].window_hwnd,
        Some(12),
        "portrait monitor: expected hwnd 12 on the desktop-coloured right half, got {:?}",
        flags[0]
    );
}

/// Half-size capture (1920x1200 native, 960x600 frame): a side-by-side pair is judged on the
/// right half of the frame, and a tile whose expected rect reaches under the taskbar is judged
/// only on the part inside the work area.
#[test]
fn blank_tile_maps_through_a_half_size_frame_and_clips_to_the_work_area() {
    let m = mon0();
    let left = Rect {
        x: 0,
        y: 0,
        w: 957,
        h: 1140,
    };
    let right = Rect {
        x: 963,
        y: 0,
        w: 957,
        h: 1140,
    };
    let snap = scene(
        true,
        vec![m.clone()],
        vec![tile_on(7, &m, left), tile_on(8, &m, right)],
    );
    // Frame columns 0..480 (desktop x 0..960) show the desktop colour, columns 481..960 a picture.
    let mut frame = solid_frame(DESKTOP);
    for y in 0..FH {
        for x in 481..FW {
            put(&mut frame, ((y * FW + x) * 4) as usize, PICTURE);
        }
    }
    let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert_eq!(
        flags.len(),
        1,
        "half-size frame desktop colour on the left, picture on the right: expected only the left tile (hwnd 7) flagged, got {flags:?}"
    );
    assert_eq!(
        flags[0].window_hwnd,
        Some(7),
        "half-size frame: expected hwnd 7 (desktop-coloured left tile), got {:?}",
        flags[0]
    );
    // A tile reaching under the taskbar (expected y 0..1300, work 0..1140) is judged on the
    // visible 1920x1140 only: the taskbar strip showing the desktop colour is not a blank tile.
    let tall = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1300,
    };
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, tall)]);
    let mut frame = solid_frame(PICTURE);
    // Native y 1140..1200 is frame rows 570..600.
    for y in 570..FH {
        for x in 0..FW {
            put(&mut frame, ((y * FW + x) * 4) as usize, DESKTOP);
        }
    }
    let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert!(
        flags.is_empty(),
        "tile expected {tall:?} with the desktop colour only under the taskbar: the visible part is a picture, expected no flag, got {flags:?}"
    );
    let frame = solid_frame(DESKTOP);
    let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert_eq!(
        flags.len(),
        1,
        "tile expected {tall:?} with the desktop colour over the whole work area: expected 1 flag, got {flags:?}"
    );
}

/// The desktop colour matches per channel within 4 and not at 5.
#[test]
fn blank_tile_desktop_colour_matches_within_4_and_not_at_5() {
    let m = mon0();
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, m.work)]);
    for (label, fill, flagged) in [
        ("exact RGB(0,0,90)", [0u8, 0, 90], true),
        ("RGB(4,4,94) all channels off by 4", [4, 4, 94], true),
        ("RGB(0,0,94) blue off by 4", [0, 0, 94], true),
        ("RGB(0,4,90) green off by 4", [0, 4, 90], true),
        ("RGB(5,5,95) all channels off by 5", [5, 5, 95], false),
        ("RGB(0,0,95) blue off by 5", [0, 0, 95], false),
        ("RGB(5,0,90) red off by 5", [5, 0, 90], false),
    ] {
        let frame = solid_frame(fill);
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "frame filled {label} on an all-desktop tile: expected flagged={flagged}, got {flags:?}"
        );
    }
}

/// A scene that was not settled, a monitor the scene does not list, a frame shorter than its
/// declared size and a window that is not shown are all skipped.
#[test]
fn blank_tile_scene_gates_skip_unsettled_other_monitor_and_short_frame() {
    let m = mon0();
    let frame = solid_frame(DESKTOP);
    let tile = tile_on(7, &m, m.work);
    let unsettled = scene(false, vec![m.clone()], vec![tile.clone()]);
    let flags = blank_flags(&unsettled, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert!(
        flags.is_empty(),
        "unsettled scene (settled = false) with an all-desktop tile: expected no flag, got {flags:?}"
    );
    let settled = scene(true, vec![m.clone()], vec![tile]);
    let flags = blank_flags(&settled, 5, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert!(
        flags.is_empty(),
        "monitor index 5 is not in the scene (only monitor 0): expected no flag, got {flags:?}"
    );
    let short = vec![0u8; (FW * FH * 4 - 4) as usize];
    let flags = blank_flags(&settled, 0, (0, 0), &short, (FW, FH), (NW, NH), true);
    assert!(
        flags.is_empty(),
        "frame buffer 4 bytes shorter than 960x600x4: expected no flag, got {flags:?}"
    );
    let flags = blank_flags(&settled, 0, (0, 0), &frame, (FW, FH), (NW, NH), false);
    assert!(
        flags.is_empty(),
        "window shown = false with an all-desktop tile: expected no flag, got {flags:?}"
    );
    let flags = blank_flags(&settled, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert_eq!(
        flags.len(),
        1,
        "control: settled scene, monitor 0, full frame, window shown: expected 1 flag, got {flags:?}"
    );
}

/// Parked, hidden, fullscreen, minimised, cloaked, dead and off-desktop tiles are not judged.
#[test]
fn blank_tile_skips_parked_hidden_cloaked_minimised_dead_offscreen_or_fullscreen_tiles() {
    let m = mon0();
    let frame = solid_frame(DESKTOP);
    type Mutation = fn(&mut TileSnap);
    let cases: [(&str, Mutation); 7] = [
        ("parked", |t| t.parked = true),
        ("hidden", |t| t.hidden = true),
        ("fullscreen", |t| t.fullscreen = true),
        ("minimised", |t| t.is_minimized = true),
        ("cloaked", |t| t.is_cloaked = true),
        ("dead", |t| t.is_alive = false),
        ("on another virtual desktop", |t| {
            t.is_on_current_desktop = false
        }),
    ];
    for (label, mutate) in cases {
        let mut t = tile_on(7, &m, m.work);
        mutate(&mut t);
        let snap = scene(true, vec![m.clone()], vec![t]);
        let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
        assert!(
            flags.is_empty(),
            "tile {label} on an all-desktop frame: expected it to be skipped (no flag), got {flags:?}"
        );
    }
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, m.work)]);
    let flags = blank_flags(&snap, 0, (0, 0), &frame, (FW, FH), (NW, NH), true);
    assert_eq!(
        flags.len(),
        1,
        "control: a live shown tile on an all-desktop frame: expected 1 flag, got {flags:?}"
    );
}

/// `pixel_black_flash` needs both a level of at least 200 permille black and a jump of at least
/// 150 permille over the previous frame (300 ms or younger): 199 permille does not flag, 200
/// does; from 300 permille, 449 permille (jump 149) does not flag and 450 (jump 150) does.
#[test]
fn black_flash_needs_200_permille_level_and_a_150_permille_jump() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let pts = black_flash_points(work);
    assert_eq!(
        pts.len(),
        1440,
        "the black-flash grid is 48 x 30 samples, got {}",
        pts.len()
    );
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let with_black = |n: usize| black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, n);
    for (black, permille, flagged) in [(287usize, 199u32, false), (288, 200, true)] {
        let mut watch = BlackFlashWatch::default();
        assert!(
            flash_eval(
                &mut watch,
                &snap,
                0,
                (0, 0),
                &grey,
                (FW, FH),
                (NW, NH),
                t0,
                0
            )
            .is_empty(),
            "level case {permille} permille: the first grey frame (0 permille) must not flag"
        );
        let flags = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &with_black(black),
            (FW, FH),
            (NW, NH),
            t0,
            33,
        );
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "level case: {permille} permille black ({black} of 1440 samples) after a grey frame, expected flagged={flagged}, got {flags:?}"
        );
        if flagged {
            assert_eq!(
                flags[0].rule_code, "pixel_black_flash",
                "level case 200 permille: expected rule_code pixel_black_flash, got {:?}",
                flags[0]
            );
            assert_eq!(
                flags[0].severity, "warning",
                "level case 200 permille: expected severity warning, got {:?}",
                flags[0]
            );
        }
    }
    for (black, permille, jump, flagged) in
        [(647usize, 449u32, 149u32, false), (648, 450, 150, true)]
    {
        let mut watch = BlackFlashWatch::default();
        let first = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &with_black(432),
            (FW, FH),
            (NW, NH),
            t0,
            0,
        );
        assert!(
            first.is_empty(),
            "jump case {jump} permille: the first frame (300 permille, no previous frame) is not a flash, got {first:?}"
        );
        let flags = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &with_black(black),
            (FW, FH),
            (NW, NH),
            t0,
            33,
        );
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "jump case: 300 -> {permille} permille (jump {jump} permille, {black} black samples) 33 ms later, expected flagged={flagged}, got {flags:?}"
        );
    }
}

/// A previous frame older than 300 ms is not compared: 300 ms old still flags a jump, 301 ms old
/// does not.
#[test]
fn black_flash_ignores_a_previous_frame_older_than_300_ms() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    // 864 of 1440 samples are 600 permille.
    let black = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 864);
    for (delta_ms, flagged) in [(300u64, true), (301, false)] {
        let mut watch = BlackFlashWatch::default();
        let first = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            0,
        );
        assert!(
            first.is_empty(),
            "delta {delta_ms} ms: the first grey frame (0 permille) must not flag, got {first:?}"
        );
        let flags = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &black,
            (FW, FH),
            (NW, NH),
            t0,
            delta_ms,
        );
        assert_eq!(
            flags.len(),
            usize::from(flagged),
            "jump 0 -> 600 permille {delta_ms} ms after the previous frame: expected flagged={flagged}, got {flags:?}"
        );
    }
    // A monitor the scene does not list and a frame shorter than its declared size never flag.
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval(
            &mut watch,
            &snap,
            9,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            0
        )
        .is_empty(),
        "monitor index 9 is not in the scene: expected no flag on the first frame"
    );
    let short = vec![0u8; (FW * FH * 4 - 4) as usize];
    assert!(
        flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &short,
            (FW, FH),
            (NW, NH),
            t0,
            33
        )
        .is_empty(),
        "frame buffer 4 bytes shorter than 960x600x4: expected no flag, got a flag"
    );
}

/// A full-screen tile on the monitor suppresses the black-flash rule and clears the monitor's
/// remembered previous frame: a black frame while fullscreen records nothing, so the next black
/// frame right after is treated as a first frame and not flagged; the watch then keeps working.
#[test]
fn black_flash_skips_a_fullscreen_monitor_and_resets_its_state() {
    let m = mon0();
    let work = m.work;
    let normal = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let mut fs_snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    fs_snap.tiles[0].fullscreen = true;
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let half_black = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 720);
    let mut watch = BlackFlashWatch::default();
    let ev = |w: &mut BlackFlashWatch, s: &SceneSnapshot, f: &[u8], ms: u64| {
        flash_eval(w, s, 0, (0, 0), f, (FW, FH), (NW, NH), t0, ms)
    };
    assert!(
        ev(&mut watch, &normal, &grey, 0).is_empty(),
        "t = 0 ms: grey frame, expected no flag"
    );
    let flags = ev(&mut watch, &fs_snap, &half_black, 33);
    assert!(
        flags.is_empty(),
        "t = 33 ms: 50 % black on a monitor with a full-screen tile, expected no flag, got {flags:?}"
    );
    let flags = ev(&mut watch, &normal, &half_black, 66);
    assert!(
        flags.is_empty(),
        "t = 66 ms: the same black frame on the normal scene right after the full-screen frame; the full-screen frame must have reset the remembered state, expected no flag, got {flags:?}"
    );
    assert!(
        ev(&mut watch, &normal, &grey, 99).is_empty(),
        "t = 99 ms: grey frame, expected no flag"
    );
    let flags = ev(&mut watch, &normal, &half_black, 132);
    assert_eq!(
        flags.len(),
        1,
        "t = 132 ms: 0 -> 500 permille after the reset, expected 1 flag (the watch must still work), got {flags:?}"
    );
}

/// A slow ramp from 0 to 60 % black over 10 frames (every step under 150 permille) is not a
/// flash even when it passes 200 permille; the same 60 % black in one frame is flagged.
#[test]
fn black_flash_slow_ramp_to_60_percent_is_not_flagged_but_one_frame_is() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let t0 = Instant::now();
    let mut watch = BlackFlashWatch::default();
    // 86 samples per frame: 0, 59, 119, 179, 238, ... 597 permille, every jump 59 or 60 permille.
    for k in 0..=10usize {
        let frame = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 86 * k);
        let flags = flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &frame,
            (FW, FH),
            (NW, NH),
            t0,
            k as u64 * 33,
        );
        let permille = 86 * k * 1000 / 1440;
        assert!(
            flags.is_empty(),
            "ramp frame {k} at {permille} permille black ({}, {:.1} % of the work area): the step is at most 60 permille, expected no flag, got {flags:?}",
            86 * k,
            permille as f64 / 10.0
        );
    }
    let mut watch = BlackFlashWatch::default();
    let grey = solid_frame(PICTURE);
    assert!(
        flash_eval(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            0
        )
        .is_empty(),
        "one-frame case: the first grey frame must not flag"
    );
    let one_frame = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 864);
    let flags = flash_eval(
        &mut watch,
        &snap,
        0,
        (0, 0),
        &one_frame,
        (FW, FH),
        (NW, NH),
        t0,
        33,
    );
    assert_eq!(
        flags.len(),
        1,
        "one-frame case: 0 -> 600 permille (60 % black, 864 samples) in 33 ms, expected 1 flag, got {flags:?}"
    );
}

/// The two monitors keep their own previous black share: black on the left monitor does not
/// hide or trigger a flash on the primary and vice versa.
#[test]
fn black_flash_monitors_are_tracked_independently() {
    let m0 = mon0();
    let m1 = mon_left();
    let snap = scene(
        true,
        vec![m0.clone(), m1.clone()],
        vec![tile_on(7, &m0, m0.work), tile_on(8, &m1, m1.work)],
    );
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let black = |work: Rect, origin: (i32, i32)| {
        black_frame(work, origin, (NW, NH), (FW, FH), PICTURE, 720)
    };
    let mut watch = BlackFlashWatch::default();
    let ev =
        |watch: &mut BlackFlashWatch, mon_index: i64, origin: (i32, i32), frame: &[u8], ms: u64| {
            flash_eval(
                watch,
                &snap,
                mon_index,
                origin,
                frame,
                (FW, FH),
                (NW, NH),
                t0,
                ms,
            )
        };
    // t = 0: both monitors grey.
    assert!(
        ev(&mut watch, 0, (0, 0), &grey, 0).is_empty(),
        "t = 0 ms monitor 0: grey frame, expected no flag"
    );
    assert!(
        ev(&mut watch, 1, (-1920, 0), &grey, 0).is_empty(),
        "t = 0 ms monitor 1 (origin -1920): grey frame, expected no flag"
    );
    // t = 33: only monitor 0 turns 50 % black.
    let flags = ev(&mut watch, 0, (0, 0), &black(m0.work, (0, 0)), 33);
    assert_eq!(
        flags.len(),
        1,
        "t = 33 ms monitor 0: 0 -> 500 permille, expected 1 flag, got {flags:?}"
    );
    assert_eq!(
        flags[0].monitor_index, 0,
        "t = 33 ms: expected the flag on monitor 0, got {:?}",
        flags[0]
    );
    let flags = ev(&mut watch, 1, (-1920, 0), &grey, 33);
    assert!(
        flags.is_empty(),
        "t = 33 ms monitor 1: still grey, expected no flag, got {flags:?}"
    );
    // t = 66: monitor 1 turns 50 % black, its own previous frame was grey (0 permille).
    let flags = ev(&mut watch, 1, (-1920, 0), &black(m1.work, (-1920, 0)), 66);
    assert_eq!(
        flags.len(),
        1,
        "t = 66 ms monitor 1: 0 -> 500 permille, expected 1 flag, got {flags:?}"
    );
    assert_eq!(
        flags[0].monitor_index, 1,
        "t = 66 ms: expected the flag on monitor 1, got {:?}",
        flags[0]
    );
    // t = 99: monitor 0 stays 50 % black, no new jump.
    let flags = ev(&mut watch, 0, (0, 0), &black(m0.work, (0, 0)), 99);
    assert!(
        flags.is_empty(),
        "t = 99 ms monitor 0: still 500 permille, expected no flag, got {flags:?}"
    );
}

/// A black flash that lasts two frames is flagged once, on the rising frame; it flags again
/// only after a non-black frame and a new rise.
#[test]
fn black_flash_that_lasts_two_frames_is_flagged_once_on_the_rising_frame() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let black = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 864);
    let mut watch = BlackFlashWatch::default();
    let ev = |watch: &mut BlackFlashWatch, frame: &[u8], ms: u64| {
        flash_eval(watch, &snap, 0, (0, 0), frame, (FW, FH), (NW, NH), t0, ms)
    };
    for (ms, frame, expected, label) in [
        (0u64, &grey, 0usize, "first grey frame"),
        (33, &black, 1, "rising frame (0 -> 600 permille)"),
        (66, &black, 0, "second black frame (600 -> 600 permille)"),
        (99, &grey, 0, "grey frame (600 -> 0 permille)"),
        (132, &black, 1, "second rise (0 -> 600 permille)"),
    ] {
        let flags = ev(&mut watch, frame, ms);
        assert_eq!(
            flags.len(),
            expected,
            "t = {ms} ms, {label}: expected {expected} flag(s), got {flags:?}"
        );
    }
}

/// Incident 229 (N-082): a dark app page painted itself while Chrome alone sat in its tile
/// and the overlay drew no new render frame. The same jump after an overlay frame is drawn is
/// still a black-flash candidate.
#[test]
fn black_flash_without_an_overlay_frame_is_not_flagged() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    // 83.2 % of the 48 x 30 grid, the owner's dark Edge 404 page share.
    let dark = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 1198);
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval_at(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            0,
            9
        )
        .is_empty(),
        "the first grey frame must not flag"
    );
    let flags = flash_eval_at(
        &mut watch,
        &snap,
        0,
        (0, 0),
        &dark,
        (FW, FH),
        (NW, NH),
        t0,
        33,
        9,
    );
    assert!(
        flags.is_empty(),
        "no overlay render frame between the grey and dark captures: expected no flag, got {flags:?}"
    );
    // Control: the next jump after an overlay frame is drawn still flags.
    assert!(
        flash_eval_at(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            66,
            10
        )
        .is_empty(),
        "a grey frame after the dark page must not flag"
    );
    let flags = flash_eval_at(
        &mut watch,
        &snap,
        0,
        (0, 0),
        &dark,
        (FW, FH),
        (NW, NH),
        t0,
        99,
        11,
    );
    assert_eq!(
        flags.len(),
        1,
        "an overlay render frame drew between captures: expected 1 flag, got {flags:?}"
    );
}

/// N-082: a dark app page that grows or repaints inside its own dark tile during a close
/// sequence is app content, not an overlay black block, even while the overlay draws frames.
/// 70 % -> 92 % black is a 220 permille jump that the old whole-work-area rule flagged.
#[test]
fn dark_content_repainting_during_close_is_not_flagged() {
    let m = mon0();
    let work = m.work;
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let t0 = Instant::now();
    let dark_before = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 1008); // 700 permille
    let dark_close = black_frame(work, (0, 0), (NW, NH), (FW, FH), PICTURE, 1325); // 920 permille
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval_at(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &dark_before,
            (FW, FH),
            (NW, NH),
            t0,
            0,
            20
        )
        .is_empty(),
        "the first dark frame must not flag"
    );
    let flags = flash_eval_at(
        &mut watch,
        &snap,
        0,
        (0, 0),
        &dark_close,
        (FW, FH),
        (NW, NH),
        t0,
        33,
        21,
    );
    assert!(
        flags.is_empty(),
        "dark app tile grew 70 % -> 92 % black during close: expected no flag, got {flags:?}"
    );
}

/// The same dark tile moving or resizing (same window hwnd) keeps its black pixels attributed
/// to dark app content, while a new black block on its bright neighbour still flags.
#[test]
fn dark_content_motion_is_excluded_but_a_bright_neighbour_block_flags() {
    let m = mon0();
    let work = m.work;
    let t0 = Instant::now();
    let left_third = Rect {
        x: 0,
        y: 0,
        w: 640,
        h: work.h,
    };
    let right_half = Rect {
        x: 960,
        y: 0,
        w: 960,
        h: work.h,
    };
    let mut before = scene(true, vec![m.clone()], vec![tile_on(7, &m, left_third)]);
    before.tiles.push(tile_on(8, &m, right_half));
    let mut after = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    after.tiles.push(tile_on(8, &m, right_half));
    let mut frame_before = solid_frame(PICTURE);
    let left_pts = black_points_in_rect(work, left_third);
    assert_eq!(
        paint_points(
            &mut frame_before,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &left_pts,
            [0, 0, 0]
        ),
        left_pts.len(),
        "all dark left-third grid points must map inside the frame"
    );
    let mut frame_after = solid_frame(PICTURE);
    let all_pts = black_flash_points(work);
    assert_eq!(
        paint_points(
            &mut frame_after,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &all_pts,
            [0, 0, 0]
        ),
        all_pts.len(),
        "all grid points must map inside the frame"
    );
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval_at(
            &mut watch,
            &before,
            0,
            (0, 0),
            &frame_before,
            (FW, FH),
            (NW, NH),
            t0,
            0,
            30
        )
        .is_empty(),
        "the first frame must not flag"
    );
    // Tile 7 (dark before, dark now) expanded to the full work area: all newly black samples are
    // inside the same hwnd's dark tile and must be excluded.
    let flags = flash_eval_at(
        &mut watch,
        &after,
        0,
        (0, 0),
        &frame_after,
        (FW, FH),
        (NW, NH),
        t0,
        33,
        31,
    );
    assert!(
        flags.is_empty(),
        "a dark tile expanding to fill the work area: expected no flag, got {flags:?}"
    );
    // Now the dark tile 7 stays fixed and a new black block covers bright tile 8's right half.
    let mut frame_neighbour = solid_frame(PICTURE);
    let right_pts = black_points_in_rect(work, right_half);
    assert_eq!(
        paint_points(
            &mut frame_neighbour,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &right_pts,
            [0, 0, 0]
        ),
        right_pts.len()
    );
    // Left dark area unchanged, right bright tile suddenly black (500 permille jump).
    paint_points(
        &mut frame_neighbour,
        (FW, FH),
        (0, 0),
        (NW, NH),
        &left_pts,
        [0, 0, 0],
    );
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval_at(
            &mut watch,
            &before,
            0,
            (0, 0),
            &frame_before,
            (FW, FH),
            (NW, NH),
            t0,
            0,
            40
        )
        .is_empty(),
        "the neighbour-control first frame must not flag"
    );
    let flags = flash_eval_at(
        &mut watch,
        &before,
        0,
        (0, 0),
        &frame_neighbour,
        (FW, FH),
        (NW, NH),
        t0,
        33,
        41,
    );
    assert_eq!(
        flags.len(),
        1,
        "a new black block on the bright right tile must still flag, got {flags:?}"
    );
}

/// Transparent overlay holes and unmanaged windows are not painted by the overlay, so black
/// that appears there is not an overlay black block.
#[test]
fn black_flash_inside_overlay_holes_or_unmanaged_windows_is_not_flagged() {
    let m = mon0();
    let work = m.work;
    let cutout = Rect {
        x: 960,
        y: 0,
        w: 960,
        h: work.h,
    };
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let mut black_half = solid_frame(PICTURE);
    let cut_pts = black_points_in_rect(work, cutout);
    assert!(
        paint_points(
            &mut black_half,
            (FW, FH),
            (0, 0),
            (NW, NH),
            &cut_pts,
            [0, 0, 0]
        ) > 0,
        "the cutout must contain grid samples"
    );
    for (label, carve_hole, carve_unmanaged) in
        [("hole", true, false), ("unmanaged window", false, true)]
    {
        let mut snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
        if carve_hole {
            snap.holes.push(cutout);
        }
        if carve_unmanaged {
            snap.unmanaged_above.push(UnmanagedSnap {
                hwnd: 99,
                rect: cutout,
                process_name: Some("flyout.exe".into()),
            });
        }
        let mut watch = BlackFlashWatch::default();
        assert!(
            flash_eval_at(
                &mut watch,
                &snap,
                0,
                (0, 0),
                &grey,
                (FW, FH),
                (NW, NH),
                t0,
                0,
                50
            )
            .is_empty(),
            "{label}: the first grey frame must not flag"
        );
        let flags = flash_eval_at(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &black_half,
            (FW, FH),
            (NW, NH),
            t0,
            33,
            51,
        );
        assert!(
            flags.is_empty(),
            "{label}: black inside overlay cutout geometry is not an overlay black block, got {flags:?}"
        );
    }
    // Control: the same black block over a normal painted area still flags.
    let snap = scene(true, vec![m.clone()], vec![tile_on(7, &m, work)]);
    let mut watch = BlackFlashWatch::default();
    assert!(
        flash_eval_at(
            &mut watch,
            &snap,
            0,
            (0, 0),
            &grey,
            (FW, FH),
            (NW, NH),
            t0,
            0,
            60
        )
        .is_empty(),
        "control: the first grey frame must not flag"
    );
    let flags = flash_eval_at(
        &mut watch,
        &snap,
        0,
        (0, 0),
        &black_half,
        (FW, FH),
        (NW, NH),
        t0,
        33,
        61,
    );
    assert_eq!(
        flags.len(),
        1,
        "control: a black block over a normal painted area must flag, got {flags:?}"
    );
}

/// The remembered previous frame is bound to its geometry (work area, desktop origin, capture size,
/// native size). A black frame after a grey frame of another geometry is judged as a first frame,
/// and the monitor keeps working from the new geometry on.
#[test]
fn black_flash_discards_a_previous_frame_from_another_geometry() {
    let t0 = Instant::now();
    let grey = solid_frame(PICTURE);
    let m0 = mon0();
    let moved_bounds = Rect {
        x: -1920,
        y: 0,
        w: 1920,
        h: 1200,
    };
    let moved_work = Rect {
        x: -1920,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let moved = MonitorSnap {
        index: 0,
        name: "mon0".into(),
        bounds: moved_bounds,
        work: moved_work,
        taskbar_rects: taskbar_rects_for_monitor(moved_bounds, moved_work),
    };
    let taller = MonitorSnap {
        index: 0,
        name: "mon0".into(),
        bounds: Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        },
        work: Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        },
        taskbar_rects: Vec::new(),
    };
    // Each case: the first grey frame uses mon0's geometry; the black frame uses the other one.
    let cases: Vec<(
        &str,
        SceneSnapshot,
        (i32, i32),
        (u32, u32),
        (u32, u32),
        Vec<u8>,
    )> = vec![
        (
            "capture size changed",
            scene(true, vec![m0.clone()], vec![tile_on(7, &m0, m0.work)]),
            (0, 0),
            (480, 300),
            (NW, NH),
            black_frame(m0.work, (0, 0), (NW, NH), (480, 300), PICTURE, 720),
        ),
        (
            "work area changed",
            scene(
                true,
                vec![taller.clone()],
                vec![tile_on(7, &taller, taller.work)],
            ),
            (0, 0),
            (FW, FH),
            (NW, NH),
            black_frame(taller.work, (0, 0), (NW, NH), (FW, FH), PICTURE, 720),
        ),
        (
            "desktop origin changed",
            scene(
                true,
                vec![moved.clone()],
                vec![tile_on(7, &moved, moved.work)],
            ),
            (-1920, 0),
            (FW, FH),
            (NW, NH),
            black_frame(moved.work, (-1920, 0), (NW, NH), (FW, FH), PICTURE, 720),
        ),
    ];
    let base = scene(true, vec![m0.clone()], vec![tile_on(7, &m0, m0.work)]);
    let base_black = black_frame(m0.work, (0, 0), (NW, NH), (FW, FH), PICTURE, 720);
    for (label, snap, origin, frame_size, native, black) in cases {
        // Control: 0 -> 500 permille on one unchanged geometry is flagged.
        let mut control = BlackFlashWatch::default();
        assert!(
            flash_eval(
                &mut control,
                &base,
                0,
                (0, 0),
                &grey,
                (FW, FH),
                (NW, NH),
                t0,
                0
            )
            .is_empty()
        );
        let flags = flash_eval(
            &mut control,
            &base,
            0,
            (0, 0),
            &base_black,
            (FW, FH),
            (NW, NH),
            t0,
            33,
        );
        assert_eq!(
            flags.len(),
            1,
            "{label}: control on unchanged geometry must flag, got {flags:?}"
        );
        // The changed geometry is not compared with the old frame.
        let mut watch = BlackFlashWatch::default();
        assert!(
            flash_eval(
                &mut watch,
                &base,
                0,
                (0, 0),
                &grey,
                (FW, FH),
                (NW, NH),
                t0,
                0
            )
            .is_empty()
        );
        let flags = flash_eval(
            &mut watch, &snap, 0, origin, &black, frame_size, native, t0, 33,
        );
        assert!(
            flags.is_empty(),
            "{label}: a previous frame of the old geometry must not be compared, got {flags:?}"
        );
        // The watch now remembers the new geometry and flags the next jump there.
        let grey_new = frame_of(frame_size.0, frame_size.1, PICTURE);
        assert!(
            flash_eval(
                &mut watch, &snap, 0, origin, &grey_new, frame_size, native, t0, 66
            )
            .is_empty(),
            "{label}: grey frame at the new geometry"
        );
        let flags = flash_eval(
            &mut watch, &snap, 0, origin, &black, frame_size, native, t0, 99,
        );
        assert_eq!(
            flags.len(),
            1,
            "{label}: a jump at the new geometry is still flagged, got {flags:?}"
        );
    }
}
