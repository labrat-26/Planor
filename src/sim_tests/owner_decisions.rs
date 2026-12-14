//! Owner decisions of 2026-12-14: a restored minimized window lands next to the focused window, and the reduced-motion
//! scope (`animation.reduced_motion_scope`) is configurable.
use super::*;

fn key() -> (u128, String) {
    (1u128, String::from("MON0"))
}

fn rig3(cfg: toml::Value, windows_animations: bool) -> SimHarness {
    SimHarness::with_setup(primary_only_rig(), cfg, move |sim| {
        sim.os_animations = windows_animations;
        for (id, x) in [(101, 0), (102, 640), (103, 1280)] {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x,
                    y: 0,
                    w: 600,
                    h: 1000,
                },
            ));
        }
        sim.foreground = 101;
    })
}

fn order(h: &SimHarness) -> Vec<Vec<isize>> {
    h.engine.strips[&key()]
        .columns
        .iter()
        .map(|c| c.members.clone())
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
    // The user acts some time later: the 250 ms window in which a foreground change counts as the echo of the focus
    // handoff after the minimize is over.
    h.engine.expire_timers_for_test();
    h.engine.close_handoff_fg = None;
}

/// Windows restores the window and gives it the foreground.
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

fn tile(h: &SimHarness, id: isize) -> Rect {
    last_tile_rect(h, id)
}

/// Owner decision: a restored window lands NEXT TO THE FOCUSED window (right of it), not in its old column.
#[test]
fn a_restored_window_lands_right_of_the_focused_window_not_in_its_old_column() {
    for (focused, expect) in [
        (103, vec![102, 103, 101]), // focused is last: restored goes after it
        (102, vec![102, 101, 103]), // focused is in the middle: restored goes between 102 and 103
    ] {
        let mut h = rig3(note_cfg(), true);
        assert_eq!(
            order(&h),
            vec![vec![101], vec![102], vec![103]],
            "precondition: strip order at start"
        );
        minimize(&mut h, 101);
        assert_eq!(order(&h), vec![vec![102], vec![103]], "101 left the strip");
        focus(&mut h, focused);
        h.settle();
        restore(&mut h, 101);
        let got: Vec<isize> = order(&h).into_iter().flatten().collect();
        assert_eq!(
            got, expect,
            "focused {focused}: the restored window 101 must be right of the focused window, columns {got:?}"
        );
        // The restored window has the focus.
        assert_eq!(
            h.engine.strips[&key()].active(),
            Some(101),
            "focused {focused}: the restored window must be the active one"
        );
        // Its neighbours' rects: every tile is inside the work area, none overlaps another, and in the strip order the
        // x positions increase (the restored window is where the columns say).
        let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
        let rects: Vec<(isize, Rect)> = got.iter().map(|&id| (id, tile(&h, id))).collect();
        for w in rects.windows(2) {
            let (a, ra) = w[0];
            let (b, rb) = w[1];
            assert!(
                ra.x + ra.w <= rb.x,
                "focused {focused}: tile {a} {ra:?} must end before tile {b} {rb:?} starts"
            );
        }
        for (id, r) in &rects {
            if r.x >= work.x + work.w || r.x + r.w <= work.x {
                continue; // a tile scrolled out of view is allowed
            }
            assert!(
                r.y >= work.y && r.y + r.h <= work.y + work.h,
                "focused {focused}: tile {id} {r:?} must lie inside the work height {work:?}"
            );
        }
        h.stop_clean();
    }
}

/// Restoring while the mouse rests over another tile still lands next to the FOCUSED window (a taskbar click leaves
/// the pointer on the taskbar; this covers a pointer left over a tile).
#[test]
fn a_restored_window_ignores_the_tile_under_the_mouse_and_follows_the_focus() {
    let mut h = rig3(note_cfg(), true);
    minimize(&mut h, 101);
    focus(&mut h, 102);
    h.settle();
    // The pointer is over window 103.
    h.desktop.0.lock().unwrap().cursor = (1500, 500);
    restore(&mut h, 101);
    let got: Vec<isize> = order(&h).into_iter().flatten().collect();
    assert_eq!(
        got,
        vec![102, 101, 103],
        "the restored window must follow the focused window 102, not the pointer over 103: {got:?}"
    );
    h.stop_clean();
}

/// Two windows minimized and restored in turn each land next to the then focused window.
#[test]
fn restoring_two_windows_in_turn_places_each_next_to_the_focus() {
    let mut h = rig3(note_cfg(), true);
    minimize(&mut h, 101);
    minimize(&mut h, 102);
    assert_eq!(order(&h), vec![vec![103]]);
    restore(&mut h, 101);
    assert_eq!(
        order(&h).into_iter().flatten().collect::<Vec<_>>(),
        vec![103, 101],
        "101 goes right of the only window"
    );
    restore(&mut h, 102);
    assert_eq!(
        order(&h).into_iter().flatten().collect::<Vec<_>>(),
        vec![103, 101, 102],
        "102 goes right of the focused 101"
    );
    assert_eq!(h.engine.strips[&key()].active(), Some(102));
    h.stop_clean();
}

fn scenes_since(h: &SimHarness, from: usize) -> Vec<(u64, &'static str, usize)> {
    h.desktop.0.lock().unwrap().scenes[from..]
        .iter()
        .map(|s| (s.duration, s.action, s.sprites.len()))
        .collect()
}

fn reduced_cfg(scope: Option<&str>, follow: bool) -> toml::Value {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["native_replacement"] = toml::Value::Boolean(true);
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

/// Opens a fourth window and scrolls the strip: what the scenes of those two actions animate.
fn open_and_scroll(h: &mut SimHarness) -> Vec<(u64, &'static str, usize)> {
    let from = scene_count(h);
    open_window(h, 104);
    to_start(h, "MON0");
    // Focus walks to the right until the last window: each step may scroll the strip.
    for _ in 0..4 {
        h.cmd(Command::Key {
            name: "focus_right".into(),
        });
        h.settle();
    }
    scenes_since(h, from)
}

/// Default (`reduced_motion_scope` absent or "all"): with Windows animation effects off, nothing Planor moves is
/// animated: no sprite, and every scene (reflow of the neighbours, scroll) is placed at once.
#[test]
fn reduced_motion_scope_all_is_the_default_and_stops_reflow_and_scroll_too() {
    for scope in [None, Some("all")] {
        let mut h = rig3(reduced_cfg(scope, true), false);
        let scenes = open_and_scroll(&mut h);
        assert!(!scenes.is_empty(), "scope {scope:?}: scenes were sent");
        for (duration, action, sprites) in &scenes {
            assert_eq!(
                (*duration, *sprites),
                (0, 0),
                "scope {scope:?}: the {action} scene must be instant under reduced motion with scope all"
            );
        }
        h.stop_clean();
    }
}

/// `reduced_motion_scope = "effects"`: reduced motion switches off only the window effects (no sprites), the reflow of
/// the neighbours and the scroll keep their slide.
#[test]
fn reduced_motion_scope_effects_keeps_reflow_and_scroll_animated_but_draws_no_sprite() {
    let mut h = rig3(reduced_cfg(Some("effects"), true), false);
    let scenes = open_and_scroll(&mut h);
    assert!(
        scenes.iter().all(|s| s.2 == 0),
        "scope effects: no sprite under reduced motion: {scenes:?}"
    );
    assert!(
        scenes.iter().any(|s| s.0 == 180),
        "scope effects: the neighbours' reflow or the scroll must still slide for 180 ms: {scenes:?}"
    );
    h.stop_clean();
}

/// The scope only matters while Windows animation effects are off and the user follows them.
#[test]
fn reduced_motion_scope_is_ignored_when_windows_animates_or_when_not_following() {
    for (scope, follow, windows_animations, label) in [
        ("all", true, true, "Windows animation effects on"),
        ("all", false, false, "follow_reduced_motion = false"),
    ] {
        let mut h = rig3(reduced_cfg(Some(scope), follow), windows_animations);
        let scenes = open_and_scroll(&mut h);
        assert!(
            scenes.iter().any(|s| s.0 == 180),
            "{label}: scenes must still animate: {scenes:?}"
        );
        h.stop_clean();
    }
}

/// An unknown value falls back to the default, "all".
#[test]
fn an_unknown_reduced_motion_scope_means_all() {
    let mut h = rig3(reduced_cfg(Some("everything"), true), false);
    let scenes = open_and_scroll(&mut h);
    assert!(
        scenes.iter().all(|s| s.0 == 0 && s.2 == 0),
        "unknown scope must behave as all: {scenes:?}"
    );
    h.stop_clean();
}

/// The setting is documented in the example config, defaults to "all" and is offered as a choice in the settings window.
#[test]
fn the_reduced_motion_scope_setting_is_in_the_example_config_with_a_choice_list() {
    let cfg: toml::Value = toml::from_str(crate::EXAMPLE).unwrap();
    assert_eq!(
        cfg["animation"]["reduced_motion_scope"].as_str(),
        Some("all"),
        "planor.example.toml must set animation.reduced_motion_scope = \"all\""
    );
    assert_eq!(
        crate::choices("reduced_motion_scope"),
        Some(&["all", "effects"][..]),
        "the settings window must offer both values"
    );
}

/// A button that never comes up (a stuck or held-down mouse) must not leave a new window untiled for good: after
/// the 15 s cap the window is tiled even though the button is still down.
#[test]
fn a_stuck_button_releases_a_held_new_window_after_the_cap() {
    let mut h = rig3(note_cfg(), true);
    let torn = Rect {
        x: 100,
        y: 100,
        w: 700,
        h: 600,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (torn.x + 200, torn.y + 20);
    }
    let id = h
        .desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(190, torn));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle_quiet();
    assert!(
        h.engine.held_births.contains_key(&id),
        "precondition: the window born under the held button is held"
    );
    assert!(h.engine.owning(id).is_none(), "and not tiled");
    // 14 s later the button is still down: still held.
    h.engine
        .held_births
        .insert(id, Instant::now() - Duration::from_secs(14));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        h.engine.owning(id).is_none(),
        "held at 14 s while the button is down"
    );
    // 16 s later: the cap is over, the button is still down, the window is tiled.
    h.engine
        .held_births
        .insert(id, Instant::now() - Duration::from_secs(16));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        h.engine.owning(id).is_some(),
        "the 15 s cap must tile the window although the button is still down"
    );
    assert!(
        !h.engine.held_births.contains_key(&id),
        "and the held entry is gone"
    );
    h.stop_clean();
}

/// Win+W 2026-12-14 note 1 ("opened and goes behind the window, it is not tiled and focused, stay on top, why is it not
/// tiled, where is the border"): Planor's own Settings window floated as an unmanaged dialog and its left part was
/// overdrawn by a tile. Owner decision 2026-12-14: it is tiled like an app. It gets a slot next to the focused
/// window, the focus, and the focus border; it is not an unmanaged occluder any more.
#[test]
fn win_w_2026_12_14_note_1_the_settings_window_is_tiled_focused_and_has_a_border() {
    let mut h = rig3(note_cfg(), true);
    let before: Vec<(isize, Rect)> = [101, 102, 103]
        .iter()
        .map(|&id| (id, tile(&h, id)))
        .collect();
    assert!(!before.is_empty());
    let id = {
        let mut w = SimWindow::new(
            990,
            Rect {
                x: 300,
                y: 200,
                w: 800,
                h: 500,
            },
        );
        w.class = "PlanorSettings".into();
        h.desktop.0.lock().unwrap().add_window(w)
    };
    h.desktop.0.lock().unwrap().foreground = id;
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.settle();
    assert!(
        h.engine.owning(id).is_some(),
        "the Settings window must be managed (tiled) like any app"
    );
    assert_eq!(
        h.engine.strips[&key()].active(),
        Some(id),
        "the Settings window must be the focused tile"
    );
    assert!(
        tile_color(&h, id).is_some(),
        "the focused Settings tile must get the focus border colour"
    );
    // A real slot: inside the work area, not overlapping any other tile.
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    let r = tile(&h, id);
    assert!(
        r.x >= work.x && r.y >= work.y && r.y + r.h <= work.y + work.h && r.w > 0,
        "the Settings tile {r:?} must be a real slot in the work area {work:?}"
    );
    for (other, _) in &before {
        let o = tile(&h, *other);
        assert!(
            o.x + o.w <= r.x || r.x + r.w <= o.x,
            "tile {other} {o:?} must not overlap the Settings tile {r:?}"
        );
    }
    // It is not an unmanaged occluder any more: no overlay hole is cut for it, and no other unmanaged window's
    // hole reaches into its slot (the daemon subtracts managed tiles above from every hole).
    let overlaps = |hole: &Rect, r: &Rect| {
        hole.x < r.x + r.w && hole.x + hole.w > r.x && hole.y < r.y + r.h && hole.y + hole.h > r.y
    };
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.iter().all(|hole| !overlaps(hole, &r)),
        "a managed Settings window must not be punched out of the overlay (holes {holes:?}, Settings tile {r:?})"
    );
    // The control: Explorer's copy dialog still floats.
    let copy = {
        let mut w = SimWindow::new(
            991,
            Rect {
                x: 500,
                y: 400,
                w: 600,
                h: 300,
            },
        );
        w.class = "OperationStatusWindow".into();
        h.desktop.0.lock().unwrap().add_window(w)
    };
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, copy));
    h.settle();
    assert!(
        h.engine.owning(copy).is_none(),
        "Explorer's copy/move progress dialog must stay unmanaged"
    );
    assert!(
        h.engine.owning(id).is_some(),
        "the Settings window stays a managed tile next to an unmanaged dialog"
    );
    h.stop_clean();
}
