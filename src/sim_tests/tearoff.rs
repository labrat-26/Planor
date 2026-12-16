//! Deterministic scenario tests for browser tab tear-off: a window that appears under the held
//! primary mouse button (or just after the button came up) is a tab the user is carrying.
//! `Engine::birth_held_by_user`, `observe_button` and `release_held_births` keep it unmanaged
//! until the button is up (150 ms release grace, or a running move/size loop); the tests here
//! check the grace edges, a stuck button, several torn windows at once, a torn window that is
//! destroyed or hidden before the release, other monitors (landscape and portrait), a running
//! move loop, the cursor outside the window, an active pad drag, an ineligible window, a
//! neighbour closing meanwhile, and that `scan()` and the 1 s refresh poll never tile a held
//! window. "Fast" and "slow" always mean the order and timing of events, never real time: the
//! fake renderer applies a scene at once, and every release instant is set by backdating
//! `Engine::last_button_up`, so the tests never sleep on the wall clock.

use super::*;

/// The torn-off browser tab: the new window Chrome shows under the cursor while the user carries it.
const TORN: Rect = Rect {
    x: 38,
    y: 58,
    w: 1200,
    h: 800,
};

/// Strip key of the primary monitor on desktop 1.
fn key_mon0() -> (u128, String) {
    (1u128, String::from("MON0"))
}

/// One tiled neighbour (101) on MON0 with focus on it; nothing is on the button yet.
fn tearoff_rig(cfg: toml::Value) -> SimHarness {
    SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    })
}

fn press_button(h: &mut SimHarness) {
    h.desktop.0.lock().unwrap().keys_down.insert(0x01);
}

fn release_button(h: &mut SimHarness) {
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
}

/// Release the primary button and let one event (`MOVESIZEEND`, the drop of the carried window)
/// poll it: `observe_button` runs on every event and on every tick and records the release
/// instant, so the event must come before the stored instant is backdated. The stored release is
/// then moved 500 ms into the past instead of sleeping, so the 150 ms grace is over.
fn release_with_drop(h: &mut SimHarness, id: isize) {
    release_button(h);
    if let Some(w) = h.desktop.0.lock().unwrap().windows.get_mut(&id) {
        w.in_movesize = Some(false);
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
}

fn cursor_at(h: &mut SimHarness, x: i32, y: i32) {
    h.desktop.0.lock().unwrap().cursor = (x, y);
}

/// A point well inside `r`: 300 px right of its left edge, 20 px below its top (the caption).
fn inside(r: Rect) -> (i32, i32) {
    (r.x + 300, r.y + 20)
}

/// Add a simulated window with an explicit id and return the id.
fn add_window(h: &mut SimHarness, id: isize, rect: Rect) -> isize {
    h.desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(id, rect))
}

/// Is `id` a member of any strip?
fn tiled(h: &SimHarness, id: isize) -> bool {
    h.engine.strips.values().any(|s| s.locate(id).is_some())
}

/// Every window id of a strip's columns, in column order (first member of each column).
fn strip_ids(h: &SimHarness, key: &(u128, String)) -> Vec<isize> {
    h.engine
        .strips
        .get(key)
        .map(|s| s.columns.iter().flat_map(|c| c.members.clone()).collect())
        .unwrap_or_default()
}

/// The window ids the state snapshot lists as tiles.
fn state_tile_ids(h: &SimHarness) -> Vec<isize> {
    h.state()["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_i64())
        .map(|v| v as isize)
        .collect()
}

/// The sprites Planor drew for window `id` from scene index `from` on.
fn sprites_for(h: &SimHarness, from: usize, id: isize) -> Vec<planor::anim::Sprite> {
    let g = h.desktop.0.lock().unwrap();
    g.scenes
        .get(from..)
        .unwrap_or(&[])
        .iter()
        .flat_map(|s| s.sprites.clone())
        .filter(|s| s.id == id)
        .collect()
}

/// Assert the spec invariants of a settled scene: in every strip of the current desktop, single
/// tiles lie inside their monitor's work area and never overlap; every live window `live` is a
/// tile of a strip (none lost, none only an orphan or pinned); no window is pinned; each non-empty
/// strip focuses one of its own tiles.
fn assert_clean_layout(h: &SimHarness, live: &[isize], case: &str) {
    let peek = h.engine.cfg["layout"]["stack_peek_px"]
        .as_integer()
        .map(|v| v as i32)
        .unwrap_or(crate::daemon::DEFAULT_STACK_PEEK);
    for (key, s) in &h.engine.strips {
        if Some(key.0) != h.engine.desktop {
            continue;
        }
        if !s.columns.is_empty() {
            assert!(
                s.active().is_some(),
                "{case}: strip {key:?} has {} columns but focuses no window",
                s.columns.len()
            );
        }
        let mut tiles: Vec<(isize, Rect)> = s
            .rects(peek)
            .into_iter()
            .filter(|(id, _)| {
                s.locate(*id)
                    .is_some_and(|(ci, _)| s.columns[ci].members.len() == 1)
            })
            .collect();
        if s.area.horizontal() {
            tiles.sort_by_key(|(_, r)| r.x);
        } else {
            tiles.sort_by_key(|(_, r)| r.y);
        }
        for &(id, r) in &tiles {
            // The cross axis is never scrolled: every tile fills the monitor's work area across it.
            if s.area.horizontal() {
                assert_eq!(
                    (r.y, r.h),
                    (s.area.y, s.area.h),
                    "{case}: tile {id} of strip {key:?} must fill the work area height {}, got {r:?}",
                    s.area.h
                );
            } else {
                assert_eq!(
                    (r.x, r.w),
                    (s.area.x, s.area.w),
                    "{case}: tile {id} of strip {key:?} must fill the work area width {}, got {r:?}",
                    s.area.w
                );
            }
            // A tile the strip scrolled fully into view must lie inside the work area.
            if s.in_view(id) {
                assert!(
                    r.x >= s.area.x
                        && r.y >= s.area.y
                        && r.x + r.w <= s.area.x + s.area.w
                        && r.y + r.h <= s.area.y + s.area.h,
                    "{case}: tile {id} of strip {key:?} is in view and has rect {r:?} outside the monitor work area {:?}",
                    s.area
                );
            }
        }
        for pair in tiles.windows(2) {
            let ((ida, a), (idb, b)) = (pair[0], pair[1]);
            let overlap = if s.area.horizontal() {
                a.x + a.w > b.x
            } else {
                a.y + a.h > b.y
            };
            assert!(
                !overlap,
                "{case}: tiles {ida} {a:?} and {idb} {b:?} of strip {key:?} overlap"
            );
        }
    }
    let managed: Vec<isize> = h
        .engine
        .strips
        .iter()
        .filter(|(k, _)| Some(k.0) == h.engine.desktop)
        .flat_map(|(_, s)| s.columns.iter().flat_map(|c| c.members.clone()))
        .collect();
    for &id in live {
        assert!(
            !h.engine.pinned.contains(&id),
            "{case}: live window {id} is pinned, expected it to be a tile of a strip"
        );
        assert!(
            !h.engine.orphans.contains(&id),
            "{case}: live window {id} is an orphan, expected it to be a tile of a strip"
        );
        assert!(
            managed.contains(&id),
            "{case}: live window {id} is not in any strip (managed: {managed:?}), expected every live window to be kept"
        );
    }
    let fg = h.desktop.0.lock().unwrap().foreground;
    if fg != 0 && live.contains(&fg) {
        assert!(
            managed.contains(&fg),
            "{case}: foreground window {fg} is not a managed tile (managed: {managed:?})"
        );
    }
}

/// The 150 ms release grace is sharp: a torn window that appears under the cursor 100 ms and 149 ms
/// after the left button went up is still held (neighbour unchanged, the window is not moved or
/// parked), while one that appears 151 ms and 400 ms after the release is tiled at once and the
/// neighbour reflows. A tick inside the grace keeps a held window held; a tick after the grace
/// tiles it.
#[test]
fn release_grace_edges_hold_a_torn_window_until_150_ms() {
    for (ms, held) in [(100u64, true), (149, true), (151, false), (400, false)] {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        // Backdate the stored release instant: the release was `ms` milliseconds ago.
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(ms));
        add_window(&mut h, 201, TORN);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.settle();
        assert_eq!(
            tiled(&h, 201),
            !held,
            "release {ms} ms ago (grace 150 ms): expected held={held} (tiled={}), got tiled={}",
            !held,
            tiled(&h, 201)
        );
        if held {
            assert_eq!(
                h.rect(101),
                before,
                "release {ms} ms ago, window 201 held: neighbour 101 must not reflow, expected {before:?}, got {:?}",
                h.rect(101)
            );
            assert_eq!(
                h.rect(201),
                TORN,
                "release {ms} ms ago, window 201 held: it must stay where the user carries it, expected {TORN:?}, got {:?}",
                h.rect(201)
            );
            // A tick inside the grace keeps it held (the stored release is refreshed to `ms` ago, so
            // the case does not depend on how long the test itself took).
            h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(ms));
            h.engine.tick().unwrap();
            h.settle();
            assert!(
                !tiled(&h, 201),
                "release {ms} ms ago: a tick inside the 150 ms grace must keep window 201 held, got tiled (strips {:?})",
                strip_ids(&h, &key_mon0())
            );
            // Past the grace the next tick tiles it.
            h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(200));
            h.engine.tick().unwrap();
            h.settle();
            assert!(
                tiled(&h, 201),
                "release {ms} ms ago: after the grace (stored release 200 ms old) the next tick must tile window 201, got untiled (strips {:?})",
                strip_ids(&h, &key_mon0())
            );
        } else {
            assert_ne!(
                h.rect(101),
                before,
                "release {ms} ms ago, window 201 tiled: neighbour 101 must reflow, expected a rect other than {before:?}, got {:?}",
                h.rect(101)
            );
        }
        assert_clean_layout(&h, &[101, 201], &format!("release {ms} ms ago"));
        h.stop_clean();
    }
}

/// A stuck button (never released) keeps the torn window unmanaged for as long as it is down, and
/// neither `scan()` nor the 1 s refresh poll may tile it: the neighbour does not reflow, the window
/// stays at its carried rect, and the state snapshot lists no tile for it. The same holds for a
/// window held only by the release grace. Once the button is up and the grace has passed, a tick
/// tiles the window.
///
/// Not covered here: the 15 s `HELD_BIRTH_MAX` cap. `Engine::held_births` is private to
/// `daemon.rs` and no test accessor exists, so the stored instant cannot be moved into the past
/// and waiting 15 s of wall-clock time would break the determinism rule.
#[test]
fn a_stuck_button_keeps_the_torn_window_untiled_and_scan_and_the_refresh_poll_never_tile_it() {
    // (a) Button still down: scan() and the forced 1 s poll (expire_timers_for_test) leave it held.
    {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        press_button(&mut h);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        add_window(&mut h, 201, TORN);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 201));
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "stuck button: window 201 born under the held button must not be tiled, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        for round in 0..3 {
            h.engine.scan();
            h.settle_quiet();
            assert!(
                !tiled(&h, 201),
                "stuck button round {round}: scan() must not tile the held window 201, strips {:?}",
                strip_ids(&h, &key_mon0())
            );
            h.engine.expire_timers_for_test();
            h.engine.tick().unwrap();
            h.settle_quiet();
            assert!(
                !tiled(&h, 201),
                "stuck button round {round}: the 1 s refresh poll (tick after expire_timers_for_test) must not tile the held window 201, strips {:?}",
                strip_ids(&h, &key_mon0())
            );
            assert_eq!(
                h.rect(101),
                before,
                "stuck button round {round}: neighbour 101 must not reflow while 201 is held, expected {before:?}, got {:?}",
                h.rect(101)
            );
            assert_eq!(
                h.rect(201),
                TORN,
                "stuck button round {round}: held window 201 must stay at {TORN:?}, got {:?}",
                h.rect(201)
            );
            assert!(
                !state_tile_ids(&h).contains(&201),
                "stuck button round {round}: unmanaged window 201 must not be listed as a tile, state tiles {:?}",
                state_tile_ids(&h)
            );
        }
        release_with_drop(&mut h, 201);
        h.engine.tick().unwrap();
        h.settle();
        assert!(
            tiled(&h, 201),
            "stuck button released: window 201 must be tiled after the button came up and the grace passed, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_clean_layout(&h, &[101, 201], "stuck button released");
        h.stop_clean();
    }
    // (b) Button already up, window held only by the release grace: scan() must not tile it either.
    {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(40));
        add_window(&mut h, 201, TORN);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "grace hold: window 201 born 40 ms after the release must be held, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        h.engine.scan();
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "grace hold: scan() must not tile a window held by the release grace, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_eq!(
            h.rect(101),
            before,
            "grace hold: neighbour 101 must not reflow, expected {before:?}, got {:?}",
            h.rect(101)
        );
        // Force the 1 s poll while the release is still inside the grace.
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(40));
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "grace hold: the 1 s refresh poll inside the grace must keep window 201 held, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
        h.engine.tick().unwrap();
        h.settle();
        assert!(
            tiled(&h, 201),
            "grace hold: after the grace a tick must tile window 201, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_clean_layout(&h, &[101, 201], "grace hold released");
        h.stop_clean();
    }
}

/// Two or three torn-off windows appearing one after another under the held button are all held
/// (each keeps its carried rect, the neighbour does not reflow), and after the release and one
/// tick all of them are tiled together with the neighbour: none lost, no overlap, every tile
/// inside the work area.
#[test]
fn two_or_three_torn_windows_at_once_are_all_held_then_tiled_together() {
    for (count, ids) in [(2usize, vec![201isize, 202]), (3, vec![201, 202, 203])] {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        press_button(&mut h);
        let rects: Vec<Rect> = ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let r = Rect {
                    x: 38 + 40 * i as i32,
                    y: 58 + 30 * i as i32,
                    w: 700,
                    h: 500,
                };
                cursor_at(&mut h, inside(r).0, inside(r).1);
                add_window(&mut h, id, r);
                h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
                h.settle_quiet();
                r
            })
            .collect();
        for (i, (&id, &r)) in ids.iter().zip(rects.iter()).enumerate() {
            assert!(
                !tiled(&h, id),
                "{count} torn windows, window {i} (id {id}) born under the held button: must be held, got tiled (strips {:?})",
                strip_ids(&h, &key_mon0())
            );
            assert_eq!(
                h.rect(id),
                r,
                "{count} torn windows, window {i} (id {id}) held: must stay at its carried rect {r:?}, got {:?}",
                h.rect(id)
            );
        }
        assert_eq!(
            h.rect(101),
            before,
            "{count} torn windows held: neighbour 101 must not reflow, expected {before:?}, got {:?}",
            h.rect(101)
        );
        release_button(&mut h);
        for &id in &ids {
            h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
        }
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
        h.engine.tick().unwrap();
        h.settle();
        let mut live = vec![101isize];
        live.extend(&ids);
        for &id in &ids {
            assert!(
                tiled(&h, id),
                "{count} torn windows released: window {id} must be tiled after the release, strips {:?}",
                strip_ids(&h, &key_mon0())
            );
        }
        assert_clean_layout(&h, &live, &format!("{count} torn windows released"));
        h.stop_clean();
    }
}

/// A torn window that is destroyed before the button comes up leaves no ghost tile and no stale
/// held entry: after the release and a tick nothing is tiled for it, the state snapshot lists no
/// such tile and the neighbour keeps its rect. A new window that reuses the same id under a held
/// button is then held again as a fresh birth and tiled only after the release.
#[test]
fn a_torn_window_destroyed_before_the_release_leaves_no_ghost_tile_or_held_entry() {
    let mut h = tearoff_rig(note_cfg());
    let key = key_mon0();
    let before = h.rect(101);
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "destroy case: torn window 201 must be held while the button is down, got tiled (strips {:?})",
        strip_ids(&h, &key)
    );
    // The window is closed (destroyed) while the user still holds the button.
    h.desktop.0.lock().unwrap().windows.remove(&201);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 201));
    h.settle_quiet();
    release_with_drop(&mut h, 201);
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        !strip_ids(&h, &key).contains(&201),
        "destroy case: destroyed window 201 must not leave a ghost tile, strip columns {:?}",
        strip_ids(&h, &key)
    );
    assert!(
        !state_tile_ids(&h).contains(&201),
        "destroy case: the state snapshot must not list destroyed window 201 as a tile, got {:?}",
        state_tile_ids(&h)
    );
    assert_eq!(
        h.rect(101),
        before,
        "destroy case: neighbour 101 must keep its settled rect {before:?}, got {:?}",
        h.rect(101)
    );
    assert_clean_layout(&h, &[101], "destroy case after release");
    // The same id appears again under the held button: a fresh held birth, not a stale entry.
    press_button(&mut h);
    let again = Rect {
        x: 120,
        y: 90,
        w: 800,
        h: 600,
    };
    cursor_at(&mut h, inside(again).0, inside(again).1);
    add_window(&mut h, 201, again);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "destroy case, id 201 reused under the held button: must be held as a fresh birth, got tiled at once (strips {:?})",
        strip_ids(&h, &key)
    );
    assert_eq!(
        h.rect(101),
        before,
        "destroy case, id 201 reused and held: neighbour 101 must not reflow, expected {before:?}, got {:?}",
        h.rect(101)
    );
    release_with_drop(&mut h, 201);
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        tiled(&h, 201),
        "destroy case, id 201 reused: must be tiled after the release, strips {:?}",
        strip_ids(&h, &key)
    );
    assert_clean_layout(&h, &[101, 201], "destroy case reused id after release");
    h.stop_clean();
}

/// A torn window that is hidden before the release leaves no ghost tile and no stale held entry:
/// after the release and a tick nothing is tiled for it, the state snapshot lists no tile and the
/// neighbour keeps its rect. Shown again with the button up (and no move loop) the next SHOW
/// tiles it at once, so the window is not stuck in a held state.
#[test]
fn a_torn_window_hidden_before_the_release_leaves_no_ghost_tile_or_held_entry() {
    let mut h = tearoff_rig(note_cfg());
    let key = key_mon0();
    let before = h.rect(101);
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "hidden case: torn window 201 must be held while the button is down, got tiled (strips {:?})",
        strip_ids(&h, &key)
    );
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 201));
    h.settle_quiet();
    release_with_drop(&mut h, 201);
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        !tiled(&h, 201),
        "hidden case: a hidden window must not become a ghost tile after the release, strips {:?}",
        strip_ids(&h, &key)
    );
    assert!(
        !state_tile_ids(&h).contains(&201),
        "hidden case: the state snapshot must not list hidden window 201 as a tile, got {:?}",
        state_tile_ids(&h)
    );
    assert_eq!(
        h.rect(101),
        before,
        "hidden case: neighbour 101 must keep its settled rect {before:?}, got {:?}",
        h.rect(101)
    );
    // Shown again with the button up and no move loop: managed at once.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .visible = true;
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle();
    assert!(
        tiled(&h, 201),
        "hidden case: after the release, showing window 201 again must tile it at once, strips {:?}",
        strip_ids(&h, &key)
    );
    assert_clean_layout(&h, &[101, 201], "hidden case after re-show");
    h.stop_clean();
}

/// A torn-off tab window that appears on the second monitor (cursor inside it there) is held on
/// that monitor: the primary neighbour does not reflow, and after the release the window is tiled
/// in the second monitor's strip inside that monitor's work area while the primary tile keeps its
/// rect.
#[test]
fn a_torn_window_dropped_on_the_second_monitor_is_tiled_there() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    let m1 = (1u128, String::from("MON1"));
    let torn = Rect {
        x: 2200,
        y: 200,
        w: 800,
        h: 600,
    };
    let before = h.rect(101);
    press_button(&mut h);
    cursor_at(&mut h, inside(torn).0, inside(torn).1);
    add_window(&mut h, 201, torn);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "second monitor: torn window 201 on MON1 must be held while the button is down, got tiled (MON1 columns {:?}, MON0 columns {:?})",
        strip_ids(&h, &m1),
        strip_ids(&h, &key_mon0())
    );
    assert_eq!(
        h.rect(101),
        before,
        "second monitor: neighbour 101 on MON0 must not reflow while 201 is held, expected {before:?}, got {:?}",
        h.rect(101)
    );
    assert_eq!(
        h.rect(201),
        torn,
        "second monitor: held window 201 must stay at {torn:?}, got {:?}",
        h.rect(201)
    );
    release_button(&mut h);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        h.engine
            .strips
            .get(&m1)
            .is_some_and(|s| s.locate(201).is_some()),
        "second monitor: window 201 must be tiled in MON1's strip after the release, MON1 columns {:?}, MON0 columns {:?}",
        strip_ids(&h, &m1),
        strip_ids(&h, &key_mon0())
    );
    assert_eq!(
        h.rect(101),
        before,
        "second monitor: MON0's tile 101 must keep its rect {before:?} after 201 is tiled on MON1, got {:?}",
        h.rect(101)
    );
    let work = Rect {
        x: 1920,
        y: 0,
        w: 2560,
        h: 1392,
    };
    let r = h.rect(201);
    assert!(
        r.x >= work.x
            && r.y >= work.y
            && r.x + r.w <= work.x + work.w
            && r.y + r.h <= work.y + work.h,
        "second monitor: tile 201 rect {r:?} must lie inside MON1 work area {work:?}"
    );
    assert_clean_layout(&h, &[101, 201], "second monitor after release");
    h.stop_clean();
}

/// A torn-off tab window carried to the portrait monitor (index 2, left of the primary) is held
/// there (neither the primary tile nor the portrait tile reflows) and, after the release, tiled
/// in the portrait strip: both tiles span the full portrait work width and stack vertically
/// without overlap.
#[test]
fn a_torn_window_carried_to_the_portrait_monitor_is_tiled_vertically() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            301,
            Rect {
                x: -1300,
                y: 100,
                w: 900,
                h: 400,
            },
        ));
        sim.foreground = 101;
    });
    let key2 = (1u128, String::from("MON2"));
    let torn = Rect {
        x: -1300,
        y: 900,
        w: 900,
        h: 600,
    };
    let before101 = h.rect(101);
    let before301 = h.rect(301);
    press_button(&mut h);
    cursor_at(&mut h, inside(torn).0, inside(torn).1);
    add_window(&mut h, 201, torn);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "portrait: torn window 201 on MON2 must be held while the button is down, got tiled (MON2 columns {:?})",
        strip_ids(&h, &key2)
    );
    assert_eq!(
        h.rect(301),
        before301,
        "portrait: MON2's tile 301 must not reflow while 201 is held, expected {before301:?}, got {:?}",
        h.rect(301)
    );
    assert_eq!(
        h.rect(101),
        before101,
        "portrait: MON0's tile 101 must not reflow while 201 is held, expected {before101:?}, got {:?}",
        h.rect(101)
    );
    release_button(&mut h);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        h.engine
            .strips
            .get(&key2)
            .is_some_and(|s| s.locate(201).is_some()),
        "portrait: window 201 must be tiled in MON2's strip after the release, MON2 columns {:?}",
        strip_ids(&h, &key2)
    );
    let work = Rect {
        x: -1440,
        y: 0,
        w: 1440,
        h: 2512,
    };
    for id in [301isize, 201] {
        let r = h.rect(id);
        assert_eq!(
            r.x, work.x,
            "portrait: tile {id} must start at the portrait work left edge {}, got {r:?}",
            work.x
        );
        assert_eq!(
            r.w, work.w,
            "portrait: tile {id} must span the portrait work width {}, got {r:?}",
            work.w
        );
        assert!(
            r.y >= work.y && r.y + r.h <= work.y + work.h,
            "portrait: tile {id} rect {r:?} must lie inside the portrait work area {work:?}"
        );
    }
    let (r301, r201) = (h.rect(301), h.rect(201));
    assert!(
        r301.y + r301.h <= r201.y || r201.y + r201.h <= r301.y,
        "portrait: tiles 301 {r301:?} and 201 {r201:?} must stack vertically without overlap"
    );
    assert_eq!(
        h.rect(101),
        before101,
        "portrait: MON0's tile 101 must keep its rect {before101:?} after 201 lands on MON2, got {:?}",
        h.rect(101)
    );
    assert_clean_layout(&h, &[101, 301, 201], "portrait after release");
    h.stop_clean();
}

/// Chrome can show the torn-off window a few milliseconds after the button went up and start its
/// move loop a millisecond later. Born inside the 150 ms release grace under the cursor, the
/// window is held; the hold continues after the grace has passed because its move loop is still
/// running, and the user moving it during that loop leaves it untouched by Planor. The drop
/// (MOVESIZEEND with the move loop over) and one tick tile it.
#[test]
fn a_torn_window_whose_move_loop_still_runs_when_the_button_is_up_stays_held() {
    let mut h = tearoff_rig(note_cfg());
    let key = key_mon0();
    let before = h.rect(101);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    // The button went up 40 ms ago (inside the grace); the window appears under the cursor.
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(40));
    add_window(&mut h, 201, TORN);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .in_movesize = Some(true);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 201));
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "born in the grace under the cursor: window 201 must be held, got tiled (strips {:?})",
        strip_ids(&h, &key)
    );
    assert_eq!(
        h.rect(101),
        before,
        "born in the grace: neighbour 101 must not reflow, expected {before:?}, got {:?}",
        h.rect(101)
    );
    // The grace is long over (the stored release is 500 ms old) but the move loop still runs.
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    for round in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "move loop running, round {round}: window 201 must stay held after the grace, got tiled (strips {:?})",
            strip_ids(&h, &key)
        );
        assert_eq!(
            h.rect(101),
            before,
            "move loop running, round {round}: neighbour 101 must not reflow, expected {before:?}, got {:?}",
            h.rect(101)
        );
        assert_eq!(
            h.rect(201),
            TORN,
            "move loop running, round {round}: window 201 must stay at {TORN:?}, got {:?}",
            h.rect(201)
        );
    }
    // The user carries the window somewhere else: Planor does not move or tile it.
    let moved = Rect {
        x: 300,
        y: 200,
        w: 1000,
        h: 700,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&201).unwrap().rect = moved;
        g.cursor = inside(moved);
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 201));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "carried window 201 with a running move loop: must stay untiled, got tiled (strips {:?})",
        strip_ids(&h, &key)
    );
    assert_eq!(
        h.rect(201),
        moved,
        "carried window 201 with a running move loop: Planor must not move it, expected {moved:?}, got {:?}",
        h.rect(201)
    );
    // Drop: the move loop ends while the button is up: the next tick tiles it.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .in_movesize = Some(false);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        tiled(&h, 201),
        "after MOVESIZEEND: window 201 must be tiled on the next tick, strips {:?}",
        strip_ids(&h, &key)
    );
    assert_clean_layout(&h, &[101, 201], "move loop ended");
    h.stop_clean();
}

/// A window that appears while the button is down but with the cursor OUTSIDE its frame is not
/// being carried at the cursor: with no move loop it is tiled at once and the neighbour reflows.
/// Only when its thread is in the move/size loop is it a carried window, and then it is held
/// until the move loop ends.
#[test]
fn a_window_born_with_the_button_held_outside_its_frame_is_tiled_at_once() {
    let torn = Rect {
        x: 700,
        y: 300,
        w: 600,
        h: 500,
    };
    // (a) No move loop: cursor far outside the new window.
    {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        press_button(&mut h);
        cursor_at(&mut h, 100, 100);
        assert!(
            !(100 >= torn.x && 100 < torn.x + torn.w && 100 >= torn.y && 100 < torn.y + torn.h),
            "precondition: cursor (100,100) must be outside the new window frame {torn:?}"
        );
        add_window(&mut h, 201, torn);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.settle();
        assert!(
            tiled(&h, 201),
            "cursor outside window {torn:?}, button held, no move loop: window 201 must be tiled at once, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_ne!(
            h.rect(101),
            before,
            "cursor outside the new window: neighbour 101 must reflow for the tiled window 201, expected a rect other than {before:?}, got {:?}",
            h.rect(101)
        );
        assert_clean_layout(&h, &[101, 201], "cursor outside, no move loop");
        h.stop_clean();
    }
    // (b) Move loop running: the window is carried although the cursor is outside its frame.
    {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        press_button(&mut h);
        cursor_at(&mut h, 100, 100);
        add_window(&mut h, 201, torn);
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&201)
            .unwrap()
            .in_movesize = Some(true);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 201));
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "cursor outside window {torn:?} but its move loop is running: window 201 must be held, got tiled (strips {:?})",
            strip_ids(&h, &key_mon0())
        );
        assert_eq!(
            h.rect(101),
            before,
            "cursor outside, move loop running: neighbour 101 must not reflow, expected {before:?}, got {:?}",
            h.rect(101)
        );
        release_button(&mut h);
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&201)
            .unwrap()
            .in_movesize = Some(false);
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
        h.engine.tick().unwrap();
        h.settle();
        assert!(
            tiled(&h, 201),
            "cursor outside, move loop ended: window 201 must be tiled after the release, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_clean_layout(&h, &[101, 201], "cursor outside, move loop ended");
        h.stop_clean();
    }
}

/// A four-finger pad drag is carrying a window. A window that appears under the primary button
/// with the cursor inside it while the pad drag is active is not a mouse tear-off, so `pad` keeps
/// it out of the held set and it is managed at once (it becomes a tile of the strip).
#[test]
fn a_torn_window_while_a_pad_drag_is_active_is_not_held() {
    let mut h = tearoff_rig(note_cfg());
    let key = key_mon0();
    focus(&mut h, 101);
    // Start a 4-finger pad drag: contacts move past the dead zone.
    h.engine.event(Event::Contacts(vec![(200., 200.); 4]));
    h.engine.event(Event::Contacts(vec![(225., 200.); 4]));
    h.settle_quiet();
    assert!(
        h.engine.pad.is_some(),
        "pad drag precondition: a 4-finger swipe must start a pad drag, pad is None"
    );
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.pad_drag),
        "pad drag precondition: the drag session must be a pad drag, got {:?}",
        h.engine.drag.as_ref().map(|d| d.pad_drag)
    );
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 201));
    h.settle_quiet();
    assert!(
        tiled(&h, 201),
        "pad drag active, button held, cursor inside window {TORN:?}: a pad drag is not a mouse tear-off, expected window 201 to be managed at once, strips {:?}",
        strip_ids(&h, &key)
    );
    // Lift the fingers: the pad drag ends and the layout settles.
    release_button(&mut h);
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(
        tiled(&h, 201),
        "after the pad drag lifted: window 201 must stay tiled, strips {:?}",
        strip_ids(&h, &key)
    );
    assert_clean_layout(&h, &[101, 201], "pad drag active then lifted");
    h.stop_clean();
}

/// A window that is not eligible for tiling (a tool window, a window owned by another window, a
/// cloaked window) is never held by the button and never managed, before or after the release:
/// the neighbour does not reflow, the window keeps its own rect and the state snapshot lists no
/// tile for it.
#[test]
fn an_ineligible_window_under_the_held_button_is_neither_held_nor_managed() {
    type Mutation = fn(&mut SimWindow);
    let cases: [(&str, Mutation); 3] = [
        ("tool window", |w| w.toolwindow = true),
        ("owned window", |w| w.owner = 101),
        ("cloaked window", |w| w.cloaked = true),
    ];
    for (label, mutate) in cases {
        let mut h = tearoff_rig(note_cfg());
        let key = key_mon0();
        let before = h.rect(101);
        press_button(&mut h);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        let mut w = SimWindow::new(201, TORN);
        mutate(&mut w);
        h.desktop.0.lock().unwrap().add_window(w);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.settle();
        assert!(
            !tiled(&h, 201),
            "{label}: an ineligible window under the held button must not be tiled, strips {:?}",
            strip_ids(&h, &key)
        );
        assert_eq!(
            h.rect(101),
            before,
            "{label}: neighbour 101 must not reflow for an ineligible window, expected {before:?}, got {:?}",
            h.rect(101)
        );
        release_button(&mut h);
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
        h.engine.tick().unwrap();
        h.settle();
        assert!(
            !tiled(&h, 201),
            "{label}: an ineligible window must stay unmanaged after the release, strips {:?}",
            strip_ids(&h, &key)
        );
        assert_eq!(
            h.rect(201),
            TORN,
            "{label}: the ineligible window must keep its own rect {TORN:?}, got {:?}",
            h.rect(201)
        );
        assert_eq!(
            h.rect(101),
            before,
            "{label}: neighbour 101 must still be alone in the strip with rect {before:?}, got {:?}",
            h.rect(101)
        );
        assert!(
            !state_tile_ids(&h).contains(&201),
            "{label}: the state snapshot must not list the ineligible window 201, got {:?}",
            state_tile_ids(&h)
        );
        assert_clean_layout(&h, &[101], &format!("{label} released"));
        h.stop_clean();
    }
}

/// A torn-off window is held while one of its neighbours closes: the close reflows the remaining
/// neighbour at once, the held window stays where the user carries it, and the release tiles it
/// beside the surviving neighbour with focus on the released window: no overlap, nothing lost.
#[test]
fn a_held_window_and_a_neighbour_that_closes_meanwhile() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 100,
                y: 100,
                w: 900,
                h: 700,
            },
        ));
        sim.foreground = 101;
    });
    let key = key_mon0();
    assert!(
        tiled(&h, 101) && tiled(&h, 102),
        "precondition: both neighbours 101 and 102 must be tiled, strips {:?}",
        strip_ids(&h, &key)
    );
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "held window 201 must not be tiled while the button is down, strips {:?}",
        strip_ids(&h, &key)
    );
    // Neighbour 102 closes while the torn window is still held.
    let before101 = h.rect(101);
    h.desktop.0.lock().unwrap().windows.remove(&102);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();
    assert!(
        !tiled(&h, 102),
        "closed neighbour 102 must be gone from the strip, strips {:?}",
        strip_ids(&h, &key)
    );
    assert!(
        !tiled(&h, 201),
        "window 201 must still be held while the button is down after 102 closed, strips {:?}",
        strip_ids(&h, &key)
    );
    assert_ne!(
        h.rect(101),
        before101,
        "the surviving neighbour 101 must take the freed space when 102 closes, expected a rect other than {before101:?}, got {:?}",
        h.rect(101)
    );
    assert_eq!(
        h.rect(201),
        TORN,
        "held window 201 must keep its carried rect {TORN:?} while 102 closes, got {:?}",
        h.rect(201)
    );
    release_button(&mut h);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h.engine.tick().unwrap();
    h.settle();
    assert_eq!(
        strip_ids(&h, &key),
        vec![101, 201],
        "after the release: the strip must hold 101 and 201 in that order (201 opens right of the focused 101), got {:?}",
        strip_ids(&h, &key)
    );
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(201),
        "after the release: the strip focus must be on the released torn window 201, got {:?}",
        h.engine.strips[&key].active()
    );
    assert_clean_layout(&h, &[101, 201], "held window and closing neighbour");
    h.stop_clean();
}

/// FAST and SLOW versions of the same tear-off reach the same final layout. "slow" settles after
/// every single event, "normal" settles after each user action, "fast" sends every event back to
/// back and settles once at the end, and "interrupted" sends the button-up and the drop while the
/// scene the engine already ticked is still unrendered (after `engine.tick`, before `settle`).
/// All four end with the same tile rectangles and the same column order.
#[test]
fn fast_and_slow_torn_tab_release_converge_to_the_same_layout() {
    let mut outcomes: Vec<(&str, Rect, Rect, Vec<isize>)> = Vec::new();
    for (speed, timing) in [
        ("slow", 0u8),
        ("normal", 1),
        ("fast", 2),
        ("interrupted", 3),
    ] {
        let mut h = tearoff_rig(note_cfg());
        let before = h.rect(101);
        // Button down; the torn window appears under the cursor and starts its move loop.
        press_button(&mut h);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        add_window(&mut h, 201, TORN);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        if timing == 0 {
            h.settle();
        } else if timing == 1 {
            h.settle_quiet();
        }
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&201)
            .unwrap()
            .in_movesize = Some(true);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 201));
        if timing <= 1 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        // The user carries the window to a new place.
        let carried = Rect {
            x: 260,
            y: 160,
            w: 900,
            h: 650,
        };
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&201).unwrap().rect = carried;
            g.cursor = inside(carried);
        }
        h.engine
            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 201));
        if timing <= 1 {
            h.settle_quiet();
        }
        if timing <= 1 {
            // Still held: the button is down and the move loop runs.
            h.engine.tick().unwrap();
            h.settle_quiet();
            release_with_drop(&mut h, 201);
            if timing == 1 {
                h.settle_quiet();
            }
            h.engine.tick().unwrap();
        } else if timing == 2 {
            // Fast: release, drop and one tick back to back, no settle in between.
            release_with_drop(&mut h, 201);
            h.engine.tick().unwrap();
        } else {
            // Interrupted: the engine ticks (which releases the held birth) and the button-up and
            // the drop arrive before that scene was settled.
            h.engine.tick().unwrap();
            release_with_drop(&mut h, 201);
            h.engine.tick().unwrap();
        }
        h.settle();
        assert!(
            tiled(&h, 201),
            "{speed}: torn window 201 must be tiled after the release, strips {:?}",
            strip_ids(&h, &key_mon0())
        );
        assert_ne!(
            h.rect(101),
            before,
            "{speed}: neighbour 101 must reflow for the tiled torn window, expected a rect other than {before:?}, got {:?}",
            h.rect(101)
        );
        assert_clean_layout(&h, &[101, 201], speed);
        let order = strip_ids(&h, &key_mon0());
        outcomes.push((speed, h.rect(101), h.rect(201), order));
        h.stop_clean();
    }
    let (base_speed, r101, r201, order) = outcomes[0].clone();
    for (speed, a, b, o) in &outcomes[1..] {
        assert_eq!(
            *a, r101,
            "{speed} vs {base_speed}: tile 101 must end on the same rect, expected {r101:?}, got {a:?}"
        );
        assert_eq!(
            *b, r201,
            "{speed} vs {base_speed}: tile 201 must end on the same rect, expected {r201:?}, got {b:?}"
        );
        assert_eq!(
            *o, order,
            "{speed} vs {base_speed}: the column order must be the same, expected {order:?}, got {o:?}"
        );
    }
    assert_eq!(
        order,
        vec![101, 201],
        "converged layout: expected 101 then 201 (201 opens right of the focused 101), got {order:?}"
    );
}

/// Tear-off with the open animation ON, with Windows' reduced motion (animation effects off) and
/// with animations disabled in the config: in every mode the torn window is not animated, moved or
/// parked while the button is held (no Open sprite, neighbour unchanged), and after the release
/// all three modes tile it into the SAME final rectangles. With the animation ON the release
/// draws exactly one Open sprite for the torn window; with reduced motion or animations off no
/// sprite is drawn.
#[test]
fn tearoff_with_the_open_animation_on_off_and_reduced_motion_reaches_the_same_layout() {
    let mut results: Vec<(&str, Rect, Rect)> = Vec::new();
    for (label, anim_enabled, os_animations) in [
        ("animation on", true, true),
        ("reduced motion (Windows animations off)", true, false),
        ("animation disabled in the config", false, true),
    ] {
        let mut cfg = note_cfg();
        cfg["animation"]["enabled"] = toml::Value::Boolean(anim_enabled);
        cfg["animation"]["native_replacement"] = toml::Value::Boolean(true);
        let mut h = SimHarness::with_setup(primary_only_rig(), cfg, move |sim| {
            sim.os_animations = os_animations;
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 1900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let key = key_mon0();
        let before = h.rect(101);
        let scenes_held = h.desktop.0.lock().unwrap().scenes.len();
        press_button(&mut h);
        cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
        add_window(&mut h, 201, TORN);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
        h.settle_quiet();
        assert!(
            !tiled(&h, 201),
            "{label}: torn window 201 must be held while the button is down, got tiled (strips {:?})",
            strip_ids(&h, &key)
        );
        assert_eq!(
            h.rect(101),
            before,
            "{label}: neighbour 101 must not reflow or slide while 201 is held, expected {before:?}, got {:?}",
            h.rect(101)
        );
        assert_eq!(
            h.rect(201),
            TORN,
            "{label}: held window 201 must stay at {TORN:?} (not parked for an open animation), got {:?}",
            h.rect(201)
        );
        let held_sprites = sprites_for(&h, scenes_held, 201);
        assert!(
            held_sprites.is_empty(),
            "{label}: no open sprite may be drawn for the held torn window 201, got {held_sprites:?}"
        );
        let scenes_release = h.desktop.0.lock().unwrap().scenes.len();
        release_button(&mut h);
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 201));
        h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
        h.engine.tick().unwrap();
        h.settle();
        assert!(
            tiled(&h, 201),
            "{label}: after the release window 201 must be tiled, strips {:?}",
            strip_ids(&h, &key)
        );
        assert_clean_layout(&h, &[101, 201], label);
        assert_eq!(
            h.desktop.0.lock().unwrap().foreground,
            201,
            "{label}: the released torn window must be in the foreground"
        );
        let sprites = sprites_for(&h, scenes_release, 201);
        let expected_sprites = usize::from(label == "animation on");
        assert_eq!(
            sprites.len(),
            expected_sprites,
            "{label}: expected {expected_sprites} Open sprite(s) for the released torn window 201, got {sprites:?}"
        );
        if expected_sprites == 1 {
            assert_eq!(
                sprites[0].effect,
                planor::anim::Effect::Open,
                "{label}: the sprite for the released torn window must be an Open sprite, got {:?}",
                sprites[0]
            );
            assert_eq!(
                sprites[0].from, TORN,
                "{label}: the open slide must start from the dropped rect {TORN:?}, got {:?}",
                sprites[0].from
            );
            assert_eq!(
                sprites[0].underneath, None,
                "{label}: a dropped window starts from its carried rect, not tucked under a neighbour"
            );
        }
        results.push((label, h.rect(101), h.rect(201)));
        h.stop_clean();
    }
    let (base, r101, r201) = results[0];
    for (label, a, b) in &results[1..] {
        assert_eq!(
            *a, r101,
            "{label} vs {base}: tile 101 must end on the same rect, expected {r101:?}, got {a:?}"
        );
        assert_eq!(
            *b, r201,
            "{label} vs {base}: tile 201 must end on the same rect, expected {r201:?}, got {b:?}"
        );
    }
}

/// The daemon learns the button state by polling it (`observe_button` on every event and tick).
/// When the button goes down and up again with no event and no tick in between, the daemon never
/// saw it down, so there is no release edge (`last_button_up` stays `None`) and nothing to hold
/// the window: it is tiled at once, exactly like a window born with the button up.
#[test]
fn no_poll_between_button_down_and_up_tiles_the_window_at_once() {
    let mut h = tearoff_rig(note_cfg());
    let before = h.rect(101);
    assert!(
        h.engine.last_button_up.is_none(),
        "precondition: no button release was observed yet, got {:?}",
        h.engine.last_button_up
    );
    // Button down, window appears, button up: nothing polls the button while it is down.
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    release_button(&mut h);
    assert!(
        h.engine.last_button_up.is_none(),
        "precondition: without a poll `last_button_up` must still be None, got {:?}",
        h.engine.last_button_up
    );
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle();
    assert!(
        tiled(&h, 201),
        "no poll between button down and up: there is no release edge and no held birth to wait for, window 201 must be tiled at once, strips {:?}",
        strip_ids(&h, &key_mon0())
    );
    assert_ne!(
        h.rect(101),
        before,
        "no poll between button down and up: neighbour 101 must reflow for the tiled window 201, expected a rect other than {before:?}, got {:?}",
        h.rect(101)
    );
    assert_clean_layout(&h, &[101, 201], "no poll between button down and up");
    h.stop_clean();
}

/// Win+W 2026-12-16 #7: a torn-off tab window must start its Open animation from the carried
/// frame under the cursor at the drop, not from the source window's rectangle and not from the
/// rect where the window first appeared while the cursor was still carrying it.
#[test]
fn a_torn_tab_that_moves_while_held_opens_from_its_carried_drop_rect_not_the_source_window() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["native_replacement"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, move |sim| {
        sim.os_animations = true;
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    let key = key_mon0();
    let source_rect = h.rect(101);
    press_button(&mut h);
    cursor_at(&mut h, inside(TORN).0, inside(TORN).1);
    add_window(&mut h, 201, TORN);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 201));
    h.settle_quiet();
    assert!(
        !tiled(&h, 201),
        "the torn window stays unmanaged while held"
    );
    // The user carries the window to the drop position; the cursor is inside it at the drop.
    let carried = Rect {
        x: 321,
        y: 159,
        w: 1879,
        h: 1110,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&201).unwrap().rect = carried;
        g.cursor = (421, 181);
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 201));
    h.settle_quiet();
    let scenes_release = h.desktop.0.lock().unwrap().scenes.len();
    release_with_drop(&mut h, 201);
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        tiled(&h, 201),
        "the dropped torn window is tiled, strips {:?}",
        strip_ids(&h, &key)
    );
    let sprites = sprites_for(&h, scenes_release, 201);
    let open = sprites
        .iter()
        .find(|s| s.effect == planor::anim::Effect::Open)
        .unwrap_or_else(|| panic!("expected an Open sprite for 201, got {sprites:?}"));
    assert_eq!(
        open.from, carried,
        "the open sprite starts at the carried frame under the cursor at the drop"
    );
    assert_ne!(
        open.from, source_rect,
        "the open sprite must not start from the source window's rectangle"
    );
    assert_ne!(
        open.from, TORN,
        "the open sprite uses the drop-time carried frame, not the birth frame"
    );
    assert_eq!(open.to, h.rect(201));
    assert_eq!(open.underneath, None);
    assert_clean_layout(&h, &[101, 201], "carried drop rect");
    h.stop_clean();
}
