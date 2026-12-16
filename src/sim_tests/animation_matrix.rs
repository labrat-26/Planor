//! Animation regression matrix (`docs/ANIMATION_TEST_MATRIX.md`): every animation surface and the
//! input/event pathways that trigger it, including per-effect switches, reduced motion, interruptions,
//! multi-monitor geometry, and the testable protections for N-040 (full-screen landing) and N-044
//! (scroll/focus/swipe symmetry and free scroll).
use super::*;

fn key_of(h: &SimHarness, mon: &str) -> (u128, String) {
    (h.engine.desktop.unwrap(), mon.to_string())
}

fn mono(cfg: toml::Value, windows_animations: bool, n: usize) -> SimHarness {
    SimHarness::with_setup(primary_only_rig(), cfg, move |sim| {
        sim.os_animations = windows_animations;
        for i in 0..n {
            sim.add_window(SimWindow::new(
                101 + i as isize,
                Rect {
                    x: 100 + 60 * i as i32,
                    y: 100,
                    w: 700,
                    h: 500,
                },
            ));
        }
        sim.foreground = 101;
    })
}

fn reduced_cfg(scope: Option<&str>, follow: bool) -> toml::Value {
    let mut cfg = anim_cfg();
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["follow_reduced_motion"] = toml::Value::Boolean(follow);
    match scope {
        Some(s) => {
            cfg["animation"]
                .as_table_mut()
                .unwrap()
                .insert("reduced_motion_scope".into(), toml::Value::String(s.into()));
        }
        None => {
            cfg["animation"]
                .as_table_mut()
                .unwrap()
                .remove("reduced_motion_scope");
        }
    }
    cfg
}

fn scenes_since(h: &SimHarness, from: usize) -> Vec<(u64, &'static str, usize)> {
    h.desktop.0.lock().unwrap().scenes[from..]
        .iter()
        .map(|s| (s.duration, s.action, s.sprites.len()))
        .collect()
}

fn minimize(h: &mut SimHarness, id: isize) {
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, id));
    h.settle();
    h.engine.expire_timers_for_test();
    h.engine.close_handoff_fg = None;
}

fn restore(h: &mut SimHarness, id: isize) {
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&id).unwrap().iconic = false;
        g.foreground = id;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, id));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.settle();
}

fn monitor_bounds(h: &SimHarness, name: &str) -> Rect {
    h.engine
        .displays
        .iter()
        .find(|m| m.0 == name)
        .expect("monitor exists")
        .2
}

fn enter_fullscreen(h: &mut SimHarness, id: isize) {
    let key = h.engine.owning(id).expect("window is managed");
    let bounds = monitor_bounds(h, &key.1);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
    h.settle();
}

fn exit_fullscreen(h: &mut SimHarness, id: isize, tile: Rect) {
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).unwrap();
        w.rect = tile;
        w.caption = true;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
    h.settle();
}

/// Drag an inner edge of window `id` +180 px with the mouse (the animated resize pathway). #204:
/// an edge flush with the monitor's outside boundary is not a resize handle, so use the leading
/// edge when the trailing edge is the outer boundary.
fn edge_resize(h: &mut SimHarness, key: &(u128, String), id: isize) {
    let r = h.rect(id);
    let area = h.engine.strips[key].area;
    let horizontal = area.horizontal();
    let flush_trailing = if horizontal {
        r.x + r.w >= area.x + area.w - 2
    } else {
        r.y + r.h >= area.y + area.h - 2
    };
    let (new_rect, cursor) = if flush_trailing {
        if horizontal {
            (
                Rect {
                    x: r.x - 180,
                    y: r.y,
                    w: r.w + 180,
                    h: r.h,
                },
                (r.x - 180, r.y + r.h / 2),
            )
        } else {
            (
                Rect {
                    x: r.x,
                    y: r.y - 180,
                    w: r.w,
                    h: r.h + 180,
                },
                (r.x + r.w / 2, r.y - 180),
            )
        }
    } else if horizontal {
        (
            Rect {
                x: r.x,
                y: r.y,
                w: r.w + 180,
                h: r.h,
            },
            (r.x + r.w + 180, r.y + r.h / 2),
        )
    } else {
        (
            Rect {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h + 180,
            },
            (r.x + r.w / 2, r.y + r.h + 180),
        )
    };
    let col = h.engine.strips[key].locate(id).expect("window tiled").0;
    let before_len = h.engine.strips[key].columns[col].length;
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&id).unwrap().rect = new_rect;
        g.cursor = cursor;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
    assert_ne!(
        h.engine.strips[key].columns[col].length, before_len,
        "precondition: dragging an inner edge resized column {col}"
    );
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

fn rects_in(b: Rect) -> bool {
    b.w > 0 && b.h > 0
}

// ---- per-effect switches (`[animation] open_close, minimize, fullscreen, scroll, resize, drag_reflow, stack_switch`) ----

#[test]
fn open_close_switch_does_not_disable_minimize_restore_or_fullscreen() {
    let mut cfg = anim_cfg();
    cfg["animation"]["open_close"] = toml::Value::Boolean(false);
    let mut h = mono(cfg, true, 2);

    // New window: no Open sprite, instant open_close scene.
    let before = scene_count(&h);
    open_window(&mut h, 110);
    assert!(
        sprites_since(&h, before)
            .iter()
            .all(|sp| !matches!(sp.effect, planor::anim::Effect::Open)),
        "open_close=false must not draw an Open sprite: {:?}",
        sprites_since(&h, before)
    );
    assert!(
        scenes_since(&h, before)
            .iter()
            .filter(|s| s.1 == "open_close")
            .all(|s| s.0 == 0),
        "open_close=false must place an open at once: {:?}",
        scenes_since(&h, before)
    );

    // Minimize and restore keep their own switch and stay animated even with open_close off.
    focus(&mut h, 102);
    h.settle();
    let before = scene_count(&h);
    minimize(&mut h, 101);
    let min = sprites_since(&h, before);
    assert!(
        min.iter()
            .any(|sp| sp.id == 101 && sp.effect == planor::anim::Effect::Minimize),
        "open_close=false must not disable the Minimize sprite: {min:?}"
    );
    assert!(
        scenes_since(&h, before)
            .iter()
            .any(|s| s.1 == "minimize" && s.0 > 0),
        "minimize scene must be tagged `minimize` and animated: {:?}",
        scenes_since(&h, before)
    );
    let before = scene_count(&h);
    restore(&mut h, 101);
    let res = sprites_since(&h, before);
    assert!(
        res.iter()
            .any(|sp| sp.id == 101 && sp.effect == planor::anim::Effect::Restore),
        "open_close=false must not disable the Restore sprite: {res:?}"
    );
    assert!(
        scenes_since(&h, before)
            .iter()
            .any(|s| s.1 == "minimize" && s.0 > 0),
        "restore scene must be tagged `minimize` and animated: {:?}",
        scenes_since(&h, before)
    );

    // Full screen keeps its own switch too.
    focus(&mut h, 102);
    h.settle();
    let before = scene_count(&h);
    enter_fullscreen(&mut h, 102);
    assert!(
        sprites_since(&h, before)
            .iter()
            .any(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::FullscreenEnter),
        "open_close=false must not disable FullscreenEnter: {:?}",
        sprites_since(&h, before)
    );

    // Close is still gated by open_close.
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&110)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 110));
    h.settle();
    assert!(
        sprites_since(&h, before)
            .iter()
            .all(|sp| sp.effect != planor::anim::Effect::Close),
        "open_close=false must not draw a Close sprite: {:?}",
        sprites_since(&h, before)
    );
    h.stop_clean();
}

#[test]
fn minimize_switch_disables_only_minimize_and_restore() {
    let mut cfg = anim_cfg();
    cfg["animation"]["minimize"] = toml::Value::Boolean(false);
    let mut h = mono(cfg, true, 2);
    h.desktop.0.lock().unwrap().transitions_disabled.clear();
    h.desktop.0.lock().unwrap().global_animations_disabled = false;
    h.desktop.0.lock().unwrap().os_animations = true;

    focus(&mut h, 102);
    h.settle();
    let before = scene_count(&h);
    minimize(&mut h, 101);
    assert!(
        sprites_since(&h, before)
            .iter()
            .all(|sp| !matches!(sp.effect, planor::anim::Effect::Minimize)),
        "minimize=false must not draw a Minimize sprite: {:?}",
        sprites_since(&h, before)
    );
    assert!(
        scenes_since(&h, before)
            .iter()
            .filter(|s| s.1 == "minimize")
            .all(|s| s.0 == 0),
        "minimize=false must place the minimize at once: {:?}",
        scenes_since(&h, before)
    );
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .transitions_disabled
            .contains(&101),
        "minimize=false must leave the window's native animation alone"
    );
    let before = scene_count(&h);
    restore(&mut h, 101);
    assert!(
        sprites_since(&h, before)
            .iter()
            .all(|sp| !matches!(sp.effect, planor::anim::Effect::Restore)),
        "minimize=false must not draw a Restore sprite: {:?}",
        sprites_since(&h, before)
    );
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .transitions_disabled
            .contains(&101),
        "minimize=false must leave the restore's native animation alone"
    );

    // Open, full screen and close keep their own switches.
    let before = scene_count(&h);
    open_window(&mut h, 110);
    assert!(
        sprites_since(&h, before)
            .iter()
            .any(|sp| sp.id == 110 && sp.effect == planor::anim::Effect::Open),
        "open_close must still animate with minimize=false: {:?}",
        sprites_since(&h, before)
    );
    focus(&mut h, 102);
    h.settle();
    let before = scene_count(&h);
    enter_fullscreen(&mut h, 102);
    assert!(
        sprites_since(&h, before)
            .iter()
            .any(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::FullscreenEnter),
        "fullscreen must still animate with minimize=false: {:?}",
        sprites_since(&h, before)
    );
    h.stop_clean();
}

#[test]
fn fullscreen_switch_disables_fullscreen_and_preempted_maximize() {
    let mut cfg = anim_cfg();
    cfg["animation"]["fullscreen"] = toml::Value::Boolean(false);
    let mut h = mono(cfg, true, 2);
    // Clear what the setup scan suppressed, so we can assert nothing new is suppressed.
    h.desktop.0.lock().unwrap().transitions_disabled.clear();

    focus(&mut h, 102);
    h.settle();
    let key = key_of(&h, "MON0");
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    let tile = last_tile_rect(&h, 102);
    assert!(
        tile.w < work.w,
        "precondition: 102 is a normal half-width tile"
    );

    // Pre-empted user maximize trigger (maximize button / title-bar double-click / Win+Up).
    let before = scene_count(&h);
    h.engine.event(Event::Maximize(102));
    h.settle();
    assert_eq!(
        last_tile_rect(&h, 102).w,
        work.w,
        "the pre-empted maximize still fills the column"
    );
    assert_eq!(
        last_tile_rect(&h, 102).h,
        work.h,
        "the maximized column fills the work area"
    );
    assert!(
        sprites_since(&h, before).iter().all(|sp| !matches!(
            sp.effect,
            planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
        )),
        "fullscreen=false must not draw a maximize sprite: {:?}",
        sprites_since(&h, before)
    );
    let scenes = scenes_since(&h, before);
    assert!(
        !scenes.is_empty() && scenes.iter().all(|s| s.0 == 0),
        "fullscreen=false must place the maximize at once (no stale-action animation): {scenes:?}"
    );
    assert!(
        scenes.iter().all(|s| s.1 == "fullscreen"),
        "the maximize scene keeps action `fullscreen`: {scenes:?}"
    );
    assert!(
        h.desktop.0.lock().unwrap().transitions_disabled.is_empty(),
        "fullscreen=false must not suppress the window's native transition"
    );

    // Second trigger restores the exact tile, still instantly and without a sprite.
    let before = scene_count(&h);
    h.engine.event(Event::Maximize(102));
    h.settle();
    assert_eq!(
        last_tile_rect(&h, 102),
        tile,
        "the second pre-empted trigger restores the exact tile"
    );
    assert!(
        sprites_since(&h, before).iter().all(|sp| !matches!(
            sp.effect,
            planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
        )),
        "fullscreen=false must not draw an unmaximize sprite: {:?}",
        sprites_since(&h, before)
    );
    let scenes = scenes_since(&h, before);
    assert!(
        !scenes.is_empty() && scenes.iter().all(|s| s.0 == 0),
        "fullscreen=false must unmaximize at once: {scenes:?}"
    );
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(102),
        "still the focused tile after the toggle"
    );

    // Observed full-screen switch (app went borderless): also instant, no sprite.
    let before = scene_count(&h);
    let bounds = monitor_bounds(&h, "MON0");
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert!(
        sprites_since(&h, before).iter().all(|sp| !matches!(
            sp.effect,
            planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
        )),
        "fullscreen=false observed full-screen switch must not draw a sprite"
    );
    assert!(
        scenes_since(&h, before).iter().all(|s| s.0 == 0),
        "fullscreen=false observed full-screen switch is instant: {:?}",
        scenes_since(&h, before)
    );
    h.stop_clean();
}

#[test]
fn scroll_resize_drag_reflow_and_stack_switch_switches_gate_their_actions() {
    // scroll = false: keyboard focus across the strip still scrolls, but places at once.
    {
        let mut cfg = anim_cfg();
        cfg["animation"]["scroll"] = toml::Value::Boolean(false);
        let mut h = mono(cfg, true, 4);
        let key = key_of(&h, "MON0");
        to_start(&mut h, "MON0");
        let off = h.engine.strips[&key].offset;
        let before = scene_count(&h);
        h.engine.event(Event::Key("focus_right".into()));
        h.settle();
        for _ in 0..3 {
            h.engine.event(Event::Key("focus_right".into()));
            h.settle();
        }
        let scenes = scenes_since(&h, before);
        assert!(
            scenes.iter().any(|s| s.1 == "scroll"),
            "precondition: focus scrolling sent a scroll scene: {scenes:?}"
        );
        assert!(
            scenes.iter().all(|s| s.0 == 0),
            "scroll=false must place scroll scenes at once: {scenes:?}"
        );
        assert!(
            h.engine.strips[&key].offset > off,
            "focus still reveals the window while scroll animation is off"
        );
        h.stop_clean();
    }

    // resize = false: wheel over a resize border still resizes, but places at once.
    {
        let mut cfg = anim_cfg();
        cfg["animation"]["resize"] = toml::Value::Boolean(false);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        let key = key_of(&h, "MON0");
        to_start(&mut h, "MON0");
        focus(&mut h, 102);
        h.settle();
        let before = scene_count(&h);
        edge_resize(&mut h, &key, 102);
        let scenes = scenes_since(&h, before);
        assert!(
            scenes.iter().any(|s| s.1 == "resize"),
            "precondition: resize sent a resize scene: {scenes:?}"
        );
        assert!(
            scenes.iter().all(|s| s.0 == 0),
            "resize=false must place resize scenes at once: {scenes:?}"
        );
        h.stop_clean();
    }

    // drag_reflow = false: entering group mode still works, but places at once.
    {
        let mut cfg = anim_cfg();
        cfg["animation"]["drag_reflow"] = toml::Value::Boolean(false);
        let mut h = mono(cfg, true, 3);
        focus(&mut h, 102);
        h.settle();
        let before = scene_count(&h);
        h.engine.event(Event::Key("toggle_group_mode".into()));
        h.settle();
        assert!(h.engine.group_mode, "group mode toggled on");
        let scenes = scenes_since(&h, before);
        assert!(
            scenes.iter().any(|s| s.1 == "drag_reflow"),
            "precondition: group mode sent a drag_reflow scene: {scenes:?}"
        );
        assert!(
            scenes.iter().all(|s| s.0 == 0),
            "drag_reflow=false must place drag reflow scenes at once: {scenes:?}"
        );
        h.stop_clean();
    }

    // stack_switch = false: Alt+S still groups and ungroups, but places at once.
    {
        let mut cfg = anim_cfg();
        cfg["animation"]["stack_switch"] = toml::Value::Boolean(false);
        let mut h = mono(cfg, true, 3);
        focus(&mut h, 102);
        h.settle();
        let before = scene_count(&h);
        h.engine.event(Event::Key("stack_toggle".into()));
        h.settle();
        assert_eq!(
            h.engine.strips[&key_of(&h, "MON0")].columns[0]
                .members
                .len(),
            2,
            "stack_toggle grouped 102 with its left neighbour"
        );
        let scenes = scenes_since(&h, before);
        assert!(
            scenes.iter().any(|s| s.1 == "stack_switch"),
            "precondition: stack_toggle sent a stack_switch scene: {scenes:?}"
        );
        assert!(
            scenes.iter().all(|s| s.0 == 0),
            "stack_switch=false must place stack scenes at once: {scenes:?}"
        );
        h.stop_clean();
    }
}

// ---- reduced motion matrix (scope all vs effects) ----

fn run_surface(case: &str, mut h: SimHarness, scope_all: bool) -> Vec<(u64, &'static str, usize)> {
    let mut all = Vec::new();
    match case {
        "open" => {
            let from = scene_count(&h);
            open_window(&mut h, 110);
            all.extend(scenes_since(&h, from));
        }
        "close" => {
            let from = scene_count(&h);
            h.desktop
                .0
                .lock()
                .unwrap()
                .windows
                .get_mut(&102)
                .unwrap()
                .visible = false;
            h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 102));
            h.settle();
            all.extend(scenes_since(&h, from));
        }
        "minimize" | "restore" => {
            focus(&mut h, 101);
            h.settle();
            let from = scene_count(&h);
            minimize(&mut h, 102);
            all.extend(scenes_since(&h, from));
            let from = scene_count(&h);
            restore(&mut h, 102);
            all.extend(scenes_since(&h, from));
        }
        "preempted_maximize" => {
            focus(&mut h, 102);
            h.settle();
            let from = scene_count(&h);
            h.engine.event(Event::Maximize(102));
            h.settle();
            all.extend(scenes_since(&h, from));
            let from = scene_count(&h);
            h.engine.event(Event::Maximize(102));
            h.settle();
            all.extend(scenes_since(&h, from));
        }
        "fullscreen" => {
            focus(&mut h, 102);
            h.settle();
            let tile = last_tile_rect(&h, 102);
            let from = scene_count(&h);
            enter_fullscreen(&mut h, 102);
            all.extend(scenes_since(&h, from));
            let from = scene_count(&h);
            exit_fullscreen(&mut h, 102, tile);
            all.extend(scenes_since(&h, from));
        }
        "focus_scroll" | "wheel" | "swipe" => {
            let key = key_of(&h, "MON0");
            to_start(&mut h, "MON0");
            let from = scene_count(&h);
            match case {
                "focus_scroll" => {
                    for _ in 0..4 {
                        h.engine.event(Event::Key("focus_right".into()));
                        h.settle();
                    }
                }
                "wheel" => {
                    h.engine.event(Event::Wheel {
                        delta: -120,
                        tilt: false,
                        shift: false,
                        x: 500,
                        y: 500,
                    });
                    h.settle();
                    settle_now(&mut h);
                }
                _ => {
                    let mut x = 600.0;
                    let pts = |x: f64| vec![(x, 300.0), (x + 20.0, 300.0), (x + 40.0, 300.0)];
                    h.engine.event(Event::Contacts(pts(x)));
                    for _ in 0..6 {
                        x -= 25.0;
                        h.engine.event(Event::Contacts(pts(x)));
                        h.settle_quiet();
                    }
                    h.engine.event(Event::Contacts(vec![]));
                    h.settle();
                    settle_now(&mut h);
                }
            }
            all.extend(scenes_since(&h, from));
            assert!(
                h.engine.strips[&key].offset > 0 || case == "focus_scroll",
                "{case}: scroll path exercised (offset {})",
                h.engine.strips[&key].offset
            );
        }
        "stack_toggle" => {
            focus(&mut h, 102);
            h.settle();
            let from = scene_count(&h);
            h.engine.event(Event::Key("stack_toggle".into()));
            h.settle();
            all.extend(scenes_since(&h, from));
            assert_eq!(
                h.engine.strips[&key_of(&h, "MON0")].columns[0]
                    .members
                    .len(),
                2,
                "stack path exercised"
            );
        }
        "drag_reflow" => {
            focus(&mut h, 101);
            h.settle();
            h.engine.event(Event::Key("toggle_group_mode".into()));
            h.settle();
            let from = scene_count(&h);
            h.engine.event(Event::Key("toggle_group_mode".into()));
            h.settle();
            all.extend(scenes_since(&h, from));
        }
        "resize" => {
            let key = key_of(&h, "MON0");
            to_start(&mut h, "MON0");
            focus(&mut h, 102);
            h.settle();
            let from = scene_count(&h);
            edge_resize(&mut h, &key, 102);
            all.extend(scenes_since(&h, from));
        }
        other => panic!("unknown surface {other}"),
    }
    assert!(
        !all.is_empty(),
        "{case} (scope_all={scope_all}): no scene was emitted"
    );
    all
}

#[test]
fn reduced_motion_scope_all_places_every_surface_at_once() {
    let cases = [
        "open",
        "close",
        "minimize",
        "preempted_maximize",
        "fullscreen",
        "focus_scroll",
        "wheel",
        "swipe",
        "stack_toggle",
        "drag_reflow",
        "resize",
    ];
    for case in cases {
        let h = mono(reduced_cfg(None, true), false, 4);
        let scenes = run_surface(case, h, true);
        for (duration, action, sprites) in &scenes {
            assert_eq!(
                (*duration, *sprites),
                (0, 0),
                "reduced motion (scope all) case {case}: action={action} must be instant without sprites: {scenes:?}"
            );
        }
    }
}

#[test]
fn reduced_motion_scope_effects_draws_no_sprite_and_keeps_reflow_animated() {
    let effect_cases = [
        "open",
        "close",
        "minimize",
        "preempted_maximize",
        "fullscreen",
    ];
    for case in effect_cases {
        let h = mono(reduced_cfg(Some("effects"), true), false, 4);
        let scenes = run_surface(case, h, false);
        assert!(
            scenes.iter().all(|s| s.2 == 0),
            "reduced motion scope effects case {case}: no sprite may be drawn: {scenes:?}"
        );
        if matches!(case, "preempted_maximize" | "fullscreen") {
            assert!(
                scenes.iter().all(|s| s.0 == 0),
                "reduced motion scope effects case {case}: full-screen/maximize must be placed at once: {scenes:?}"
            );
        } else {
            assert!(
                scenes.iter().any(|s| s.0 > 0),
                "reduced motion scope effects case {case}: the neighbours' reflow/scroll keeps sliding: {scenes:?}"
            );
        }
    }
    for case in [
        "focus_scroll",
        "wheel",
        "swipe",
        "stack_toggle",
        "drag_reflow",
        "resize",
    ] {
        let h = mono(reduced_cfg(Some("effects"), true), false, 4);
        let scenes = run_surface(case, h, false);
        assert!(
            scenes.iter().all(|s| s.2 == 0),
            "reduced motion scope effects case {case}: reflow surfaces draw no sprite: {scenes:?}"
        );
        assert!(
            scenes.iter().any(|s| s.0 > 0),
            "reduced motion scope effects case {case}: reflow/scroll must stay animated: {scenes:?}"
        );
    }
}

// ---- N-040: full-screen and maximize surfaces on every monitor ----

#[test]
fn fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly() {
    for (mon, target) in [("MON0", 102isize), ("MON1", 202), ("MON2", 302)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
        let key = key_of(&h, mon);
        to_start(&mut h, mon);
        focus(&mut h, target);
        h.settle();
        let bounds = monitor_bounds(&h, mon);
        let others: Vec<(String, Rect)> = h
            .engine
            .displays
            .iter()
            .filter(|m| m.0 != mon)
            .map(|m| (m.0.clone(), m.2))
            .collect();
        let snapshot: Vec<(isize, Rect)> =
            h.engine.strips.values().flat_map(|s| s.rects(96)).collect();

        // Pre-empted user maximize: animated column expansion inside the monitor, exact restore.
        let tile = last_tile_rect(&h, target);
        let from = scene_count(&h);
        h.engine.event(Event::Maximize(target));
        h.settle();
        let enter = sprites_since(&h, from);
        let sp = enter
            .iter()
            .find(|sp| sp.id == target && sp.effect == planor::anim::Effect::FullscreenEnter)
            .unwrap_or_else(|| {
                panic!("{mon}: expected maximize FullscreenEnter sprite: {enter:?}")
            });
        assert_eq!(sp.from, tile, "{mon}: maximize starts at the tile");
        assert_eq!(
            sp.to,
            last_tile_rect(&h, target),
            "{mon}: maximize ends on the new column"
        );
        for r in [sp.from, sp.to] {
            assert!(
                r.x >= bounds.x
                    && r.y >= bounds.y
                    && r.x + r.w <= bounds.x + bounds.w
                    && r.y + r.h <= bounds.y + bounds.h,
                "{mon}: maximize sprite rect {r:?} left monitor {bounds:?}"
            );
        }
        let from = scene_count(&h);
        h.engine.event(Event::Maximize(target));
        h.settle();
        let exit = sprites_since(&h, from);
        assert!(
            exit.iter()
                .any(|sp| sp.id == target && sp.effect == planor::anim::Effect::FullscreenExit),
            "{mon}: expected unmaximize FullscreenExit sprite: {exit:?}"
        );
        for (id, r) in &snapshot {
            let now = h
                .engine
                .strips
                .values()
                .flat_map(|s| s.rects(96))
                .find(|(w, _)| w == id)
                .map(|(_, r)| r)
                .expect("window still tiled");
            assert_eq!(now, *r, "{mon}: unmaximize did not restore window {id}");
        }

        // Observed full-screen enter and exit: sprites stay inside the monitor, exact restore.
        let tile = last_tile_rect(&h, target);
        let from = scene_count(&h);
        enter_fullscreen(&mut h, target);
        let fs_in = sprites_since(&h, from);
        let sp = fs_in
            .iter()
            .find(|sp| sp.id == target && sp.effect == planor::anim::Effect::FullscreenEnter)
            .unwrap_or_else(|| panic!("{mon}: expected fullscreen enter sprite: {fs_in:?}"));
        assert_eq!(sp.from, tile, "{mon}: fullscreen starts at the tile");
        assert_eq!(
            sp.to, bounds,
            "{mon}: fullscreen ends on the monitor bounds"
        );
        assert!(h.engine.strips[&key].fullscreen_id() == Some(target));
        for r in [sp.from, sp.to] {
            assert!(
                r.x >= bounds.x
                    && r.y >= bounds.y
                    && r.x + r.w <= bounds.x + bounds.w
                    && r.y + r.h <= bounds.y + bounds.h,
                "{mon}: fullscreen enter sprite rect {r:?} left monitor {bounds:?}"
            );
            for (name, ob) in &others {
                assert!(
                    !overlaps(r, *ob),
                    "{mon}: fullscreen enter sprite {r:?} overlaps {name} {ob:?}"
                );
            }
        }
        let from = scene_count(&h);
        exit_fullscreen(&mut h, target, tile);
        let fs_out = sprites_since(&h, from);
        let sp = fs_out
            .iter()
            .find(|sp| sp.id == target && sp.effect == planor::anim::Effect::FullscreenExit)
            .unwrap_or_else(|| panic!("{mon}: expected fullscreen exit sprite: {fs_out:?}"));
        assert_eq!(sp.from, bounds, "{mon}: fullscreen exit starts at bounds");
        assert_eq!(sp.to, tile, "{mon}: fullscreen exit returns to the tile");
        assert!(
            h.engine.strips[&key].fullscreen_id().is_none(),
            "{mon}: fullscreen state cleared on exit"
        );
        for (id, r) in &snapshot {
            let now = h
                .engine
                .strips
                .values()
                .flat_map(|s| s.rects(96))
                .find(|(w, _)| w == id)
                .map(|(_, r)| r)
                .expect("window still tiled");
            assert_eq!(
                now, *r,
                "{mon}: fullscreen exit did not restore window {id}"
            );
        }
        h.stop_clean();
    }
}

#[test]
fn animations_on_the_right_monitor_never_move_other_monitors() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    let mon1 = monitor_bounds(&h, "MON1");
    let others: Vec<(String, Rect)> = ["MON0", "MON2"]
        .iter()
        .map(|n| (n.to_string(), monitor_bounds(&h, n)))
        .collect();
    let watch: Vec<(isize, Rect)> = [101, 102, 103, 301, 302, 303]
        .iter()
        .map(|&id| {
            (
                id,
                h.engine
                    .strips
                    .values()
                    .flat_map(|s| s.rects(96))
                    .find(|(w, _)| *w == id)
                    .unwrap()
                    .1,
            )
        })
        .collect();
    let check = |h: &SimHarness, sprites: &[planor::anim::Sprite], what: &str| {
        for sp in sprites {
            for r in [sp.from, sp.to] {
                for (name, ob) in &others {
                    assert!(
                        !overlaps(r, *ob),
                        "{what}: {:?} sprite for {} rect {r:?} overlaps {name} {ob:?}",
                        sp.effect,
                        sp.id
                    );
                }
            }
        }
        for (id, r) in &watch {
            let now = h
                .engine
                .strips
                .values()
                .flat_map(|s| s.rects(96))
                .find(|(w, _)| *w == *id)
                .map(|(_, r)| r)
                .unwrap();
            assert_eq!(now, *r, "{what}: window {id} on another monitor moved");
        }
    };

    focus(&mut h, 202);
    h.settle();
    // New window opens on the monitor under the cursor (MON1).
    let r202 = last_tile_rect(&h, 202);
    h.desktop.0.lock().unwrap().cursor = (r202.x + r202.w / 2, r202.y + r202.h / 2);
    let from = scene_count(&h);
    let id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        204,
        Rect {
            x: mon1.x + 200,
            y: 100,
            w: 600,
            h: 400,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    let opened = sprites_since(&h, from);
    assert!(
        opened
            .iter()
            .any(|sp| sp.id == id && sp.effect == planor::anim::Effect::Open),
        "new MON1 window gets an Open sprite: {opened:?}"
    );
    check(&h, &opened, "open on MON1");

    let from = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, id));
    h.desktop.0.lock().unwrap().windows.remove(&id);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
    h.settle();
    let closed = sprites_since(&h, from);
    assert!(
        closed
            .iter()
            .any(|sp| sp.id == id && sp.effect == planor::anim::Effect::Close),
        "closing MON1 window gets a Close sprite: {closed:?}"
    );
    check(&h, &closed, "close on MON1");

    let from = scene_count(&h);
    minimize(&mut h, 202);
    let minimized = sprites_since(&h, from);
    assert!(
        minimized
            .iter()
            .any(|sp| sp.id == 202 && sp.effect == planor::anim::Effect::Minimize),
        "minimize on MON1 gets a Minimize sprite: {minimized:?}"
    );
    check(&h, &minimized, "minimize on MON1");

    let from = scene_count(&h);
    restore(&mut h, 202);
    let restored = sprites_since(&h, from);
    assert!(
        restored
            .iter()
            .any(|sp| sp.id == 202 && sp.effect == planor::anim::Effect::Restore),
        "restore on MON1 gets a Restore sprite: {restored:?}"
    );
    check(&h, &restored, "restore on MON1");

    focus(&mut h, 202);
    h.settle();
    let tile = last_tile_rect(&h, 202);
    let from = scene_count(&h);
    enter_fullscreen(&mut h, 202);
    let fs_in = sprites_since(&h, from);
    assert!(
        fs_in
            .iter()
            .any(|sp| sp.id == 202 && sp.effect == planor::anim::Effect::FullscreenEnter),
        "fullscreen on MON1 gets a FullscreenEnter sprite: {fs_in:?}"
    );
    check(&h, &fs_in, "fullscreen enter on MON1");
    let from = scene_count(&h);
    exit_fullscreen(&mut h, 202, tile);
    let fs_out = sprites_since(&h, from);
    assert!(
        fs_out
            .iter()
            .any(|sp| sp.id == 202 && sp.effect == planor::anim::Effect::FullscreenExit),
        "fullscreen exit on MON1 gets a FullscreenExit sprite: {fs_out:?}"
    );
    check(&h, &fs_out, "fullscreen exit on MON1");
    assert!(rects_in(tile));
    h.stop_clean();
}

// ---- restore placement on the monitor the window was minimized on (live 3-screen pass, 2026-12-14) ----

#[test]
fn a_window_restored_from_minimize_returns_to_the_monitor_it_was_minimized_on() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    // The focus sits on the portrait monitor (MON2), so the active monitor is not the minimized window's.
    focus(&mut h, 302);
    h.settle();
    assert_eq!(
        h.engine.active, "MON2",
        "precondition: MON2 is the active monitor"
    );
    assert!(
        h.engine.strips[&key_of(&h, "MON1")].locate(202).is_some(),
        "precondition: 202 lives on MON1"
    );

    // Minimize 202: Windows parks an iconic window at an off-screen rectangle until the restore finishes.
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&202).unwrap();
        w.iconic = true;
        w.rect = Rect {
            x: 3584,
            y: -32768,
            w: 160,
            h: 28,
        };
        g.foreground = 302;
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 202));
    h.settle();

    // Restore it while its frame is still the off-screen iconic rectangle.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&202).unwrap().iconic = false;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 202));
    h.settle();

    assert!(
        h.engine.strips[&key_of(&h, "MON1")].locate(202).is_some(),
        "restored window 202 must return to the monitor it was minimized on (MON1), not to active MON2: strips {:?}",
        h.engine
            .strips
            .iter()
            .map(|(k, s)| (
                k.1.clone(),
                s.columns
                    .iter()
                    .map(|c| c.members.clone())
                    .collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        h.engine.strips[&key_of(&h, "MON2")].locate(202).is_none(),
        "restored window 202 must not be added to the active portrait strip"
    );
    let r = h.rect(202);
    assert!(
        r.x >= 1920 && r.x < 4480 && r.y >= 0 && r.y < 1440,
        "restored window 202 must be placed inside MON1, observed {r:?}"
    );
    h.stop_clean();
}

// ---- aspect-ratio-locked app (Android emulator phone window): the column adopts the real frame ----

#[test]
fn aspect_locked_window_shrinks_its_column_to_the_real_frame_and_the_neighbour_fills_the_strip() {
    // The Android emulator pins its width to the phone aspect ratio for the requested height: asked for
    // 957x1140 it kept 497x1139 and the tile stayed 957 wide, leaving half the primary monitor empty.
    // Ratio 0.5 keeps the sim arithmetic exact (570 px wide in a 1140 px tall work area).
    for mon in ["MON0", "MON1"] {
        let base = if mon == "MON0" { 100 } else { 2000 };
        let (plain, phone_id) = if mon == "MON0" {
            (101isize, 102isize)
        } else {
            (201, 202)
        };
        let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), move |sim| {
            sim.add_window(SimWindow::new(
                plain,
                Rect {
                    x: base,
                    y: 100,
                    w: 600,
                    h: 400,
                },
            ));
            let mut phone = SimWindow::new(
                phone_id,
                Rect {
                    x: base + 700,
                    y: 100,
                    w: 513,
                    h: 1147,
                },
            );
            phone.aspect_w_per_h = 0.5;
            sim.add_window(phone);
            sim.foreground = plain;
        });
        h.settle();
        let key = key_of(&h, mon);
        let s = &h.engine.strips[&key];
        let area = s.area;
        let cols: Vec<(isize, Rect)> = s.rects(96);
        let phone = cols.iter().find(|(id, _)| *id == phone_id).unwrap().1;
        // The tile is the phone's real frame: full work height, width pinned by the aspect ratio.
        assert_eq!(
            phone.h, area.h,
            "{mon}: phone tile height must be the work area height"
        );
        assert_eq!(
            phone.w,
            (area.h as f64 * 0.5).round() as i32,
            "{mon}: the column must adopt the app's real width, not the requested half"
        );
        // The neighbour took the freed length, and the pair fills the work area exactly.
        let other = cols.iter().find(|(id, _)| *id == plain).unwrap().1;
        assert_eq!(
            other.w,
            area.w - s.gap - phone.w,
            "{mon}: the neighbour must fill the space the phone refused"
        );
        assert_eq!(
            other.w + s.gap + phone.w,
            area.w,
            "{mon}: the strip must fill the work area with no dead space"
        );
        assert_eq!(
            h.rect(phone_id).w,
            phone.w,
            "{mon}: the real window matches its adopted tile"
        );
        assert_eq!(
            h.rect(plain),
            other,
            "{mon}: the neighbour is placed at its enlarged tile"
        );
        // It settles: repeated ticks emit no further scene (no tug of war between the app and Planor).
        let scenes = scene_count(&h);
        for _ in 0..4 {
            h.engine.tick().unwrap();
            h.settle();
        }
        assert_eq!(
            scene_count(&h),
            scenes,
            "{mon}: the adopted layout must stay settled"
        );
        // Focus and navigation still work on the adopted layout.
        focus(&mut h, phone_id);
        h.settle();
        assert_eq!(h.engine.strips[&key].active(), Some(phone_id));
        focus(&mut h, plain);
        h.settle();
        assert_eq!(h.engine.strips[&key].active(), Some(plain));
        h.stop_clean();
    }
}

#[test]
fn aspect_locked_window_alone_keeps_its_real_frame_on_landscape_and_frames_the_real_width_on_portrait()
 {
    // Landscape single column: `fill_gaps` must not stretch the adopted column back to the strip length
    // (that asked the app for the refused size again and looped the adoption).
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), |sim| {
            let mut phone = SimWindow::new(
                102,
                Rect {
                    x: 100,
                    y: 100,
                    w: 513,
                    h: 1147,
                },
            );
            phone.aspect_w_per_h = 0.5;
            sim.add_window(phone);
            sim.foreground = 102;
        });
        h.settle();
        let key = key_of(&h, "MON0");
        let area = h.engine.strips[&key].area;
        let want_w = (area.h as f64 * 0.5).round() as i32;
        let r = h.engine.strips[&key].rects(96)[0].1;
        assert_eq!(
            r.w, want_w,
            "a single aspect-locked window must keep its real width, not the strip length"
        );
        assert_eq!(r.h, area.h, "its tile keeps the full work height");
        assert_eq!(h.rect(102).w, want_w, "the real window matches its tile");
        let scenes = scene_count(&h);
        for _ in 0..4 {
            h.engine.tick().unwrap();
            h.settle();
        }
        assert_eq!(
            scene_count(&h),
            scenes,
            "no adoption loop: repeated ticks must not re-scene the layout"
        );
        // A second window arrives and takes the remaining strip length; the phone keeps its width.
        let id = {
            let mut g = h.desktop.0.lock().unwrap();
            g.add_window(SimWindow::new(
                103,
                Rect {
                    x: 200,
                    y: 120,
                    w: 500,
                    h: 400,
                },
            ))
        };
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        h.settle();
        let gap = h.engine.strips[&key].gap;
        let rs = h.engine.strips[&key].rects(96);
        let phone = rs.iter().find(|(w, _)| *w == 102).unwrap().1;
        assert_eq!(
            phone.w, want_w,
            "the phone keeps its adopted width beside a neighbour"
        );
        let other = rs.iter().find(|(w, _)| *w == id).unwrap().1;
        assert_eq!(
            other.w,
            area.w - gap - want_w,
            "the neighbour takes the length the phone refused"
        );
        h.stop_clean();
    }
    // Portrait monitor: the phone keeps the full work height and is narrower than the work area. Its
    // tile rect must be clamped to the real width (cross axis) so the expected/border frame is the real window.
    {
        let portrait = vec![three_monitor_rig()[2].clone()];
        let mut h = SimHarness::with_setup(portrait, anim_cfg(), |sim| {
            let mut phone = SimWindow::new(
                302,
                Rect {
                    x: -1300,
                    y: 100,
                    w: 513,
                    h: 1147,
                },
            );
            phone.aspect_w_per_h = 0.5;
            sim.add_window(phone);
            sim.foreground = 302;
        });
        h.settle();
        let key = key_of(&h, "MON2");
        let area = h.engine.strips[&key].area;
        let want_w = (area.h as f64 * 0.5).round() as i32;
        assert!(
            want_w < area.w,
            "precondition: the phone is narrower than the portrait work area"
        );
        let st = h.state();
        let tile = st["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"].as_i64() == Some(302))
            .expect("phone tile in state");
        let e = &tile["expected_rect"];
        let r = Rect {
            x: e["x"].as_i64().unwrap() as i32,
            y: e["y"].as_i64().unwrap() as i32,
            w: e["w"].as_i64().unwrap() as i32,
            h: e["h"].as_i64().unwrap() as i32,
        };
        assert_eq!(r.h, area.h, "portrait tile keeps the full work height");
        assert_eq!(
            r.w, want_w,
            "portrait tile width must be clamped to the app's real width"
        );
        assert_eq!(
            h.rect(302),
            r,
            "the real portrait window matches its clamped tile"
        );
        let scenes = scene_count(&h);
        for _ in 0..4 {
            h.engine.tick().unwrap();
            h.settle();
        }
        assert_eq!(scene_count(&h), scenes, "portrait layout stays settled");
        h.stop_clean();
    }
}

#[test]
fn a_tool_palette_sticking_out_past_an_aspect_locked_window_is_reserved_before_its_neighbour() {
    // The Android emulator's side toolbar is an owned tool window that sticks out ~53 px past the
    // phone window's right edge. The column must reserve that space so the neighbour tile never
    // covers the palette, while the phone's own tile rect stays its real frame width.
    let reserve = 53;
    let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), move |sim| {
        let mut phone = SimWindow::new(
            102,
            Rect {
                x: 100,
                y: 100,
                w: 513,
                h: 1147,
            },
        );
        phone.aspect_w_per_h = 0.5;
        phone.owned_right = reserve;
        sim.add_window(phone);
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 800,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.foreground = 102;
    });
    h.settle();
    let key = key_of(&h, "MON0");
    let gap = h.engine.strips[&key].gap;
    let area = h.engine.strips[&key].area;
    let phone_w = (area.h as f64 * 0.5).round() as i32;
    let st = h.state();
    let tile = |id: i64| {
        st["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"].as_i64() == Some(id))
            .unwrap_or_else(|| panic!("tile {id} in state: {st}"))
            .clone()
    };
    let rect = |t: &serde_json::Value, k: &str| -> [i32; 4] {
        let o = &t[k];
        let x = o["x"].as_i64().unwrap() as i32;
        let y = o["y"].as_i64().unwrap() as i32;
        let w = o["w"].as_i64().unwrap() as i32;
        let hh = o["h"].as_i64().unwrap() as i32;
        [x, y, x + w, y + hh]
    };
    let phone_tile = tile(102);
    let phone_exp = rect(&phone_tile, "expected_rect");
    let phone_os = rect(&phone_tile, "os_rect");
    assert_eq!(
        phone_exp[2] - phone_exp[0],
        phone_w,
        "the phone's tile stays its real frame width, not the reserved column length"
    );
    assert_eq!(
        phone_os, phone_exp,
        "the real phone window must match its expected tile rect"
    );
    let plain = tile(101);
    let plain_exp = rect(&plain, "expected_rect");
    let palette_right = phone_exp[0] + phone_w + reserve;
    assert_eq!(
        plain_exp[0],
        palette_right + gap,
        "the neighbour starts after the phone column plus the reserved palette space: phone {phone_exp:?} palette right {palette_right}, neighbour {plain_exp:?}"
    );
    assert_eq!(
        plain_exp[2] - plain_exp[0],
        area.w - gap - (phone_w + reserve),
        "the neighbour fills the rest of the strip"
    );
    assert_eq!(
        palette_right + gap + (plain_exp[2] - plain_exp[0]),
        area.x + area.w,
        "the strip fills the work area exactly with the palette reservation"
    );
    let scenes = scene_count(&h);
    for _ in 0..4 {
        h.engine.tick().unwrap();
        h.settle();
    }
    assert_eq!(
        scene_count(&h),
        scenes,
        "no adopt loop with a palette reservation"
    );
    h.stop_clean();
}

// ---- N-044: scroll/focus/swipe symmetry and free scroll (no movement after the fingers lift) ----

fn three_h(x: f64, y: f64) -> Vec<(f64, f64)> {
    vec![(x, y), (x + 20.0, y), (x + 40.0, y)]
}

fn three_v(x: f64, y: f64) -> Vec<(f64, f64)> {
    vec![(x, y), (x, y + 20.0), (x, y + 40.0)]
}

fn tile_layout(h: &SimHarness, key: &(u128, String)) -> (i32, Vec<(isize, Rect)>) {
    let s = &h.engine.strips[key];
    (s.offset, s.rects(96))
}

#[test]
fn free_scroll_does_not_move_tiles_after_the_fingers_lift_in_either_direction() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["scroll_autofocus"] = toml::Value::Boolean(false);
    let mut h = mono(cfg, true, 4);
    let key = key_of(&h, "MON0");
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();

    let swipe_dir = |h: &mut SimHarness, dx: f64, frames: usize| {
        let mut x = 600.0;
        h.engine.event(Event::Contacts(three_h(x, 300.0)));
        for _ in 0..frames {
            x += dx;
            h.engine.event(Event::Contacts(three_h(x, 300.0)));
            h.settle_quiet();
        }
        let before_lift = tile_layout(h, &key);
        h.engine.event(Event::Contacts(vec![]));
        // The lift must not move anything by itself; the settle is 220 ms later.
        assert_eq!(
            tile_layout(h, &key),
            before_lift,
            "lift changed the layout before any settle"
        );
        h.settle();
        let after_lift = tile_layout(h, &key);
        assert_eq!(
            after_lift, before_lift,
            "flush after lift changed the free-scrolled layout"
        );
        // Time passes inside the settle delay: still nothing moves.
        thread::sleep(Duration::from_millis(60));
        h.engine.tick().unwrap();
        h.settle();
        assert_eq!(
            tile_layout(h, &key),
            before_lift,
            "layout moved inside the settle delay"
        );
        // Let the 220 ms settle run: free scroll keeps the exact offset and tile rects.
        if h.engine.settle.is_some() {
            h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
        }
        h.engine.tick().unwrap();
        h.settle();
        assert_eq!(
            tile_layout(h, &key),
            before_lift,
            "pad_settle moved the free-scrolled layout after the scroll stopped"
        );
        for _ in 0..6 {
            h.engine.tick().unwrap();
            h.settle();
        }
        assert_eq!(
            tile_layout(h, &key),
            before_lift,
            "idle ticks moved the free-scrolled layout later"
        );
        assert_eq!(
            h.desktop.foreground(),
            101,
            "default scroll_autofocus=false must not steal OS focus"
        );
        before_lift
    };

    let start = tile_layout(&h, &key);
    let forward = swipe_dir(&mut h, -15.0, 8);
    assert!(
        forward.0 > start.0,
        "rightward finger swipe must scroll the strip forward: {} -> {}",
        start.0,
        forward.0
    );
    let backward = swipe_dir(&mut h, 15.0, 4);
    assert!(
        backward.0 < forward.0,
        "leftward finger swipe must scroll the strip back: {} -> {}",
        forward.0,
        backward.0
    );
    // No tile was ever resized by scrolling.
    let sizes = |(_, rects): &(i32, Vec<(isize, Rect)>)| {
        let mut v: Vec<(isize, i32, i32)> = rects.iter().map(|(id, r)| (*id, r.w, r.h)).collect();
        v.sort();
        v
    };
    assert_eq!(sizes(&start), sizes(&forward), "scroll resized tiles");
    assert_eq!(sizes(&forward), sizes(&backward), "scroll resized tiles");
    h.stop_clean();
}

#[test]
fn three_finger_vertical_swipe_rolls_a_group_both_ways() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = mono(cfg, true, 3);
    let key = key_of(&h, "MON0");
    focus(&mut h, 102);
    h.settle();
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    focus(&mut h, 103);
    h.settle();
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(
        h.engine.strips[&key].columns.len(),
        1,
        "precondition: all three windows in one group"
    );
    let start_idx = h.engine.strips[&key].columns[0].active;
    let start_offset = h.engine.strips[&key].offset;
    let roll = |h: &mut SimHarness, dy: f64| {
        let mut y = 400.0;
        h.engine.event(Event::Contacts(three_v(200.0, y)));
        for _ in 0..6 {
            y += dy;
            h.engine.event(Event::Contacts(three_v(200.0, y)));
            h.settle_quiet();
        }
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
        settle_now(h);
        h.engine.strips[&key].columns[0].active
    };
    let forward = roll(&mut h, -20.0);
    assert_eq!(
        forward,
        (start_idx + 1) % 3,
        "swiping up must roll the group forward to the next member"
    );
    let back = roll(&mut h, 20.0);
    assert_eq!(
        back, start_idx,
        "swiping down must roll the group back to the previous member"
    );
    assert_eq!(
        h.engine.strips[&key].offset, start_offset,
        "rolling a group must not scroll the strip"
    );
    assert_eq!(
        h.engine.strips[&key].columns[0].frac, 0.0,
        "the rolled group settles on a member"
    );
    h.stop_clean();
}

#[test]
fn keyboard_and_wheel_focus_walk_both_directions_on_both_orientations() {
    // Landscape: Alt+Left/Right walk every column, symmetric from the middle and at both ends.
    {
        let mut h = mono(anim_cfg(), true, 4);
        let key = key_of(&h, "MON0");
        to_start(&mut h, "MON0");
        focus(&mut h, 102);
        h.settle();
        let sizes: Vec<(isize, i32, i32)> = h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .map(|(id, r)| (id, r.w, r.h))
            .collect();
        let press = |h: &mut SimHarness, keyname: &str| {
            h.engine.event(Event::Key(keyname.into()));
            h.settle();
        };
        // Left from the middle works and stops at the first column.
        press(&mut h, "focus_left");
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(101),
            "focus_left must reach the first column"
        );
        press(&mut h, "focus_left");
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(101),
            "focus_left at the first column stays there"
        );
        // Right walks all the way to the last column and stops there.
        for want in [102isize, 103, 104, 104] {
            press(&mut h, "focus_right");
            assert_eq!(
                h.engine.strips[&key].active(),
                Some(want),
                "focus_right must walk right to {want}"
            );
            assert_eq!(
                h.desktop.foreground(),
                want,
                "the focused window receives the OS foreground"
            );
            assert!(
                h.engine.strips[&key].in_view(want),
                "the focused window {want} must be revealed"
            );
        }
        // Left walks back through every column.
        for want in [103isize, 102, 101] {
            press(&mut h, "focus_left");
            assert_eq!(
                h.engine.strips[&key].active(),
                Some(want),
                "focus_left must walk left to {want}"
            );
            assert_eq!(
                h.desktop.foreground(),
                want,
                "the focused window receives the OS foreground"
            );
            assert!(
                h.engine.strips[&key].in_view(want),
                "the focused window {want} must be revealed"
            );
        }
        // Wheel over the taskbar scrolls the strip forward and back symmetrically.
        to_start(&mut h, "MON0");
        focus(&mut h, 101);
        h.settle();
        h.engine.event(Event::Wheel {
            delta: -120,
            tilt: false,
            shift: false,
            x: 960,
            y: 1176,
        });
        h.settle();
        let after_fwd = h.engine.strips[&key].active();
        assert!(
            after_fwd != Some(101) && h.engine.strips[&key].offset > 0,
            "wheel forward must focus a later window: {after_fwd:?}"
        );
        h.engine.event(Event::Wheel {
            delta: 120,
            tilt: false,
            shift: false,
            x: 960,
            y: 1176,
        });
        h.settle();
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(101),
            "wheel back must return focus to the first window"
        );
        assert_eq!(
            h.engine.strips[&key].offset, 0,
            "wheel back returns to the start"
        );
        let after_sizes: Vec<(isize, i32, i32)> = h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .map(|(id, r)| (id, r.w, r.h))
            .collect();
        assert_eq!(sizes, after_sizes, "focus/wheel navigation resized tiles");
        h.stop_clean();
    }

    // Portrait (MON2): Alt+Up/Down walk the vertical strip, wheel forward/back moves both ways.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
        let key = key_of(&h, "MON2");
        to_start(&mut h, "MON2");
        focus(&mut h, 302);
        h.settle();
        let press = |h: &mut SimHarness, keyname: &str| {
            h.engine.event(Event::Key(keyname.into()));
            h.settle();
        };
        press(&mut h, "focus_up");
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(301),
            "focus_up must reach the first window on a portrait monitor"
        );
        for want in [302isize, 303, 303] {
            press(&mut h, "focus_down");
            assert_eq!(
                h.engine.strips[&key].active(),
                Some(want),
                "focus_down must walk down to {want}"
            );
            assert!(
                h.engine.strips[&key].in_view(want),
                "focused portrait window {want} must be revealed"
            );
        }
        for want in [302isize, 301] {
            press(&mut h, "focus_up");
            assert_eq!(
                h.engine.strips[&key].active(),
                Some(want),
                "focus_up must walk back to {want}"
            );
        }
        to_start(&mut h, "MON2");
        focus(&mut h, 301);
        h.settle();
        h.engine.event(Event::Wheel {
            delta: -120,
            tilt: false,
            shift: false,
            x: -700,
            y: 600,
        });
        h.settle();
        let after_fwd = h.engine.strips[&key].active();
        assert!(
            after_fwd != Some(301) && h.engine.strips[&key].offset > 0,
            "portrait wheel forward must focus a later window: {after_fwd:?}"
        );
        h.engine.event(Event::Wheel {
            delta: 120,
            tilt: false,
            shift: false,
            x: -700,
            y: 600,
        });
        h.settle();
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(301),
            "portrait wheel back must return focus to the first window"
        );
        h.stop_clean();
    }
}

// ---- restoration placement (owner decision N-048) with a recently moved mouse ----

#[test]
fn a_restored_window_ignores_a_recently_moved_mouse_and_lands_right_of_the_focus() {
    let mut h = mono(anim_cfg(), true, 3);
    let key = key_of(&h, "MON0");
    minimize(&mut h, 101);
    focus(&mut h, 102);
    h.settle();
    // The mouse recently moved over window 103: the planner must remember that movement as recent.
    let r103 = last_tile_rect(&h, 103);
    let pos = (r103.x + r103.w / 2, r103.y + r103.h / 2);
    h.engine.anim.observe_mouse((0, 0), 0);
    h.engine.anim.observe_mouse(pos, 1_000);
    h.desktop.0.lock().unwrap().cursor = pos;
    assert!(
        h.engine
            .anim
            .mouse_moved_ago(2_000)
            .is_some_and(|ago| ago <= 2_000),
        "precondition: the mouse counts as recently moved under window 103"
    );
    restore(&mut h, 101);
    let order: Vec<isize> = h.engine.strips[&key]
        .columns
        .iter()
        .flat_map(|c| c.members.clone())
        .collect();
    assert_eq!(
        order,
        vec![102, 101, 103],
        "the restored window must land right of the focused 102, not after the tile under the mouse"
    );
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(101),
        "the restored window takes the focus"
    );
    h.stop_clean();
}
