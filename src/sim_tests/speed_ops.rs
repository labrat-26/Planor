//! Speed, event-order and animation-timing scenarios for the simulated engine.
//!
//! Speed of input is the ORDER and TIMING of events, not wall-clock time: the fake renderer applies a scene at
//! once. `Slow` settles (draws and checks the scene) after every micro-step, `Normal` after each user action,
//! `Fast` sends every event of the operation back to back and settles once at the end. `Interrupted` means the
//! next event arrives while the previous scene is still animating (`engine.anim_until` in the future) or before
//! it was settled. Slow and fast versions of the same operation must reach the SAME column order and tile rects.
use super::*;

// ---- helpers ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Speed {
    /// Settle after every micro-step (OS state change and event).
    Slow,
    /// Settle after each user action.
    Normal,
    /// Send all events back to back and settle once at the end.
    Fast,
}
const SPEEDS: [Speed; 3] = [Speed::Slow, Speed::Normal, Speed::Fast];

fn speed_name(s: Speed) -> &'static str {
    match s {
        Speed::Slow => "slow",
        Speed::Normal => "normal",
        Speed::Fast => "fast",
    }
}

/// The two rigs of this module: the landscape-only primary monitor, and the three-monitor rig with a portrait
/// monitor on the left. `MON0` is the landscape monitor on both rigs, `MON2` the portrait one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rig {
    LandscapeOnly,
    ThreeMonitor,
}

fn rig_monitors(rig: Rig) -> Vec<(String, Rect, Rect)> {
    match rig {
        Rig::LandscapeOnly => primary_only_rig(),
        Rig::ThreeMonitor => three_monitor_rig(),
    }
}

/// The window ids of `n` windows on monitor `mon` (101.. on MON0, 201.. on MON1, 301.. on MON2).
fn mon_ids(mon: &str, n: usize) -> Vec<isize> {
    let base: isize = match mon {
        "MON1" => 200,
        "MON2" => 300,
        _ => 100,
    };
    (1..=n as isize).map(|i| base + i).collect()
}

/// Where an existing window `i` of `mon` sat before Planor tiled it.
fn original_rect(mon: &str, i: usize) -> Rect {
    match mon {
        "MON1" => Rect {
            x: 2020 + 100 * i as i32,
            y: 80,
            w: 600,
            h: 400,
        },
        "MON2" => Rect {
            x: -1300,
            y: 80 + 120 * i as i32,
            w: 900,
            h: 400,
        },
        _ => Rect {
            x: 60 + 100 * i as i32,
            y: 80,
            w: 600,
            h: 400,
        },
    }
}

/// A point of monitor `mon` for a brand new window to appear at.
fn open_rect(mon: &str, i: i32) -> Rect {
    match mon {
        "MON1" => Rect {
            x: 2020 + 40 * i,
            y: 120 + 60 * i,
            w: 700,
            h: 500,
        },
        "MON2" => Rect {
            x: -1250 + 30 * i,
            y: 140 + 70 * i,
            w: 700,
            h: 500,
        },
        _ => Rect {
            x: 120 + 40 * i,
            y: 120 + 60 * i,
            w: 700,
            h: 500,
        },
    }
}

/// A harness with `n` already tiled windows on `mon`, the first of them in the foreground, and the cursor on that
/// monitor (so a window that Windows shows spawns there).
fn harness_on(rig: Rig, mon: &str, n: usize, cfg: toml::Value) -> SimHarness {
    let mon_owned = mon.to_string();
    let ids = mon_ids(mon, n);
    let cursor = match mon {
        "MON1" => (2600, 600),
        "MON2" => (-720, 600),
        _ => (400, 300),
    };
    SimHarness::with_setup(rig_monitors(rig), cfg, move |sim| {
        for (i, &id) in ids.iter().enumerate() {
            sim.add_window(SimWindow::new(id, original_rect(&mon_owned, i)));
        }
        sim.foreground = ids[0];
        sim.cursor = cursor;
    })
}

/// The monitor cases every speed comparison loops over: the landscape-only rig, the landscape monitor of the
/// three-monitor rig, and its portrait monitor.
fn mon_cases() -> Vec<(Rig, &'static str)> {
    vec![
        (Rig::LandscapeOnly, "MON0"),
        (Rig::ThreeMonitor, "MON0"),
        (Rig::ThreeMonitor, "MON2"),
    ]
}

fn key_of(h: &SimHarness, mon: &str) -> (u128, String) {
    (
        h.engine.desktop.expect("the simulated desktop is known"),
        mon.to_string(),
    )
}

fn stack_peek_px(h: &SimHarness) -> i32 {
    h.engine.cfg["layout"]["stack_peek_px"]
        .as_integer()
        .unwrap_or(96) as i32
}

fn work_of(h: &SimHarness, mon: &str) -> Rect {
    h.engine.strips[&key_of(h, mon)].area
}

/// The length of a rect along the strip of a monitor: width on a landscape monitor, height on a portrait one.
/// (`Rect::length` picks the axis from the rect's own aspect, which is the wrong axis for a tile rect on a
/// portrait monitor.)
fn along(r: Rect, horizontal: bool) -> i32 {
    if horizontal { r.w } else { r.h }
}

/// The order of the columns (the window of every column) of `mon`'s strip.
fn order_of(h: &SimHarness, mon: &str) -> Vec<isize> {
    h.engine
        .strips
        .get(&key_of(h, mon))
        .map(|s| s.columns.iter().flat_map(|c| c.members.clone()).collect())
        .unwrap_or_default()
}

/// The tile rects of `mon`'s strip in column order, as the strip lays them out (logical rects: a column scrolled
/// off the monitor still has its rect).
fn layout_of(h: &SimHarness, mon: &str) -> Vec<(isize, Rect)> {
    let peek = stack_peek_px(h);
    h.engine
        .strips
        .get(&key_of(h, mon))
        .map(|s| s.rects(peek))
        .unwrap_or_default()
}

/// The column order and the tile rects of `mon`'s strip: the layout two runs of the same operations must share.
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    order: Vec<isize>,
    rects: Vec<(isize, Rect)>,
}

fn layout(h: &SimHarness, mon: &str) -> Layout {
    Layout {
        order: order_of(h, mon),
        rects: layout_of(h, mon),
    }
}

fn assert_same_layout(case: &str, slow: &Layout, other: &Layout, what: &str) {
    assert_eq!(
        other.order, slow.order,
        "{case}: expected {what} to reach the same column order as the slow run, observed {:?}, expected {:?}",
        other.order, slow.order
    );
    assert_eq!(
        other.rects, slow.rects,
        "{case}: expected {what} to reach the same tile rects as the slow run, observed {:?}, expected {:?}",
        other.rects, slow.rects
    );
}

/// The x the fake renderer parks an off-screen tile at (the engine's park column).
fn park_x_of(h: &SimHarness) -> i32 {
    h.engine
        .displays
        .iter()
        .map(|m| m.2.x + m.2.w)
        .max()
        .unwrap_or(0)
        + 1024
}

/// Every live window is accounted for: in a strip, an orphan, pinned, or minimized (iconic in the simulated OS).
fn assert_all_accounted(h: &SimHarness, live: &[isize], case: &str) {
    let g = h.desktop.0.lock().unwrap();
    for &id in live {
        let in_strip = h.engine.strips.values().any(|s| s.locate(id).is_some());
        let iconic = g.windows.get(&id).is_some_and(|w| w.iconic);
        let ok =
            in_strip || h.engine.orphans.contains(&id) || h.engine.pinned.contains(&id) || iconic;
        assert!(
            ok,
            "{case}: expected live window {id} to be in a strip, an orphan, pinned or minimized, observed \
             in_strip={in_strip} orphan={} pinned={} iconic={iconic}",
            h.engine.orphans.contains(&id),
            h.engine.pinned.contains(&id)
        );
    }
}

/// No two tiles of a strip overlap.
fn assert_no_overlap(h: &SimHarness, case: &str) {
    let peek = stack_peek_px(h);
    for ((desk, mon), s) in &h.engine.strips {
        if Some(*desk) != h.engine.desktop {
            continue;
        }
        let rects = s.rects(peek);
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                if let Some(ov) = rects[i].1.intersect(rects[j].1) {
                    panic!(
                        "{case}: expected no two tiles to overlap on {mon}, observed {} {:?} and {} {:?} \
                         overlapping by {:?}",
                        rects[i].0, rects[i].1, rects[j].0, rects[j].1, ov
                    );
                }
            }
        }
    }
}

/// Every window the OS shows is either parked off-screen by the renderer or fully inside the work area of its
/// monitor (a fullscreen window: inside the monitor's bounds).
fn assert_os_rects_in_work_area(h: &SimHarness, case: &str) {
    let park = park_x_of(h);
    let peek = stack_peek_px(h);
    for ((desk, mon), s) in &h.engine.strips {
        if Some(*desk) != h.engine.desktop {
            continue;
        }
        for (id, _) in s.rects(peek) {
            if h.desktop.is_iconic(id) {
                continue;
            }
            let Some(r) = h.desktop.frame(id) else {
                continue;
            };
            if r.x >= park - 2 {
                continue;
            }
            let area = if s.fullscreen_id() == Some(id) {
                h.engine
                    .displays
                    .iter()
                    .find(|m| &m.0 == mon)
                    .map(|m| m.2)
                    .unwrap_or(s.area)
            } else {
                s.area
            };
            let inside = r.x >= area.x
                && r.y >= area.y
                && r.x + r.w <= area.x + area.w
                && r.y + r.h <= area.y + area.h;
            assert!(
                inside,
                "{case}: expected window {id} on {mon} to be fully inside {area:?}, observed {r:?}"
            );
        }
    }
}

/// The OS foreground is a window Planor manages.
fn assert_focus_managed(h: &SimHarness, case: &str) {
    let fg = h.desktop.foreground();
    let ok = fg != 0
        && (h.engine.owning(fg).is_some()
            || h.engine.pinned.contains(&fg)
            || h.engine.orphans.contains(&fg));
    assert!(
        ok,
        "{case}: expected the OS foreground to be a managed window, observed fg={fg} owning={:?} pinned={} orphan={}",
        h.engine.owning(fg),
        h.engine.pinned.contains(&fg),
        h.engine.orphans.contains(&fg)
    );
}

/// The usual health check of a finished operation, every part naming the case.
fn assert_healthy(h: &SimHarness, live: &[isize], case: &str) {
    assert_all_accounted(h, live, case);
    assert_no_overlap(h, case);
    assert_os_rects_in_work_area(h, case);
    assert_focus_managed(h, case);
}

/// Nothing is left running: no drag session, no queued animation request, no unsettled layout, no pending scroll
/// settle.
fn assert_engine_idle(h: &SimHarness, case: &str) {
    assert!(
        h.engine.drag.is_none(),
        "{case}: expected no drag session left, observed a drag of {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    assert!(
        !h.engine.anim.has_pending(),
        "{case}: expected no queued animation request, observed {:?}",
        h.engine.anim.pending()
    );
    assert!(
        !h.engine.dirty || h.engine.paused || h.engine.locked || h.engine.deadline.is_some(),
        "{case}: expected the engine to be settled, observed dirty=true"
    );
    assert!(
        h.engine.settle.is_none(),
        "{case}: expected no pending scroll settle, observed {:?}",
        h.engine.settle
    );
}

fn set_iconic(h: &mut SimHarness, id: isize, iconic: bool) {
    let mut g = h.desktop.0.lock().unwrap();
    let w = g
        .windows
        .get_mut(&id)
        .unwrap_or_else(|| panic!("simulated window {id} exists"));
    w.iconic = iconic;
}

fn set_zoomed(h: &mut SimHarness, id: isize) {
    let mut g = h.desktop.0.lock().unwrap();
    let w = g
        .windows
        .get_mut(&id)
        .unwrap_or_else(|| panic!("simulated window {id} exists"));
    w.zoomed = true;
}

/// After the OS part of a step of a `Slow` run the scene it caused is drawn and checked.
fn micro_done(h: &mut SimHarness, speed: Speed) {
    if speed == Speed::Slow {
        h.settle();
    }
}

/// After a whole user action is sent, `Slow` and `Normal` draw and check the scene it caused; `Fast` leaves it
/// unsettled for the next action.
fn step_done(h: &mut SimHarness, speed: Speed) {
    if speed != Speed::Fast {
        h.settle();
    }
}

/// A window appears (the app creates it, then Windows shows it).
fn op_open(h: &mut SimHarness, id: isize, at: Rect, speed: Speed) {
    h.desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(id, at));
    micro_done(h, speed);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    step_done(h, speed);
}

/// The user minimizes the window from its title bar.
fn op_minimize(h: &mut SimHarness, id: isize, speed: Speed) {
    set_iconic(h, id, true);
    micro_done(h, speed);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, id));
    step_done(h, speed);
}

/// The user restores the minimized window (taskbar button, Alt+Tab).
fn op_restore(h: &mut SimHarness, id: isize, speed: Speed) {
    set_iconic(h, id, false);
    micro_done(h, speed);
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, id));
    step_done(h, speed);
}

/// The window is destroyed: the app closes it and Windows reports it gone.
fn op_close(h: &mut SimHarness, id: isize, speed: Speed) {
    let removed = h.desktop.0.lock().unwrap().windows.remove(&id);
    assert!(removed.is_some(), "op_close: simulated window {id} exists");
    micro_done(h, speed);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
    step_done(h, speed);
}

/// The user clicks the maximize button of the window; Planor reads `IsZoomed` and the new frame.
fn op_maximize(h: &mut SimHarness, id: isize, speed: Speed) {
    set_zoomed(h, id);
    micro_done(h, speed);
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
    step_done(h, speed);
}

/// Mouse-drag `id` to the cursor point `to` and release. `Slow` settles before the press and after the move,
/// `Normal` after the move only, `Fast` sends press, move and release back to back.
fn drag_to(h: &mut SimHarness, id: isize, to: (i32, i32), speed: Speed) {
    let r = h.rect(id);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    if speed == Speed::Slow {
        h.settle_quiet();
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).unwrap();
        w.rect.x = to.0 - r.w / 2;
        w.rect.y = to.1 - 10;
        g.cursor = to;
    }
    h.engine.tick().unwrap();
    if speed != Speed::Fast {
        h.settle_quiet();
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

fn lerp(a: i32, b: i32, t: f64) -> i32 {
    (a as f64 + (b - a) as f64 * t).round() as i32
}

/// The same drag as `drag_to`, but the pointer and the carried window travel in `steps` small moves, each drawn
/// before the next one.
fn drag_to_in_steps(h: &mut SimHarness, id: isize, to: (i32, i32), steps: i32) {
    let r = h.rect(id);
    let from = (r.x + r.w / 2, r.y + 10);
    h.desktop.0.lock().unwrap().cursor = from;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let p = (lerp(from.0, to.0, t), lerp(from.1, to.1, t));
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&id).unwrap();
            w.rect.x = p.0 - r.w / 2;
            w.rect.y = p.1 - 10;
            g.cursor = p;
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

/// Mouse-resize `id` (an edge drag) so its frame becomes `new_rect` with the cursor at `cursor`, and release.
fn resize_to(h: &mut SimHarness, id: isize, new_rect: Rect, cursor: (i32, i32), speed: Speed) {
    let r = h.rect(id);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    if speed == Speed::Slow {
        h.settle_quiet();
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&id).unwrap().rect = new_rect;
        g.cursor = cursor;
    }
    h.engine.tick().unwrap();
    if speed != Speed::Fast {
        h.settle_quiet();
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

/// The same edge resize in `steps` small moves, each drawn before the next one.
fn resize_in_steps(h: &mut SimHarness, id: isize, new_rect: Rect, cursor: (i32, i32), steps: i32) {
    let r = h.rect(id);
    let start_cursor = (r.x + r.w / 2, r.y + r.h / 2);
    h.desktop.0.lock().unwrap().cursor = start_cursor;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let p = (
            lerp(start_cursor.0, cursor.0, t),
            lerp(start_cursor.1, cursor.1, t),
        );
        let step_rect = Rect {
            x: lerp(r.x, new_rect.x, t),
            y: lerp(r.y, new_rect.y, t),
            w: lerp(r.w, new_rect.w, t),
            h: lerp(r.h, new_rect.h, t),
        };
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&id).unwrap().rect = step_rect;
            g.cursor = p;
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

// ---- 1. slow, normal and fast variants of every operation ----

/// Minimize two focused windows in a row (102, then its right neighbour 103) on the landscape-only rig, on
/// MON0 of the three-monitor rig and on its portrait monitor. Every speed must leave the same strip order
/// (101, 104) and the same tile rects; both minimized windows are iconic and in no strip, focus lands on the
/// remaining neighbour, and nothing is lost.
#[test]
fn minimize_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 4);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("minimize {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 4, test_cfg());
            focus(&mut h, ids[1]);
            op_minimize(&mut h, ids[1], speed);
            op_minimize(&mut h, ids[2], speed);
            h.settle();
            let got = layout(&h, mon);
            assert_eq!(
                got.order,
                vec![ids[0], ids[3]],
                "{case}: expected the order [{}, {}] after minimizing {} and {}, observed {:?}",
                ids[0],
                ids[3],
                ids[1],
                ids[2],
                got.order
            );
            for gone in [ids[1], ids[2]] {
                assert!(
                    h.desktop.is_iconic(gone) && h.engine.owning(gone).is_none(),
                    "{case}: expected minimized window {gone} to be iconic and in no strip, observed iconic={} \
                     owning={:?}",
                    h.desktop.is_iconic(gone),
                    h.engine.owning(gone)
                );
            }
            assert_eq!(
                h.desktop.foreground(),
                ids[3],
                "{case}: expected focus on the next remaining window {} after minimizing {} and {}, observed {}",
                ids[3],
                ids[1],
                ids[2],
                h.desktop.foreground()
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Two new windows appear one after the other while the last existing window (102) is focused. Every speed must
/// end in creation order (101, 102, 103, 104) with the same tile rects, the newly opened window in view inside the
/// work area, and nothing lost.
#[test]
fn open_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 4);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("open {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 2, test_cfg());
            focus(&mut h, ids[1]);
            op_open(&mut h, ids[2], open_rect(mon, 0), speed);
            op_open(&mut h, ids[3], open_rect(mon, 1), speed);
            h.settle();
            let got = layout(&h, mon);
            assert_eq!(
                got.order, ids,
                "{case}: expected the columns in creation order {:?} with each new window right of the focused \
                 column, observed {:?}",
                ids, got.order
            );
            assert!(
                h.engine.strips[&key_of(&h, mon)].in_view(ids[3]),
                "{case}: expected the newest window {} to be fully in view after opening, observed rect {:?} in \
                 work area {:?}",
                ids[3],
                h.rect(ids[3]),
                work_of(&h, mon)
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Minimize the focused window (102) and restore it from the taskbar. A restored window is tiled again as a
/// normal column to the right of the focused neighbour (101, 103, 102). Every speed must reach that same order
/// and the same tile rects, with 102 back in a strip and nothing lost.
#[test]
fn restore_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("restore {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 3, test_cfg());
            focus(&mut h, ids[1]);
            op_minimize(&mut h, ids[1], speed);
            op_restore(&mut h, ids[1], speed);
            h.settle();
            let got = layout(&h, mon);
            assert_eq!(
                got.order,
                vec![ids[0], ids[2], ids[1]],
                "{case}: expected the restored window {} right of the focused neighbour {} (order [{}, {}, {}]), \
                 observed {:?}",
                ids[1],
                ids[2],
                ids[0],
                ids[2],
                ids[1],
                got.order
            );
            assert!(
                h.engine.owning(ids[1]) == Some(key_of(&h, mon)) && !h.desktop.is_iconic(ids[1]),
                "{case}: expected restored window {} to be tiled and not iconic, observed owning={:?} iconic={}",
                ids[1],
                h.engine.owning(ids[1]),
                h.desktop.is_iconic(ids[1])
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Close the focused window (102) and then the next one (103). Every speed must leave 101 and 104 in that order
/// with the same tile rects, focus on 104, and no tile for a closed window.
#[test]
fn close_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 4);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("close {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 4, test_cfg());
            focus(&mut h, ids[1]);
            op_close(&mut h, ids[1], speed);
            op_close(&mut h, ids[2], speed);
            h.settle();
            let got = layout(&h, mon);
            assert_eq!(
                got.order,
                vec![ids[0], ids[3]],
                "{case}: expected only [{}, {}] to remain in that order after closing {} and {}, observed {:?}",
                ids[0],
                ids[3],
                ids[1],
                ids[2],
                got.order
            );
            let live = vec![ids[0], ids[3]];
            assert_eq!(
                h.desktop.foreground(),
                ids[3],
                "{case}: expected focus on {} after closing the focused {} and {}, observed {}",
                ids[3],
                ids[1],
                ids[2],
                h.desktop.foreground()
            );
            assert_healthy(&h, &live, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Maximize the first tile (101) with its title-bar button, then unmaximize it. While maximized, 101's column
/// must fill the whole strip (its length equals the monitor work length); unmaximized, every speed must be back
/// at the starting layout (same order and same tile rects as before the maximize).
#[test]
fn maximize_toggle_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let mut slow_max: Option<Layout> = None;
        let mut slow_final: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!(
                "maximize toggle {mon} rig={rig:?} speed={}",
                speed_name(speed)
            );
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let initial = layout(&h, mon);
            let work = work_of(&h, mon);
            op_maximize(&mut h, ids[0], speed);
            // The strip's column length changes at once, so the maximized layout can be read before the scene is
            // drawn (in the fast run the scene is still unsettled here).
            let maxed = layout(&h, mon);
            let widened = maxed
                .rects
                .iter()
                .find(|(id, _)| *id == ids[0])
                .map(|(_, r)| along(*r, work.horizontal()))
                .unwrap_or(0);
            assert_eq!(
                widened,
                work.length(),
                "{case}: expected maximized window {} to fill the strip (work length {}), observed its tile length \
                 {} in {:?}",
                ids[0],
                work.length(),
                widened,
                maxed.rects
            );
            op_maximize(&mut h, ids[0], speed);
            h.settle();
            let got = layout(&h, mon);
            assert_eq!(
                got.order, initial.order,
                "{case}: expected unmaximize to restore the column order {:?}, observed {:?}",
                initial.order, got.order
            );
            assert_eq!(
                got.rects, initial.rects,
                "{case}: expected unmaximize to restore the tile rects {:?}, observed {:?}",
                initial.rects, got.rects
            );
            assert!(
                !h.engine.zoomed.contains(&ids[0]),
                "{case}: expected window {} to be unmaximized, observed zoomed={:?}",
                ids[0],
                h.engine.zoomed
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_max {
                None => slow_max = Some(maxed),
                Some(slow) => assert_same_layout(&case, slow, &maxed, speed_name(speed)),
            }
            match &slow_final {
                None => slow_final = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Drag the first tile (101) past three quarters of its neighbour (102) and drop it there. The drop reorders the
/// columns to (102, 101, 103) with focus on the dragged window; every speed must reach the same order and the
/// same tile rects.
#[test]
fn drag_reorder_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("drag reorder {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let rb = h.rect(ids[1]);
            let target = (rb.x + rb.w * 19 / 25, rb.y + rb.h * 19 / 25);
            drag_to(&mut h, ids[0], target, speed);
            let got = layout(&h, mon);
            assert_eq!(
                got.order,
                vec![ids[1], ids[0], ids[2]],
                "{case}: expected the dragged window {} after {} (order [{}, {}, {}]), observed {:?}",
                ids[0],
                ids[1],
                ids[1],
                ids[0],
                ids[2],
                got.order
            );
            assert_eq!(
                h.engine.strips[&key_of(&h, mon)].active(),
                Some(ids[0]),
                "{case}: expected the dragged window {} to hold the strip focus, observed {:?}",
                ids[0],
                h.engine.strips[&key_of(&h, mon)].active()
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

/// Drag the trailing edge of the first tile (101) 200 px longer along the strip axis. The first column grows by
/// 200 px with its leading edge fixed, the neighbour keeps its own length and is pushed (not resized), and every
/// speed reaches the same order and the same tile rects.
#[test]
fn resize_slow_normal_fast_reach_the_same_layout_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let mut slow_layout: Option<Layout> = None;
        for speed in SPEEDS {
            let case = format!("resize {mon} rig={rig:?} speed={}", speed_name(speed));
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let ra = h.rect(ids[0]);
            let rb = h.rect(ids[1]);
            let horizontal = work_of(&h, mon).horizontal();
            let (new_rect, cursor) = if horizontal {
                (
                    Rect {
                        w: ra.w + 200,
                        ..ra
                    },
                    (ra.x + ra.w + 200, ra.y + ra.h / 2),
                )
            } else {
                (
                    Rect {
                        h: ra.h + 200,
                        ..ra
                    },
                    (ra.x + ra.w / 2, ra.y + ra.h + 200),
                )
            };
            resize_to(&mut h, ids[0], new_rect, cursor, speed);
            let got = layout(&h, mon);
            assert_eq!(
                got.order, ids,
                "{case}: expected a trailing-edge resize to keep the order {:?}, observed {:?}",
                ids, got.order
            );
            let r101 = got
                .rects
                .iter()
                .find(|(id, _)| *id == ids[0])
                .map(|(_, r)| *r)
                .expect("the resized window is a tile");
            assert_eq!(
                along(r101, horizontal),
                along(ra, horizontal) + 200,
                "{case}: expected resized window {} to grow to length {} (was {}), observed {:?}",
                ids[0],
                along(ra, horizontal) + 200,
                along(ra, horizontal),
                r101
            );
            assert_eq!(
                (r101.x, r101.y),
                (ra.x, ra.y),
                "{case}: expected the leading edge of {} to stay at ({}, {}), observed {:?}",
                ids[0],
                ra.x,
                ra.y,
                r101
            );
            let r102 = got
                .rects
                .iter()
                .find(|(id, _)| *id == ids[1])
                .map(|(_, r)| *r)
                .expect("the neighbour is a tile");
            assert_eq!(
                along(r102, horizontal),
                along(rb, horizontal),
                "{case}: expected neighbour {} to be pushed, not resized (length {}), observed {:?}",
                ids[1],
                along(rb, horizontal),
                r102
            );
            assert_healthy(&h, &ids, &case);
            assert_engine_idle(&h, &case);
            match &slow_layout {
                None => slow_layout = Some(got),
                Some(slow) => assert_same_layout(&case, slow, &got, speed_name(speed)),
            }
            h.stop_clean();
        }
    }
}

// ---- 2. rapid back-to-back sequences ----

/// Six windows open back to back (no settle in between) on top of one tiled window. All seven must be tiled in
/// creation order, none lost, none overlapping, the newest one in view inside its work area, and focus on a
/// managed window.
#[test]
fn rapid_open_six_windows_back_to_back_on_both_rigs() {
    for (rig, mon) in mon_cases() {
        let case = format!("rapid open 6 {mon} rig={rig:?}");
        let mut h = harness_on(rig, mon, 1, test_cfg());
        let ids = mon_ids(mon, 7);
        for (i, &id) in ids.iter().enumerate().skip(1) {
            h.desktop
                .0
                .lock()
                .unwrap()
                .add_window(SimWindow::new(id, open_rect(mon, i as i32)));
            h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        }
        h.settle();
        let got = layout(&h, mon);
        assert_eq!(
            got.order, ids,
            "{case}: expected all seven windows in creation order {:?} after six opens back to back, observed {:?}",
            ids, got.order
        );
        assert!(
            h.engine.strips[&key_of(&h, mon)].in_view(ids[6]),
            "{case}: expected the newest window {} to be in view, observed rect {:?} in work area {:?}",
            ids[6],
            h.rect(ids[6]),
            work_of(&h, mon)
        );
        assert_healthy(&h, &ids, &case);
        assert_engine_idle(&h, &case);
        h.stop_clean();
    }
}

/// Three focused windows close back to back from a strip of six. The three survivors must stay in their order
/// with focus on the nearest remaining neighbour (103), no tile for a closed window, nothing lost.
#[test]
fn rapid_close_three_focused_windows_back_to_back() {
    let mon = "MON0";
    let case = "rapid close 3 MON0";
    let mut h = harness_on(Rig::ThreeMonitor, mon, 6, test_cfg());
    let ids = mon_ids(mon, 6);
    to_start(&mut h, mon);
    // Focus the last window so closing 106, 105, 104 in a row follows the focus handoff.
    focus(&mut h, ids[5]);
    h.settle();
    for gone in [ids[5], ids[4], ids[3]] {
        let removed = h.desktop.0.lock().unwrap().windows.remove(&gone);
        assert!(
            removed.is_some(),
            "{case}: window {gone} exists before it closes"
        );
        h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, gone));
        h.engine.tick().unwrap();
    }
    h.settle();
    let live = vec![ids[0], ids[1], ids[2]];
    let got = layout(&h, mon);
    assert_eq!(
        got.order, live,
        "{case}: expected the three survivors {} in their original order after closing {}, {}, {} back to back, \
         observed {:?}",
        "{ids:?}", ids[5], ids[4], ids[3], got.order
    );
    assert_eq!(
        h.desktop.foreground(),
        ids[2],
        "{case}: expected focus to follow the closes to the last remaining neighbour {}, observed {}",
        ids[2],
        h.desktop.foreground()
    );
    for gone in [ids[3], ids[4], ids[5]] {
        assert!(
            h.engine.owning(gone).is_none(),
            "{case}: expected closed window {gone} to be in no strip, observed owning={:?}",
            h.engine.owning(gone)
        );
    }
    assert_healthy(&h, &live, &case);
    assert_engine_idle(&h, &case);
    h.stop_clean();
}

/// Minimize and restore the same window (102) five times in a row before any settle. It must end tiled again in
/// the same place as when every cycle was settled first (order 101, 103, 102 and the same tile rects), with
/// nothing lost and the engine idle.
#[test]
fn minimize_and_restore_the_same_window_five_times_before_any_settle() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "minimize/restore 102 x5 before settle";
    // Reference: the same five cycles, settled after every step.
    let slow = {
        let mut h = harness_on(Rig::ThreeMonitor, mon, 3, test_cfg());
        focus(&mut h, ids[1]);
        for _ in 0..5 {
            op_minimize(&mut h, ids[1], Speed::Slow);
            op_restore(&mut h, ids[1], Speed::Slow);
        }
        h.settle();
        layout(&h, mon)
    };
    let mut h = harness_on(Rig::ThreeMonitor, mon, 3, test_cfg());
    focus(&mut h, ids[1]);
    for cycle in 0..5 {
        set_iconic(&mut h, ids[1], true);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, ids[1]));
        set_iconic(&mut h, ids[1], false);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, ids[1]));
        assert!(
            !h.desktop.is_iconic(ids[1]),
            "{case}: cycle {cycle}: expected window {} to be un-minimized at the end of the cycle",
            ids[1]
        );
    }
    h.settle();
    let got = layout(&h, mon);
    assert_eq!(
        got.order,
        vec![ids[0], ids[2], ids[1]],
        "{case}: expected the window back in the strip to the right of the focused neighbour (order [{}, {}, \
         {}]), observed {:?}",
        ids[0],
        ids[2],
        ids[1],
        got.order
    );
    assert_same_layout(case, &slow, &got, "five unsettled minimize/restore cycles");
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

// ---- 3. interrupted sequences ----

/// A new window (104) is shown and destroyed before the scene of its open is drawn (the event arrives after a
/// tick, before the settle). 104 must leave no tile behind, the three existing tiles must stay exactly as they
/// were, and the engine must be idle.
#[test]
fn close_arriving_while_the_open_of_the_same_window_is_unsettled() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "close during unsettled open";
    let mut h = harness_on(Rig::LandscapeOnly, mon, 3, test_cfg());
    to_start(&mut h, mon);
    let before = layout(&h, mon);
    let scenes_before = scene_count(&h);
    let newcomer = 104;
    h.desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(newcomer, open_rect(mon, 0)));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, newcomer));
    // The open scene is still pending: a tick runs the daemon loop, the renderer has not drawn it yet.
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().windows.remove(&newcomer);
    h.engine
        .event(Event::Window(EVENT_OBJECT_DESTROY, newcomer));
    h.settle();
    let got = layout(&h, mon);
    assert_eq!(
        got.order, before.order,
        "{case}: expected the closed newcomer to leave the order {:?} untouched, observed {:?}",
        before.order, got.order
    );
    assert_eq!(
        got.rects, before.rects,
        "{case}: expected the closed newcomer to leave the tile rects {:?} untouched, observed {:?}",
        before.rects, got.rects
    );
    assert!(
        h.engine.owning(newcomer).is_none(),
        "{case}: expected the closed window {newcomer} to be in no strip, observed owning={:?}",
        h.engine.owning(newcomer)
    );
    let last = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        !last.tiles.iter().any(|t| t.0 == newcomer),
        "{case}: expected no tile for the closed window {newcomer} in the last scene, observed {:?}",
        last.tiles
    );
    assert!(
        sprites_since(&h, scenes_before)
            .iter()
            .all(|s| s.id != newcomer),
        "{case}: expected no sprite for a window that was destroyed before its open scene, observed {:?}",
        sprites_since(&h, scenes_before)
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The restore of a minimized window (102) arrives in the same burst as its minimize: MINIMIZESTART is followed
/// by MINIMIZEEND before anything is drawn. 102 must end tiled again, in the same place as when the minimize was
/// settled first (order 101, 103, 102 and the same tile rects).
#[test]
fn restore_arriving_before_the_minimize_is_settled() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "restore before the minimize is settled";
    let slow = {
        let mut h = harness_on(Rig::ThreeMonitor, mon, 3, test_cfg());
        focus(&mut h, ids[1]);
        op_minimize(&mut h, ids[1], Speed::Slow);
        op_restore(&mut h, ids[1], Speed::Slow);
        h.settle();
        layout(&h, mon)
    };
    let mut h = harness_on(Rig::ThreeMonitor, mon, 3, test_cfg());
    focus(&mut h, ids[1]);
    set_iconic(&mut h, ids[1], true);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, ids[1]));
    h.engine.tick().unwrap();
    set_iconic(&mut h, ids[1], false);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, ids[1]));
    h.settle();
    let got = layout(&h, mon);
    assert_eq!(
        got.order,
        vec![ids[0], ids[2], ids[1]],
        "{case}: expected {} to be tiled again right of {} (order [{}, {}, {}]), observed {:?}",
        ids[1],
        ids[2],
        ids[0],
        ids[2],
        ids[1],
        got.order
    );
    assert_same_layout(case, &slow, &got, "the unsettled restore");
    assert!(
        h.engine.owning(ids[1]) == Some(key_of(&h, mon)) && !h.desktop.is_iconic(ids[1]),
        "{case}: expected {} to be tiled and not iconic, observed owning={:?} iconic={}",
        ids[1],
        h.engine.owning(ids[1]),
        h.desktop.is_iconic(ids[1])
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A minimize arrives while a drag is in progress: the dragged window (102) is being carried in the middle of the
/// screen, the third window (103) is minimized by the keyboard, then the drag is released. 103 must stay
/// minimized, 101, 102 and the new window 104 must be tiled with no overlap, the drag session must be gone and
/// the engine idle.
#[test]
fn maximize_while_a_drag_is_in_progress() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "maximize during a drag";
    let mut h = harness_on(Rig::LandscapeOnly, mon, 3, test_cfg());
    to_start(&mut h, mon);
    focus(&mut h, ids[1]);
    let ra = h.rect(ids[0]);
    let to = (ra.x + ra.w / 2, ra.y + ra.h / 2);
    // Press on 102 and carry it over 101's left half without dropping it yet.
    mouse_drag(&mut h, ids[1], to);
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == ids[1]),
        "{case}: precondition: {} is being dragged, observed drag {:?}",
        ids[1],
        h.engine.drag.as_ref().map(|d| d.id)
    );
    // The user clicks the maximize button of the carried window before releasing the drag.
    set_zoomed(&mut h, ids[1]);
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[1]));
    h.settle_quiet();
    // Release the drag.
    drop_now(&mut h, ids[1]);
    assert!(
        h.engine.drag.is_none(),
        "{case}: expected the drag session to be gone after the drop, observed {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    // A maximize that arrives while the window is not being dragged any more takes effect on the next report.
    set_zoomed(&mut h, ids[1]);
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[1]));
    h.settle();
    let work = work_of(&h, mon);
    let tile = layout(&h, mon)
        .rects
        .into_iter()
        .find(|(id, _)| *id == ids[1])
        .map(|(_, r)| r)
        .expect("the maximized window is a tile");
    assert_eq!(
        along(tile, work.horizontal()),
        work.length(),
        "{case}: expected the deferred maximize of {} to fill the strip (work length {}) once the drag ended, \
         observed tile {:?}",
        ids[1],
        work.length(),
        tile
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A second drag starts before the first drop was settled: 101 is dragged past three quarters of 102 and dropped,
/// and 102 is picked up and dropped again before any scene of the first drop is drawn. Both windows must end
/// tiled, in no overlap, inside the work area, with no drag session and nothing left to draw.
#[test]
fn second_drag_starting_before_the_first_drop_is_settled() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "second drag before the first drop settled";
    let mut h = harness_on(Rig::ThreeMonitor, mon, 3, test_cfg());
    to_start(&mut h, mon);
    // First drag: 101 past three quarters of 102 (the cursor stops inside 102's far quarter).
    let r1 = h.rect(ids[0]);
    let rb = h.rect(ids[1]);
    let target1 = (rb.x + rb.w * 19 / 25, rb.y + rb.h * 19 / 25);
    h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w / 2, r1.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, ids[0]));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&ids[0]).unwrap();
        w.rect.x = target1.0 - r1.w / 2;
        w.rect.y = target1.1 - 10;
        g.cursor = target1;
    }
    h.engine.tick().unwrap();
    // Drop 101, then immediately pick up 102 (no settle in between).
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, ids[0]));
    let r2 = h.rect(ids[1]);
    h.desktop.0.lock().unwrap().cursor = (r2.x + r2.w / 2, r2.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, ids[1]));
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&ids[1]).unwrap();
        w.rect.x = 200;
        w.rect.y = 200;
        g.cursor = (200 + r2.w / 2, 210);
    }
    h.engine.tick().unwrap();
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, ids[1]));
    h.settle();
    let got = layout(&h, mon);
    let mut sorted = got.order.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted, ids,
        "{case}: expected all three windows {ids:?} to still be tiled after two overlapping drags, observed {:?}",
        got.order
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The user resizes a tile while a three-finger scroll settle is still pending (fingers lifted, the settle timer
/// not yet run). The resize must survive the settle: the column keeps its new length, nothing is lost, and the
/// settle ends with the engine idle.
#[test]
fn resize_while_a_scroll_settle_is_pending() {
    let mon = "MON0";
    let ids = mon_ids(mon, 3);
    let case = "resize while a scroll settle is pending";
    let mut h = harness_on(Rig::ThreeMonitor, mon, 3, note_cfg());
    to_start(&mut h, mon);
    // A short three-finger swipe scrolls the strip live; the fingers lift and the settle timer starts.
    swipe(&mut h, 3, (500., 400.), (350., 400.), 3);
    assert!(
        h.engine.settle.is_some(),
        "{case}: precondition: a scroll settle is pending after the fingers lifted, observed settle={:?}",
        h.engine.settle
    );
    // Pick a tile the swipe left fully on screen: its trailing edge is then a real, visible edge to drag.
    let work = work_of(&h, mon);
    let horizontal = work.horizontal();
    let id = ids
        .iter()
        .copied()
        .find(|&id| {
            let r = h.rect(id);
            r.x >= work.x && r.y >= work.y && r.x + r.w <= work.x + work.w && r.y + r.h <= work.y + work.h
        })
        .unwrap_or_else(|| {
            panic!(
                "{case}: precondition: expected a tile fully on screen after the swipe, observed {:?} in {work:?}",
                ids.iter().map(|&id| (id, h.rect(id))).collect::<Vec<_>>()
            )
        });
    let r = h.rect(id);
    let before_len = along(r, horizontal);
    let (new_rect, cursor) = if horizontal {
        (Rect { w: r.w + 120, ..r }, (r.x + r.w + 120, r.y + r.h / 2))
    } else {
        (Rect { h: r.h + 120, ..r }, (r.x + r.w / 2, r.y + r.h + 120))
    };
    // Press, resize and release while `engine.settle` is still pending.
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    assert!(
        h.engine.settle.is_some(),
        "{case}: expected the pending scroll settle to still be pending while the resize starts, observed {:?}",
        h.engine.settle
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&id).unwrap().rect = new_rect;
        g.cursor = cursor;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
    // Now the pending scroll settle runs.
    settle_now(&mut h);
    let got = layout(&h, mon);
    let resized = got
        .rects
        .iter()
        .find(|(tid, _)| *tid == id)
        .map(|(_, r)| *r)
        .expect("the resized window is a tile");
    assert_eq!(
        along(resized, horizontal),
        before_len + 120,
        "{case}: expected the resized window {id} to keep length {} (was {before_len}) after the pending scroll \
         settle, observed {:?}",
        before_len + 120,
        resized
    );
    assert!(
        got.order.contains(&id),
        "{case}: expected window {id} to stay in the strip, observed {:?}",
        got.order
    );
    assert_all_accounted(&h, &ids, case);
    assert_no_overlap(&h, case);
    assert_os_rects_in_work_area(&h, case);
    assert_focus_managed(&h, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The same mixed sequence of user actions — open a window, minimize and restore it, close a window, maximize
/// and unmaximize another — done with a settle after every action and done as one burst ends in the same column
/// order and the same tile rects, on the landscape monitor and on the portrait monitor.
#[test]
fn mixed_operations_slow_and_fast_reach_the_same_layout() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let newcomer = ids[2] + 1;
        let case = format!("mixed sequence {mon} rig={rig:?}");
        let run = |speed: Speed| -> Layout {
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            op_open(&mut h, newcomer, open_rect(mon, 2), speed);
            op_minimize(&mut h, newcomer, speed);
            op_restore(&mut h, newcomer, speed);
            op_close(&mut h, ids[2], speed);
            op_maximize(&mut h, ids[0], speed);
            op_maximize(&mut h, ids[0], speed);
            h.settle();
            let got = layout(&h, mon);
            let live = vec![ids[0], ids[1], newcomer];
            let tag = format!("{case} speed={}", speed_name(speed));
            for &id in &live {
                assert_eq!(
                    h.engine.owning(id),
                    Some(key_of(&h, mon)),
                    "{tag}: expected live window {id} to stay tiled on {mon} after the sequence, observed \
                     owning={:?}",
                    h.engine.owning(id)
                );
            }
            assert_healthy(&h, &live, &tag);
            assert_engine_idle(&h, &tag);
            h.stop_clean();
            got
        };
        let slow = run(Speed::Slow);
        assert_eq!(
            slow.order,
            vec![ids[0], ids[1], newcomer],
            "{case}: expected the three survivors in the order [{}, {}, {}] after the mixed sequence, observed {:?}",
            ids[0],
            ids[1],
            newcomer,
            slow.order
        );
        for speed in [Speed::Normal, Speed::Fast] {
            let got = run(speed);
            assert_same_layout(
                &format!("{case} speed={}", speed_name(speed)),
                &slow,
                &got,
                speed_name(speed),
            );
        }
    }
}

/// A window of the portrait monitor (303) is scrolled out of view, so Planor keeps it parked off-screen. The user
/// minimizes it from its taskbar button and restores it. It must come back as a tile of its OWN monitor (MON2),
/// never be re-tiled on another monitor.
#[test]
fn restoring_a_window_that_was_parked_when_minimized_returns_it_to_its_own_monitor() {
    let mon = "MON2";
    let ids = mon_ids(mon, 4);
    let case = "restore a parked window on MON2";
    let mut h = harness_on(Rig::ThreeMonitor, mon, 4, note_cfg());
    to_start(&mut h, mon);
    let parked = ids[2];
    assert_eq!(
        h.engine.owning(parked),
        Some(key_of(&h, mon)),
        "{case}: precondition: window {parked} starts tiled on {mon}, observed owning={:?}",
        h.engine.owning(parked)
    );
    assert!(
        !h.engine.strips[&key_of(&h, mon)].in_view(parked),
        "{case}: precondition: window {parked} is scrolled out of view and parked, observed it in view with rect \
         {:?}",
        h.rect(parked)
    );
    op_minimize(&mut h, parked, Speed::Normal);
    op_restore(&mut h, parked, Speed::Normal);
    h.settle();
    assert_eq!(
        h.engine.owning(parked),
        Some(key_of(&h, mon)),
        "{case}: expected the restored window {parked} to be tiled on its own monitor {mon} again, observed \
         owning={:?}",
        h.engine.owning(parked)
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

// ---- 4. animation duration table ----

fn anim_dur_cfg(ms: u64) -> toml::Value {
    let mut cfg = anim_cfg();
    cfg["animation"]["duration_ms"] = toml::Value::Integer(ms as i64);
    cfg
}

/// What one animated operation produced: the sprites of its sprite scene, that scene's duration, how much
/// animation time was left when the settle finished, and the layout it ended in.
#[derive(Debug)]
struct AnimOutcome {
    sprites: Vec<(isize, planor::anim::Effect)>,
    sprite_from: Vec<Rect>,
    sprite_to: Vec<Rect>,
    sprite_scene_duration: Option<u64>,
    anim_until_left_ms: Option<i64>,
    last_tiles: Vec<(isize, Rect)>,
    layout: Layout,
}

/// Build a rig with three tiles, run `act` at `ms` animation duration and report what the scenes looked like.
fn run_anim(ms: u64, act: impl FnOnce(&mut SimHarness)) -> AnimOutcome {
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_dur_cfg(ms));
    let before = scene_count(&h);
    act(&mut h);
    h.settle();
    let g = h.desktop.0.lock().unwrap();
    let scenes = g.scenes[before..].to_vec();
    // The last scene that carried sprites is the one of the operation just finished (an op that settles its setup
    // first, like the restore after a settled minimize, has an earlier sprite scene that is not under test).
    let sprite_scene = scenes.iter().rev().find(|s| !s.sprites.is_empty());
    let out = AnimOutcome {
        sprites: sprite_scene
            .map(|s| s.sprites.iter().map(|sp| (sp.id, sp.effect)).collect())
            .unwrap_or_default(),
        sprite_from: sprite_scene
            .map(|s| s.sprites.iter().map(|sp| sp.from).collect())
            .unwrap_or_default(),
        sprite_to: sprite_scene
            .map(|s| s.sprites.iter().map(|sp| sp.to).collect())
            .unwrap_or_default(),
        sprite_scene_duration: sprite_scene.map(|s| s.duration),
        anim_until_left_ms: h
            .engine
            .anim_until
            .map(|u| u.saturating_duration_since(Instant::now()).as_millis() as i64),
        last_tiles: scenes.last().map(|s| s.tiles.clone()).unwrap_or_default(),
        layout: layout(&h, "MON0"),
    };
    drop(g);
    out
}

/// Everything the duration table asserts about one operation at animation duration `ms`: the sprite effect that
/// was requested, the duration of the scene that carried it, and the animation time that is left over (the
/// configured duration plus the 120 ms staging grace). At duration 0 there must be no sprite and no animation
/// time.
fn assert_anim_timing(
    case: &str,
    ms: u64,
    out: &AnimOutcome,
    want: &[(isize, planor::anim::Effect)],
) {
    if ms == 0 {
        assert!(
            out.sprites.is_empty(),
            "{case}: expected no sprite at animation duration 0, observed {:?}",
            out.sprites
        );
        assert!(
            out.anim_until_left_ms.is_none(),
            "{case}: expected anim_until to be unset at animation duration 0, observed {} ms left",
            out.anim_until_left_ms.unwrap_or(-1)
        );
        assert!(
            out.sprite_scene_duration.is_none(),
            "{case}: expected no animated scene at animation duration 0, observed duration {:?}",
            out.sprite_scene_duration
        );
    } else {
        assert_eq!(
            out.sprites, want,
            "{case}: expected the requested sprite effects {want:?}, observed {:?}",
            out.sprites
        );
        assert_eq!(
            out.sprite_scene_duration,
            Some(ms),
            "{case}: expected the sprite scene to carry the configured duration {ms} ms, observed {:?}",
            out.sprite_scene_duration
        );
        let left = out.anim_until_left_ms.unwrap_or(-1);
        assert!(
            left > 0 && left <= ms as i64 + 120 + 5 && left >= ms as i64 + 120 - 80,
            "{case}: expected anim_until about {} ms from now (duration {ms} + 120 ms grace), observed {left} ms",
            ms as i64 + 120
        );
    }
}

/// A new window opens and closes at animation durations 0, 16, 180 and 1500 ms. The open must request an `Open`
/// sprite growing into its final tile, the close a `Close` sprite from its last rect, the scene must carry the
/// configured duration and `anim_until` must be set to about now plus that duration plus the 120 ms grace; at
/// duration 0 there is no sprite and no `anim_until`.
#[test]
fn anim_duration_table_open_and_close() {
    let ids = mon_ids("MON0", 3);
    let newcomer = 104;
    for ms in [0u64, 16, 180, 1500] {
        let case = format!("open at {ms} ms");
        let mut final_tile: Option<Rect> = None;
        let mut closed_from: Option<Rect> = None;
        let open = run_anim(ms, |h| {
            to_start(h, "MON0");
            op_open(h, newcomer, open_rect("MON0", 0), Speed::Normal);
            final_tile = last_tile_rect(h, newcomer).into();
        });
        assert_anim_timing(&case, ms, &open, &[(newcomer, planor::anim::Effect::Open)]);
        if ms > 0 {
            assert_eq!(
                open.sprite_to,
                vec![final_tile.unwrap()],
                "{case}: expected the open sprite to end on the final tile rect {:?}, observed {:?}",
                final_tile,
                open.sprite_to
            );
        }
        assert_eq!(
            open.layout.order,
            vec![ids[0], newcomer, ids[1], ids[2]],
            "{case}: expected the new window right of the first tile (order [{}, {}, {}, {}]), observed {:?}",
            ids[0],
            newcomer,
            ids[1],
            ids[2],
            open.layout.order
        );

        let case = format!("close at {ms} ms");
        let close = run_anim(ms, |h| {
            to_start(h, "MON0");
            closed_from = Some(last_tile_rect(h, ids[1]));
            op_close(h, ids[1], Speed::Normal);
        });
        assert_anim_timing(&case, ms, &close, &[(ids[1], planor::anim::Effect::Close)]);
        if ms > 0 {
            assert_eq!(
                close.sprite_from,
                vec![closed_from.unwrap()],
                "{case}: expected the close sprite to start at the last rect {:?}, observed {:?}",
                closed_from,
                close.sprite_from
            );
        }
        assert_eq!(
            close.layout.order,
            vec![ids[0], ids[2]],
            "{case}: expected only [{}, {}] to remain after the close, observed {:?}",
            ids[0],
            ids[2],
            close.layout.order
        );
        assert!(
            !close.last_tiles.iter().any(|t| t.0 == ids[1])
                && close.last_tiles.iter().any(|t| t.0 == ids[0]),
            "{case}: expected the final scene to carry a tile for {} but none for the closed {}, observed {:?}",
            ids[0],
            ids[1],
            close.last_tiles
        );
    }
}

/// A minimized window is restored at animation durations 0, 16, 180 and 1500 ms. The minimize must request a
/// `Minimize` sprite from the tile, the restore a `Restore` sprite growing back into the tile, with the
/// configured duration and `anim_until` set to about now plus that duration plus the 120 ms grace; at duration 0
/// there is no sprite and no `anim_until`.
#[test]
fn anim_duration_table_minimize_and_restore() {
    let ids = mon_ids("MON0", 3);
    for ms in [0u64, 16, 180, 1500] {
        let case = format!("minimize at {ms} ms");
        let mut tile_before: Option<Rect> = None;
        let minimize = run_anim(ms, |h| {
            to_start(h, "MON0");
            tile_before = Some(last_tile_rect(h, ids[1]));
            op_minimize(h, ids[1], Speed::Normal);
        });
        assert_anim_timing(
            &case,
            ms,
            &minimize,
            &[(ids[1], planor::anim::Effect::Minimize)],
        );
        if ms > 0 {
            assert_eq!(
                minimize.sprite_from,
                vec![tile_before.unwrap()],
                "{case}: expected the minimize sprite to start at the tile rect {:?}, observed {:?}",
                tile_before,
                minimize.sprite_from
            );
        }
        assert!(
            !minimize.layout.order.contains(&ids[1]),
            "{case}: expected minimized window {} to leave the strip, observed {:?}",
            ids[1],
            minimize.layout.order
        );

        let case = format!("restore at {ms} ms");
        let mut restored_slot: Option<Rect> = None;
        let restore = run_anim(ms, |h| {
            to_start(h, "MON0");
            op_minimize(h, ids[1], Speed::Slow);
            op_restore(h, ids[1], Speed::Normal);
            restored_slot = Some(last_tile_rect(h, ids[1]));
        });
        assert_anim_timing(
            &case,
            ms,
            &restore,
            &[(ids[1], planor::anim::Effect::Restore)],
        );
        if ms > 0 {
            assert_eq!(
                restore.sprite_to,
                vec![restored_slot.unwrap()],
                "{case}: expected the restore sprite to end on the restored tile {:?}, observed {:?}",
                restored_slot,
                restore.sprite_to
            );
        }
        assert_eq!(
            restore.layout.order, ids,
            "{case}: expected the restored window {} right of the focused column {} (order {:?}), observed {:?}",
            ids[1], ids[0], ids, restore.layout.order
        );
    }
}

/// The maximize button of the first tile and the full-screen switch of the second tile at animation durations 0,
/// 16, 180 and 1500 ms. Maximizing requests a `FullscreenEnter` sprite ending on the full-width tile and
/// unmaximizing a `FullscreenExit`; going full screen requests `FullscreenEnter` ending on the monitor bounds and
/// leaving it a `FullscreenExit`. Each scene must carry the configured duration with `anim_until` about now plus
/// that duration plus the 120 ms grace; at duration 0 there is no sprite and no `anim_until`.
#[test]
fn anim_duration_table_maximize_and_fullscreen_toggle() {
    let ids = mon_ids("MON0", 3);
    for ms in [0u64, 16, 180, 1500] {
        let case = format!("maximize at {ms} ms");
        let mut max_rect: Option<Rect> = None;
        let enter = run_anim(ms, |h| {
            to_start(h, "MON0");
            op_maximize(h, ids[0], Speed::Normal);
            max_rect = Some(last_tile_rect(h, ids[0]));
        });
        assert_anim_timing(
            &case,
            ms,
            &enter,
            &[(ids[0], planor::anim::Effect::FullscreenEnter)],
        );
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        };
        assert_eq!(
            max_rect.unwrap().w,
            work.w,
            "{case}: expected the maximized tile to span the work width {} after the maximize, observed {:?}",
            work.w,
            max_rect
        );
        if ms > 0 {
            assert_eq!(
                enter.sprite_to,
                vec![max_rect.unwrap()],
                "{case}: expected the maximize sprite to end on the maximized tile {:?}, observed {:?}",
                max_rect,
                enter.sprite_to
            );
        }

        let case = format!("unmaximize at {ms} ms");
        let mut shrunk: Option<Rect> = None;
        let exit = run_anim(ms, |h| {
            to_start(h, "MON0");
            op_maximize(h, ids[0], Speed::Slow);
            op_maximize(h, ids[0], Speed::Normal);
            shrunk = Some(last_tile_rect(h, ids[0]));
        });
        assert_anim_timing(
            &case,
            ms,
            &exit,
            &[(ids[0], planor::anim::Effect::FullscreenExit)],
        );
        assert!(
            shrunk.unwrap().w < work.w,
            "{case}: expected the unmaximized tile to be narrower than the work width {}, observed {:?}",
            work.w,
            shrunk
        );
        if ms > 0 {
            assert_eq!(
                exit.sprite_to,
                vec![shrunk.unwrap()],
                "{case}: expected the unmaximize sprite to end on the shrunk tile {:?}, observed {:?}",
                shrunk,
                exit.sprite_to
            );
        }

        let case = format!("fullscreen enter at {ms} ms");
        let bounds = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let mut full_tile: Option<Rect> = None;
        let full = run_anim(ms, |h| {
            to_start(h, "MON0");
            {
                let mut g = h.desktop.0.lock().unwrap();
                let w = g.windows.get_mut(&ids[0]).unwrap();
                w.rect = bounds;
                w.caption = false;
            }
            h.engine
                .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[0]));
            h.settle();
            full_tile = Some(last_tile_rect(h, ids[0]));
        });
        assert_anim_timing(
            &case,
            ms,
            &full,
            &[(ids[0], planor::anim::Effect::FullscreenEnter)],
        );
        assert_eq!(
            full_tile.unwrap(),
            bounds,
            "{case}: expected the fullscreen tile to take the monitor bounds {bounds:?}, observed {:?}",
            full_tile
        );
        if ms > 0 {
            assert_eq!(
                full.sprite_to,
                vec![bounds],
                "{case}: expected the fullscreen sprite to end on the monitor bounds {bounds:?}, observed {:?}",
                full.sprite_to
            );
        }

        let case = format!("fullscreen exit at {ms} ms");
        let mut windowed: Option<Rect> = None;
        let back = run_anim(ms, |h| {
            to_start(h, "MON0");
            let tile = last_tile_rect(h, ids[0]);
            {
                let mut g = h.desktop.0.lock().unwrap();
                let w = g.windows.get_mut(&ids[0]).unwrap();
                w.rect = bounds;
                w.caption = false;
            }
            h.engine
                .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[0]));
            h.settle();
            {
                let mut g = h.desktop.0.lock().unwrap();
                let w = g.windows.get_mut(&ids[0]).unwrap();
                w.rect = Rect {
                    w: tile.w,
                    ..bounds
                };
                w.caption = true;
            }
            h.engine
                .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[0]));
            h.settle();
            windowed = Some(last_tile_rect(h, ids[0]));
        });
        assert_anim_timing(
            &case,
            ms,
            &back,
            &[(ids[0], planor::anim::Effect::FullscreenExit)],
        );
        assert_eq!(
            windowed.unwrap().w,
            last_tile_width_at_start(),
            "{case}: expected the tile to return to its column width after leaving full screen, observed {:?}",
            windowed
        );
        if ms > 0 {
            assert_eq!(
                back.sprite_from,
                vec![bounds],
                "{case}: expected the fullscreen exit sprite to start at the monitor bounds {bounds:?}, observed \
                 {:?}",
                back.sprite_from
            );
        }
    }
}

/// The width of the first column of the three-window landscape strip before any maximize or full screen.
fn last_tile_width_at_start() -> i32 {
    (1920 - 6) / 2
}

// ---- 5. interrupted sequences while an animation is playing ----

/// The animation time is still running: `anim_until` is in the future.
fn assert_anim_running(h: &SimHarness, case: &str) {
    let left = h
        .engine
        .anim_until
        .map(|u| u.saturating_duration_since(Instant::now()).as_millis() as i64);
    assert!(
        left.is_some_and(|ms| ms > 0),
        "{case}: expected the previous scene to still be animating (anim_until in the future), observed {left:?} ms"
    );
}

/// A new window (104) opens; while its open sprite is still playing (`anim_until` in the future) the window is
/// destroyed. The close must play its own `Close` sprite, 104 must leave every strip and scene, the three
/// existing tiles must keep their layout, and the engine must be idle afterwards.
#[test]
fn anim_interrupted_close_during_the_open_animation() {
    let ids = mon_ids("MON0", 3);
    let newcomer = 104;
    let case = "close during the open animation";
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    to_start(&mut h, "MON0");
    let before = layout(&h, "MON0");
    let scenes_before = scene_count(&h);
    op_open(&mut h, newcomer, open_rect("MON0", 0), Speed::Normal);
    assert_anim_running(&h, case);
    let open_sprites = sprites_since(&h, scenes_before);
    assert!(
        open_sprites
            .iter()
            .any(|s| s.id == newcomer && s.effect == planor::anim::Effect::Open),
        "{case}: precondition: an Open sprite for {newcomer} was requested, observed {open_sprites:?}"
    );
    let scenes_before = scene_count(&h);
    op_close(&mut h, newcomer, Speed::Normal);
    let close_sprites = sprites_since(&h, scenes_before);
    assert!(
        close_sprites
            .iter()
            .any(|s| s.id == newcomer && s.effect == planor::anim::Effect::Close),
        "{case}: expected a Close sprite for {newcomer} when it closes during its open animation, observed \
         {close_sprites:?}"
    );
    let got = layout(&h, "MON0");
    assert_eq!(
        got.order, before.order,
        "{case}: expected the closed newcomer to leave the order {:?} untouched, observed {:?}",
        before.order, got.order
    );
    assert!(
        h.engine.owning(newcomer).is_none(),
        "{case}: expected the closed window {newcomer} to be in no strip, observed owning={:?}",
        h.engine.owning(newcomer)
    );
    let last = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        !last.tiles.iter().any(|t| t.0 == newcomer),
        "{case}: expected no tile for the closed window {newcomer} in the last scene, observed {:?}",
        last.tiles
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The focused window (102) is minimized and its minimize sprite is still playing when the user restores it from
/// the taskbar. The restore must play a `Restore` sprite into the tile, put 102 back in the strip, and end in a
/// layout identical to the one where the minimize had finished first, with the engine idle.
#[test]
fn anim_interrupted_restore_during_the_minimize_animation() {
    let ids = mon_ids("MON0", 3);
    let case = "restore during the minimize animation";
    let slow = {
        let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
        focus(&mut h, ids[1]);
        op_minimize(&mut h, ids[1], Speed::Slow);
        op_restore(&mut h, ids[1], Speed::Slow);
        h.settle();
        layout(&h, "MON0")
    };
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    focus(&mut h, ids[1]);
    op_minimize(&mut h, ids[1], Speed::Normal);
    assert_anim_running(&h, case);
    let scenes_before = scene_count(&h);
    op_restore(&mut h, ids[1], Speed::Normal);
    assert_anim_running(&h, case);
    let sprites = sprites_since(&h, scenes_before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == ids[1] && s.effect == planor::anim::Effect::Restore),
        "{case}: expected a Restore sprite for {} when it comes back during its minimize animation, observed \
         {sprites:?}",
        ids[1]
    );
    assert!(
        sprites
            .iter()
            .all(|s| s.id != ids[1] || s.effect != planor::anim::Effect::Minimize),
        "{case}: expected no second Minimize sprite for {} after the restore, observed {sprites:?}",
        ids[1]
    );
    let got = layout(&h, "MON0");
    assert_same_layout(
        case,
        &slow,
        &got,
        "the restore during the minimize animation",
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A minimized window (102) is restored, and while its restore sprite is still playing it is minimized again.
/// The second minimize must win: 102 is iconic and in no strip, the remaining tiles are 101 and 103 with the
/// same layout as when the restore had finished first, and the engine is idle.
#[test]
fn anim_interrupted_minimize_during_the_restore_animation() {
    let ids = mon_ids("MON0", 3);
    let case = "minimize during the restore animation";
    let slow = {
        let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
        focus(&mut h, ids[1]);
        op_minimize(&mut h, ids[1], Speed::Slow);
        op_restore(&mut h, ids[1], Speed::Slow);
        op_minimize(&mut h, ids[1], Speed::Slow);
        h.settle();
        layout(&h, "MON0")
    };
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    focus(&mut h, ids[1]);
    op_minimize(&mut h, ids[1], Speed::Slow);
    op_restore(&mut h, ids[1], Speed::Normal);
    assert_anim_running(&h, case);
    let scenes_before = scene_count(&h);
    op_minimize(&mut h, ids[1], Speed::Normal);
    let sprites = sprites_since(&h, scenes_before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == ids[1] && s.effect == planor::anim::Effect::Minimize),
        "{case}: expected a Minimize sprite for {} when it is minimized during its restore animation, observed \
         {sprites:?}",
        ids[1]
    );
    assert!(
        h.desktop.is_iconic(ids[1]) && h.engine.owning(ids[1]).is_none(),
        "{case}: expected {} to end iconic and in no strip, observed iconic={} owning={:?}",
        ids[1],
        h.desktop.is_iconic(ids[1]),
        h.engine.owning(ids[1])
    );
    let got = layout(&h, "MON0");
    assert_same_layout(
        case,
        &slow,
        &got,
        "the minimize during the restore animation",
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The focused window (102) is closed while its minimize sprite is still playing. 102 must leave the strip, the
/// remaining tiles (101, 103) must match the layout where the minimize had finished first, focus must stay on a
/// managed window and the engine must be idle.
#[test]
fn anim_interrupted_close_during_the_minimize_animation() {
    let ids = mon_ids("MON0", 3);
    let case = "close during the minimize animation";
    let slow = {
        let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
        focus(&mut h, ids[1]);
        op_minimize(&mut h, ids[1], Speed::Slow);
        op_close(&mut h, ids[1], Speed::Slow);
        h.settle();
        layout(&h, "MON0")
    };
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    focus(&mut h, ids[1]);
    op_minimize(&mut h, ids[1], Speed::Normal);
    assert_anim_running(&h, case);
    op_close(&mut h, ids[1], Speed::Normal);
    let got = layout(&h, "MON0");
    let live = vec![ids[0], ids[2]];
    assert_eq!(
        got.order, live,
        "{case}: expected only [{}, {}] to remain after the close, observed {:?}",
        ids[0], ids[2], got.order
    );
    assert_same_layout(case, &slow, &got, "the close during the minimize animation");
    assert_healthy(&h, &live, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A new window (104) opens; while its open sprite is still playing the user maximizes the first tile (101). Both
/// the Open and the FullscreenEnter sprite must be requested, 101 must end filling the strip, nothing may be
/// lost, and unmaximizing must reach the same layout as when the open had finished first.
#[test]
fn anim_interrupted_maximize_during_the_open_animation() {
    let ids = mon_ids("MON0", 3);
    let newcomer = 104;
    let case = "maximize during the open animation";
    let slow = {
        let mut h = harness_on(Rig::ThreeMonitor, "MON0", 3, anim_cfg());
        to_start(&mut h, "MON0");
        op_open(&mut h, newcomer, open_rect("MON0", 0), Speed::Slow);
        op_maximize(&mut h, ids[0], Speed::Slow);
        op_maximize(&mut h, ids[0], Speed::Slow);
        h.settle();
        layout(&h, "MON0")
    };
    let mut h = harness_on(Rig::ThreeMonitor, "MON0", 3, anim_cfg());
    to_start(&mut h, "MON0");
    op_open(&mut h, newcomer, open_rect("MON0", 0), Speed::Normal);
    assert_anim_running(&h, case);
    let scenes_before = scene_count(&h);
    op_maximize(&mut h, ids[0], Speed::Normal);
    let sprites = sprites_since(&h, scenes_before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == ids[0] && s.effect == planor::anim::Effect::FullscreenEnter),
        "{case}: expected a FullscreenEnter sprite for the maximized tile {}, observed {sprites:?}",
        ids[0]
    );
    let work = work_of(&h, "MON0");
    let maximized = layout(&h, "MON0")
        .rects
        .into_iter()
        .find(|(id, _)| *id == ids[0])
        .map(|(_, r)| r)
        .expect("the maximized window is a tile");
    assert_eq!(
        along(maximized, work.horizontal()),
        work.length(),
        "{case}: expected window {} to fill the strip (work length {}) after the maximize, observed {:?}",
        ids[0],
        work.length(),
        maximized
    );
    assert_healthy(&h, &[ids[0], ids[1], ids[2], newcomer], case);
    assert_engine_idle(&h, case);
    op_maximize(&mut h, ids[0], Speed::Normal);
    h.settle();
    let got = layout(&h, "MON0");
    assert_same_layout(case, &slow, &got, "the maximize during the open animation");
    assert_healthy(&h, &[ids[0], ids[1], ids[2], newcomer], case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// While the second window (102) is being dragged, a new window (104) opens and the third window (103) is
/// minimized (animations on). When the drag is released, every live window must be either tiled or minimized,
/// the new window must be tiled, no two tiles may overlap, every shown window must be inside its work area, the
/// drag session must be gone and the engine idle.
#[test]
fn anim_interrupted_new_window_and_minimize_during_a_drag() {
    let ids = mon_ids("MON0", 3);
    let newcomer = 104;
    let case = "new window and minimize during a drag";
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    to_start(&mut h, "MON0");
    focus(&mut h, ids[1]);
    let ra = h.rect(ids[0]);
    mouse_drag(
        &mut h,
        ids[1],
        (ra.x + ra.w * 19 / 25, ra.y + ra.h * 19 / 25),
    );
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == ids[1]),
        "{case}: precondition: {} is being dragged, observed drag {:?}",
        ids[1],
        h.engine.drag.as_ref().map(|d| d.id)
    );
    h.desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(newcomer, open_rect("MON0", 0)));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, newcomer));
    h.settle_quiet();
    assert_anim_running(&h, case);
    set_iconic(&mut h, ids[2], true);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, ids[2]));
    h.settle_quiet();
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == ids[1]),
        "{case}: expected the drag of {} to survive the other window events, observed {:?}",
        ids[1],
        h.engine.drag.as_ref().map(|d| d.id)
    );
    drop_now(&mut h, ids[1]);
    let live = vec![ids[0], ids[1], ids[2], newcomer];
    assert!(
        h.engine.owning(newcomer).is_some(),
        "{case}: expected the new window {newcomer} to be tiled, observed owning={:?}",
        h.engine.owning(newcomer)
    );
    assert!(
        h.desktop.is_iconic(ids[2]) && h.engine.owning(ids[2]).is_none(),
        "{case}: expected minimized window {} to be iconic and in no strip, observed iconic={} owning={:?}",
        ids[2],
        h.desktop.is_iconic(ids[2]),
        h.engine.owning(ids[2])
    );
    assert_healthy(&h, &live, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// The second window (102) of the landscape monitor goes full screen; while its full-screen sprite is still
/// playing the portrait monitor goes away. The windows of the detached monitor must become orphans (minimized),
/// no window may stay tiled on a monitor that is gone, 102 must stay inside its monitor's bounds, and the engine
/// must be idle.
#[test]
fn anim_interrupted_monitor_change_during_the_fullscreen_animation() {
    let case = "monitor change during the fullscreen animation";
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    let bounds0 = mon_bounds(&h, "MON0");
    let scenes_before = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds0;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert_anim_running(&h, case);
    assert!(
        sprites_since(&h, scenes_before)
            .iter()
            .any(|s| s.id == 102 && s.effect == planor::anim::Effect::FullscreenEnter),
        "{case}: precondition: a FullscreenEnter sprite for 102 was requested, observed {:?}",
        sprites_since(&h, scenes_before)
    );
    // The portrait monitor goes away before the animation has finished.
    let mut remaining = three_monitor_rig();
    remaining.retain(|m| m.0 != "MON2");
    h.desktop.0.lock().unwrap().monitors = remaining;
    h.engine.event(Event::Topology);
    h.tick_now();
    let live: Vec<isize> = h
        .desktop
        .0
        .lock()
        .unwrap()
        .windows
        .keys()
        .copied()
        .collect();
    assert_eq!(
        live.len(),
        9,
        "{case}: expected all nine windows to still exist, observed {live:?}"
    );
    assert_all_accounted(&h, &live, case);
    let present: Vec<String> = h.engine.displays.iter().map(|m| m.0.clone()).collect();
    for &id in &live {
        if h.desktop.is_iconic(id) {
            continue;
        }
        if let Some((_, mon)) = h.engine.owning(id) {
            assert!(
                present.contains(&mon),
                "{case}: window {id} is still tiled on the detached monitor {mon} (present: {present:?})"
            );
        }
    }
    let r102 = h.rect(102);
    assert!(
        r102.x >= bounds0.x
            && r102.y >= bounds0.y
            && r102.x + r102.w <= bounds0.x + bounds0.w
            && r102.y + r102.h <= bounds0.y + bounds0.h,
        "{case}: expected the full-screen window 102 to stay inside the remaining monitor {bounds0:?}, observed \
         {r102:?}"
    );
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A minimize requests its sprite, and the daemon is paused before the scene is drawn. Pausing must not leave a
/// request behind that would play after the resume: resuming and settling must show no sprite for the already
/// minimized window, keep the remaining tiles, and leave the engine idle.
#[test]
fn anim_pause_while_a_sprite_is_pending_plays_no_stale_sprite_on_resume() {
    let ids = mon_ids("MON0", 3);
    let case = "pause with a pending minimize sprite";
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    focus(&mut h, ids[1]);
    // The minimize is requested; its scene is not drawn before the pause.
    set_iconic(&mut h, ids[1], true);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, ids[1]));
    h.cmd(Command::Pause);
    assert!(
        h.engine.paused,
        "{case}: expected the engine to be paused after Command::Pause"
    );
    let queued_after_pause = h.engine.anim.pending().to_vec();
    let scenes_before = scene_count(&h);
    h.cmd(Command::Resume);
    h.settle();
    let sprites = sprites_since(&h, scenes_before);
    assert!(
        sprites.iter().all(|s| s.id != ids[1]),
        "{case}: expected no stale sprite for the already minimized window {} after the resume, observed \
         {sprites:?}",
        ids[1]
    );
    assert!(
        queued_after_pause.is_empty(),
        "{case}: expected Command::Pause to drop the queued animation request, observed {queued_after_pause:?}"
    );
    let got = layout(&h, "MON0");
    assert_eq!(
        got.order,
        vec![ids[0], ids[2]],
        "{case}: expected the minimized window {} to stay out of the strip across the pause, observed {:?}",
        ids[1],
        got.order
    );
    assert_healthy(&h, &ids, case);
    assert_engine_idle(&h, case);
    h.stop_clean();
}

/// A minimize requests its sprite and the daemon is stopped before the scene is drawn. Stopping must restore
/// every window to the rectangle it had before Planor tiled it (inside the work area), and leave no queued
/// animation request and no drag session behind.
#[test]
fn anim_stop_while_a_sprite_is_pending_restores_windows_and_leaves_no_request() {
    let ids = mon_ids("MON0", 3);
    let case = "stop with a pending minimize sprite";
    let mut h = harness_on(Rig::LandscapeOnly, "MON0", 3, anim_cfg());
    focus(&mut h, ids[1]);
    set_iconic(&mut h, ids[1], true);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, ids[1]));
    h.stop_clean();
    assert!(
        h.engine.paused,
        "{case}: expected the engine to be stopped (paused) after Command::Stop"
    );
    let work = work_of(&h, "MON0");
    for (i, &id) in ids.iter().enumerate() {
        let want = original_rect("MON0", i);
        let got = h.rect(id);
        assert_eq!(
            got, want,
            "{case}: expected stopped window {id} to be restored to its pre-tiling rect {want:?}, observed {got:?}"
        );
        assert!(
            got.x >= work.x
                && got.y >= work.y
                && got.x + got.w <= work.x + work.w
                && got.y + got.h <= work.y + work.h,
            "{case}: expected restored window {id} at {got:?} to lie inside the work area {work:?}"
        );
        assert!(
            !h.desktop.is_iconic(id),
            "{case}: expected restored window {id} not to be left minimized"
        );
    }
    assert!(
        !h.engine.anim.has_pending(),
        "{case}: expected Command::Stop to drop the queued animation request, observed {:?}",
        h.engine.anim.pending()
    );
    assert!(
        h.engine.drag.is_none(),
        "{case}: expected no drag session left after the stop, observed {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
}

// ---- 6. short versus multi-tick drag and resize ----

/// Dragging the first tile (101) past three quarters of its neighbour (102) in one big mouse move and dragging it
/// there in ten small moves (each drawn) must end in the same column order and the same tile rects, on the
/// landscape and on the portrait monitor.
#[test]
fn drag_one_big_move_and_ten_small_ticks_reach_the_same_layout() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let case = format!("drag in one move vs ten ticks {mon} rig={rig:?}");
        let target_of = |h: &SimHarness| {
            let rb = h.rect(ids[1]);
            (rb.x + rb.w * 19 / 25, rb.y + rb.h * 19 / 25)
        };
        let big = {
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let target = target_of(&h);
            drag_to(&mut h, ids[0], target, Speed::Normal);
            assert_healthy(&h, &ids, &format!("{case} (one move)"));
            assert_engine_idle(&h, &format!("{case} (one move)"));
            let got = layout(&h, mon);
            h.stop_clean();
            got
        };
        let steps = {
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let target = target_of(&h);
            drag_to_in_steps(&mut h, ids[0], target, 10);
            assert_healthy(&h, &ids, &format!("{case} (ten ticks)"));
            assert_engine_idle(&h, &format!("{case} (ten ticks)"));
            let got = layout(&h, mon);
            h.stop_clean();
            got
        };
        assert_eq!(
            big.order,
            vec![ids[1], ids[0], ids[2]],
            "{case}: expected the dropped window {} after {} (order [{}, {}, {}]), observed {:?}",
            ids[0],
            ids[1],
            ids[1],
            ids[0],
            ids[2],
            big.order
        );
        assert_same_layout(&case, &big, &steps, "ten small drag moves");
    }
}

/// Resizing the trailing edge of the first tile (101) 200 px longer in one big mouse move and in ten small moves
/// (each drawn) must end in the same column order and the same tile rects, with the same grown column, on the
/// landscape and on the portrait monitor.
#[test]
fn resize_one_big_move_and_ten_small_ticks_reach_the_same_layout() {
    for (rig, mon) in mon_cases() {
        let ids = mon_ids(mon, 3);
        let case = format!("resize in one move vs ten ticks {mon} rig={rig:?}");
        let plan_of = |h: &SimHarness| {
            let ra = h.rect(ids[0]);
            let horizontal = work_of(h, mon).horizontal();
            if horizontal {
                (
                    Rect {
                        w: ra.w + 200,
                        ..ra
                    },
                    (ra.x + ra.w + 200, ra.y + ra.h / 2),
                )
            } else {
                (
                    Rect {
                        h: ra.h + 200,
                        ..ra
                    },
                    (ra.x + ra.w / 2, ra.y + ra.h + 200),
                )
            }
        };
        let big = {
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let horizontal = work_of(&h, mon).horizontal();
            let start_len = along(h.rect(ids[0]), horizontal);
            let (new_rect, cursor) = plan_of(&h);
            resize_to(&mut h, ids[0], new_rect, cursor, Speed::Normal);
            let got_len = along(h.rect(ids[0]), horizontal);
            assert_eq!(
                got_len,
                start_len + 200,
                "{case} (one move): expected the resized window {} in the OS to be {} px long, observed {} px",
                ids[0],
                start_len + 200,
                got_len
            );
            assert_healthy(&h, &ids, &format!("{case} (one move)"));
            assert_engine_idle(&h, &format!("{case} (one move)"));
            let got = layout(&h, mon);
            h.stop_clean();
            got
        };
        let steps = {
            let mut h = harness_on(rig, mon, 3, test_cfg());
            to_start(&mut h, mon);
            let horizontal = work_of(&h, mon).horizontal();
            let start_len = along(h.rect(ids[0]), horizontal);
            let (new_rect, cursor) = plan_of(&h);
            resize_in_steps(&mut h, ids[0], new_rect, cursor, 10);
            let got_len = along(h.rect(ids[0]), horizontal);
            assert_eq!(
                got_len,
                start_len + 200,
                "{case} (ten ticks): expected the resized window {} in the OS to be {} px long, observed {} px",
                ids[0],
                start_len + 200,
                got_len
            );
            assert_healthy(&h, &ids, &format!("{case} (ten ticks)"));
            assert_engine_idle(&h, &format!("{case} (ten ticks)"));
            let got = layout(&h, mon);
            h.stop_clean();
            got
        };
        assert_same_layout(&case, &big, &steps, "ten small resize moves");
    }
}
