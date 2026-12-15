use super::*;

// ---- Shared helpers for the multi-monitor scenarios ----

/// Landscape MON0, landscape MON1, portrait MON2: five windows on every monitor, ids 101..105,
/// 201..205, 301..305. Their pre-Planor rects are `many_original_rect`.
fn five_per_monitor(sim: &mut SimDesktop) {
    for i in 0..5 {
        for id in [101 + i, 201 + i, 301 + i] {
            sim.add_window(SimWindow::new(id, many_original_rect(id)));
        }
    }
    sim.foreground = 101;
}

/// The pre-Planor rect of every window `five_per_monitor` adds.
fn many_original_rect(id: isize) -> Rect {
    match id {
        101..=105 => Rect {
            x: 100 + 260 * (id - 101) as i32,
            y: 100,
            w: 600,
            h: 400,
        },
        201..=205 => Rect {
            x: 2100 + 260 * (id - 201) as i32,
            y: 100,
            w: 600,
            h: 400,
        },
        301..=305 => Rect {
            x: -1300,
            y: 100 + 450 * (id - 301) as i32,
            w: 900,
            h: 400,
        },
        _ => panic!("many_original_rect: no window {id} in five_per_monitor"),
    }
}

/// The pre-Planor rect of every window `three_per_monitor` (parent helper) adds.
fn three_original_rect(id: isize) -> Rect {
    match id {
        101..=103 => Rect {
            x: 100 + 300 * (id - 101) as i32,
            y: 100,
            w: 600,
            h: 400,
        },
        201..=203 => Rect {
            x: 2100 + 300 * (id - 201) as i32,
            y: 100,
            w: 600,
            h: 400,
        },
        301..=303 => Rect {
            x: -1300,
            y: 100 + 500 * (id - 301) as i32,
            w: 900,
            h: 400,
        },
        _ => panic!("three_original_rect: no window {id} in three_per_monitor"),
    }
}

fn strip_key(mon: &str) -> (u128, String) {
    (1, mon.to_string())
}

fn inside(r: Rect, area: Rect) -> bool {
    r.x >= area.x && r.y >= area.y && r.x + r.w <= area.x + area.w && r.y + r.h <= area.y + area.h
}

/// At least half of the window lies on the monitor (a parked window is at `park_x`, far outside).
fn mostly_on(r: Rect, bounds: Rect) -> bool {
    let w = (r.x + r.w).min(bounds.x + bounds.w) - r.x.max(bounds.x);
    let h = (r.y + r.h).min(bounds.y + bounds.h) - r.y.max(bounds.y);
    w > 0 && h > 0 && (w as i64 * h as i64) * 2 >= r.w as i64 * r.h as i64
}

fn work_of(h: &SimHarness, mon: &str) -> Rect {
    h.engine
        .displays
        .iter()
        .find(|m| m.0 == mon)
        .unwrap_or_else(|| panic!("monitor {mon} is not connected"))
        .1
}

fn bounds_of(h: &SimHarness, mon: &str) -> Rect {
    h.engine
        .displays
        .iter()
        .find(|m| m.0 == mon)
        .unwrap_or_else(|| panic!("monitor {mon} is not connected"))
        .2
}

/// Column contents (`members` per column) of every strip of the current virtual desktop, by monitor name.
fn strip_columns(h: &SimHarness) -> Vec<(String, Vec<Vec<isize>>)> {
    let mut out: Vec<(String, Vec<Vec<isize>>)> = h
        .engine
        .strips
        .iter()
        .filter(|((d, _), _)| Some(*d) == h.engine.desktop)
        .map(|((_, name), s)| {
            (
                name.clone(),
                s.columns.iter().map(|c| c.members.clone()).collect(),
            )
        })
        .collect();
    out.sort();
    out
}

fn column_ids(h: &SimHarness, mon: &str) -> Vec<Vec<isize>> {
    h.engine
        .strips
        .get(&strip_key(mon))
        .map(|s| s.columns.iter().map(|c| c.members.clone()).collect())
        .unwrap_or_default()
}

/// Every window a strip (or the pinned set) holds on the current desktop, sorted.
fn all_managed(h: &SimHarness) -> Vec<isize> {
    let mut ids: Vec<isize> = h
        .engine
        .strips
        .iter()
        .filter(|((d, _), _)| Some(*d) == h.engine.desktop)
        .flat_map(|(_, s)| s.columns.iter().flat_map(|c| c.members.clone()))
        .chain(h.engine.pinned.iter().copied())
        .collect();
    ids.sort_unstable();
    ids
}

fn column_length(h: &SimHarness, mon: &str, id: isize) -> i32 {
    let s = &h.engine.strips[&strip_key(mon)];
    let (c, _) = s
        .locate(id)
        .unwrap_or_else(|| panic!("window {id} is not tiled on {mon}: {:#?}", strip_columns(h)));
    s.columns[c].length
}

/// The whole layout of `id`'s slot in its strip (may lie outside the work area when clipped).
fn slot_rect(h: &SimHarness, id: isize) -> Rect {
    let (_, s) = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(id).is_some())
        .unwrap_or_else(|| panic!("window {id} is not in any strip: {:#?}", strip_columns(h)));
    s.rects(96)
        .into_iter()
        .find(|(i, _)| *i == id)
        .map(|(_, r)| r)
        .unwrap_or_else(|| panic!("window {id} has no slot in its strip"))
}

/// The part of `id`'s slot visible on its monitor.
fn visible_tile_rect(h: &SimHarness, id: isize) -> Rect {
    let (_, s) = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(id).is_some())
        .unwrap_or_else(|| panic!("window {id} is not in any strip: {:#?}", strip_columns(h)));
    crate::daemon::clip(slot_rect(h, id), s.area).unwrap_or_else(|| {
        panic!(
            "window {id} is not visible: slot {:?} outside area {:?}",
            slot_rect(h, id),
            s.area
        )
    })
}

/// A point on `target`'s visible tile `frac` of the way along the strip axis. `frac` = 0.76 is past
/// three quarters, where a drop tiles the carried window beside the target.
fn drop_point_on(h: &SimHarness, target: isize, frac: f64) -> (i32, i32) {
    let (_, s) = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(target).is_some())
        .unwrap_or_else(|| panic!("target {target} is not in any strip"));
    let horizontal = s.area.horizontal();
    let v = visible_tile_rect(h, target);
    if horizontal {
        (v.x + (v.w as f64 * frac) as i32, v.y + v.h / 2)
    } else {
        (v.x + v.w / 2, v.y + (v.h as f64 * frac) as i32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Speed {
    Slow,
    Fast,
}

impl Speed {
    fn slow(self) -> bool {
        self == Speed::Slow
    }
    fn name(self) -> &'static str {
        match self {
            Speed::Slow => "slow",
            Speed::Fast => "fast",
        }
    }
}

/// Begins a mouse drag of `id` and moves the window to `to`. Slow: the engine settles after the
/// move-start and after the move. Fast: the move arrives before the move-start was settled.
fn drag_move_to(h: &mut SimHarness, id: isize, to: (i32, i32), speed: Speed) {
    let r = h.rect(id);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    if speed.slow() {
        h.settle_quiet();
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).expect("dragged window exists");
        w.rect.x = to.0 - r.w / 2;
        w.rect.y = to.1 - 10;
        g.cursor = to;
    }
    h.engine.tick().unwrap();
    if speed.slow() {
        h.settle_quiet();
    }
}

/// Drops the drag of `id`; slow settles at once, fast leaves the settle to the caller.
fn drag_drop(h: &mut SimHarness, id: isize, speed: Speed) {
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    if speed.slow() {
        h.settle();
    }
}

/// Position of `id`'s group in the layout, independent of the OS frames.
fn rect_of_json(v: &serde_json::Value) -> Rect {
    Rect {
        x: v["x"].as_i64().unwrap_or(0) as i32,
        y: v["y"].as_i64().unwrap_or(0) as i32,
        w: v["w"].as_i64().unwrap_or(0) as i32,
        h: v["h"].as_i64().unwrap_or(0) as i32,
    }
}

/// A window Planor is expected to manage: visible, not minimized, on the current desktop, plain
/// frame without owner (fullscreen tiles are included: they are only topmost while fullscreen).
fn planor_live_like(w: &crate::backend::sim::SimWindow, desk: u128) -> bool {
    w.visible
        && !w.iconic
        && w.desktop == desk
        && w.thickframe
        && w.owner == 0
        && !w.toolwindow
        && !w.noactivate
        && !w.cloaked
        && !w.elevated
        && !crate::win32::never_tiled_class(&w.class, false)
}

/// The layout guarantees the scenarios assert after settle:
/// 1. no live window is lost: every live window is held by exactly one strip, pinned, or orphan;
///    no owner holds a dead or minimized window;
/// 2. no two visible (unparked) tiles overlap;
/// 3. every visible tile lies inside its monitor work area (the full bounds when fullscreen);
/// 4. the OS foreground is a managed window, and the active strip's focused window is revealed.
///
/// Returns one plain-text message per violation, each naming `case`.
fn layout_problems(h: &SimHarness, case: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let desk = h.engine.desktop;
    let mut owners: Vec<(isize, String)> = Vec::new();
    for ((d, mon), s) in &h.engine.strips {
        if Some(*d) != desk {
            continue;
        }
        let present = h.engine.displays.iter().any(|m| &m.0 == mon);
        for c in &s.columns {
            for &m in &c.members {
                if present {
                    owners.push((m, format!("strip {mon}")));
                } else if !h.engine.orphans.contains(&m) {
                    out.push(format!(
                        "{case}: window {m} on the removed monitor {mon} is neither owned by a present strip nor an orphan"
                    ));
                }
            }
        }
    }
    for &p in &h.engine.pinned {
        owners.push((p, "pinned".to_string()));
    }
    for &o in &h.engine.orphans {
        owners.push((o, "orphan".to_string()));
    }
    for (i, (id, owner)) in owners.clone().iter().enumerate() {
        if owners[..i].iter().any(|(other, _)| other == id) {
            out.push(format!(
                "{case}: window {id} is held twice, also by {owner}"
            ));
        }
    }
    let live: Vec<isize> = {
        let g = h.desktop.0.lock().unwrap();
        let cur = g.current_desktop.unwrap_or(1);
        let mut v: Vec<isize> = g
            .windows
            .values()
            .filter(|w| planor_live_like(w, cur) && !h.engine.skipped.contains(&w.id))
            .map(|w| w.id)
            .collect();
        v.sort_unstable();
        v
    };
    for (id, owner) in &owners {
        let g = h.desktop.0.lock().unwrap();
        match g.windows.get(id) {
            None => out.push(format!(
                "{case}: {owner} still holds window {id}, which is gone"
            )),
            Some(w) if owner != "orphan" && w.iconic => {
                out.push(format!("{case}: {owner} still holds minimized window {id}"))
            }
            _ => {}
        }
    }
    for id in &live {
        if !owners.iter().any(|(o, _)| o == id) {
            out.push(format!(
                "{case}: live window {id} is lost (in no strip, not pinned, not an orphan); strips {:#?}",
                strip_columns(h)
            ));
        }
    }
    // Geometry from the state snapshot: what Planor placed and where the OS frames are.
    let snap = h.state();
    let mut visible: Vec<(isize, Rect)> = Vec::new();
    for tile in snap["tiles"].as_array().into_iter().flatten() {
        let id = tile["id"].as_i64().unwrap_or(0) as isize;
        if tile["pinned"].as_bool() == Some(true) || tile["parked"].as_bool() == Some(true) {
            continue;
        }
        let r = rect_of_json(&tile["expected_rect"]);
        let bound = rect_of_json(&tile["bound"]);
        let mon = tile["monitor"].as_str().unwrap_or("?");
        if !h.engine.displays.iter().any(|m| m.0 == mon) {
            continue; // a strip of a removed monitor: its windows are minimized orphans
        }
        if !inside(r, bound) {
            out.push(format!(
                "{case}: tile {id} on {mon} must lie inside {bound:?}, observed {r:?}"
            ));
        }
        visible.push((id, r));
    }
    for (i, (a, ra)) in visible.iter().enumerate() {
        for (b, rb) in visible[i + 1..].iter() {
            let w = (ra.x + ra.w).min(rb.x + rb.w) - ra.x.max(rb.x);
            let hh = (ra.y + ra.h).min(rb.y + rb.h) - ra.y.max(rb.y);
            if w > 0 && hh > 0 {
                out.push(format!(
                    "{case}: tiles {a} {ra:?} and {b} {rb:?} overlap by {w}x{hh}"
                ));
            }
        }
    }
    let managed: Vec<isize> = owners
        .iter()
        .filter(|(_, owner)| owner != "orphan")
        .map(|(id, _)| *id)
        .collect();
    if !managed.is_empty() {
        let fg = h.desktop.foreground();
        if !managed.contains(&fg) {
            out.push(format!(
                "{case}: expected the foreground to be a managed window {managed:?}, observed {fg}"
            ));
        }
    }
    if let Some(d) = desk
        && h.engine.displays.iter().any(|m| m.0 == h.engine.active)
        && let Some(s) = h.engine.strips.get(&(d, h.engine.active.clone()))
        && !s.columns.is_empty()
    {
        match s.active() {
            None => out.push(format!(
                "{case}: active strip {} has no focused window",
                h.engine.active
            )),
            Some(a) => {
                if s.locate(a).is_none() {
                    out.push(format!(
                        "{case}: focused window {a} is not in strip {}",
                        h.engine.active
                    ));
                }
                if !s.in_view(a) && h.engine.scroll_hold_fg.is_none() {
                    out.push(format!(
                        "{case}: focused window {a} must be revealed on strip {} (offset {}), observed out of view",
                        h.engine.active, s.offset
                    ));
                }
            }
        }
    }
    out
}

/// A SimHarness over an existing fake desktop and recovery journal: this is the path a restarted
/// daemon takes. It restores the journal into `backend`, then builds an engine on the same desktop
/// (mirrors `SimHarness::with_setup` without creating new windows or a new directory).
fn harness_over(
    cfg: toml::Value,
    backend: FakeBackend,
    journal_path: PathBuf,
    dir: PathBuf,
) -> SimHarness {
    let (render_tx, render_rx) = crossbeam_channel::unbounded();
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let (reload_tx, reload_rx) = crossbeam_channel::unbounded();
    let rendered_epoch = Arc::new(AtomicU64::new(0));
    let rendered_overlay = Arc::new(AtomicU64::new(0));
    let desktop_render = backend.clone();
    let epoch_render = rendered_epoch.clone();
    let overlay_render = rendered_overlay.clone();
    let event_render = event_tx.clone();
    let renderer_join = thread::spawn(move || {
        while let Ok(msg) = render_rx.recv() {
            match msg {
                render::Message::Stop(ack) => {
                    let _ = ack.send(());
                    break;
                }
                render::Message::Clear(ack) => {
                    desktop_render.0.lock().unwrap().peeks.clear();
                    let _ = ack.send(());
                }
                render::Message::Warm(_) => {}
                render::Message::OverlayUpdate {
                    update_id,
                    holes,
                    colors,
                    cue,
                    drag_border,
                    ..
                } => {
                    let mut g = desktop_render.0.lock().unwrap();
                    g.overlay_updates += 1;
                    if let Some(last) = g.scenes.last_mut() {
                        last.holes = holes.to_vec();
                        last.tile_colors = colors;
                        last.cue = cue;
                        last.drag_border = drag_border;
                    }
                    drop(g);
                    overlay_render.store(update_id, Ordering::Release);
                }
                render::Message::Scene(scene) => {
                    let rejected = desktop_render.0.lock().unwrap().apply_scene(&scene);
                    if !rejected.is_empty() {
                        let _ = event_render.send(Event::Rejected(scene.epoch, rejected));
                    }
                    epoch_render.store(scene.epoch, Ordering::Release);
                }
            }
        }
    });
    let mut journal = Journal::open(journal_path).unwrap();
    journal.restore(&backend).unwrap();
    let mut engine = Engine::new_for_test(backend.clone(), cfg, journal, render_tx);
    engine.topology();
    if engine.cfg["layout"]["tile_existing_on_startup"].as_bool() == Some(true) {
        engine.scan();
    } else {
        let existing = engine.backend.windows();
        engine.skipped.extend(existing);
    }
    let mut h = SimHarness {
        engine,
        desktop: backend,
        _reload_rx: reload_rx,
        reload_tx,
        event_rx,
        rendered_epoch,
        rendered_overlay,
        renderer_join: Some(renderer_join),
        dir,
        stopped: false,
    };
    h.settle();
    h
}

/// Kills the daemon the way a crash does: the renderer thread stops, the engine is dropped without
/// `Command::Stop` (so the recovery journal and the window rects stay as they are), and the journal
/// directory survives the dropped harness. Returns the desktop, journal path and directory.
fn kill_engine(mut h: SimHarness) -> (FakeBackend, PathBuf, PathBuf) {
    let backend = h.desktop.clone();
    let journal_path = h.engine.journal.path.clone();
    let dir = h.dir.clone();
    let (tx, rx) = crossbeam_channel::bounded(1);
    let _ = h.engine.renderer.send(render::Message::Stop(tx));
    let _ = rx.recv_timeout(Duration::from_secs(2));
    if let Some(j) = h.renderer_join.take() {
        let _ = j.join();
    }
    h.dir = std::env::temp_dir().join(format!("planor-sim-killed-{}", std::process::id()));
    h.stopped = true;
    drop(h);
    (backend, journal_path, dir)
}

fn remove_window(h: &mut SimHarness, id: isize) {
    h.desktop.0.lock().unwrap().windows.remove(&id);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
}

fn minimize_window(h: &mut SimHarness, id: isize) {
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap_or_else(|| panic!("window {id} exists"))
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, id));
}

fn restore_window(h: &mut SimHarness, id: isize, foreground: bool) {
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g
            .windows
            .get_mut(&id)
            .unwrap_or_else(|| panic!("window {id} exists"));
        w.iconic = false;
        w.visible = true;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, id));
    if foreground {
        h.desktop.0.lock().unwrap().foreground = id;
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    }
}

fn foreground(h: &mut SimHarness, id: isize) {
    h.desktop.0.lock().unwrap().foreground = id;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
}

// ---- Scenarios ----

/// 17 windows over three monitors and one burst before a single settle: open 4 (MON0, under the
/// cursor), close 3 (one per monitor), minimize 2 (one per landscape monitor), restore 2 from the
/// taskbar and maximize 1 (on MON1, its click activating it first). After the settle every live
/// window is tiled exactly once, the minimized ones are out of the strips, the closed ones are gone,
/// the restored ones are home on the monitor they came from, the maximized one fills MON1's work
/// area, and nothing overlaps or leaves its work area.
#[test]
fn a_burst_of_opens_closes_minimizes_restores_and_a_maximize_over_three_monitors_keeps_every_window()
 {
    let case = "burst: open 4, close 3, minimize 2, restore 2, maximize 1";
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        five_per_monitor(sim);
        for id in [150, 250] {
            let rect = if id == 150 {
                Rect {
                    x: 200,
                    y: 200,
                    w: 500,
                    h: 300,
                }
            } else {
                Rect {
                    x: 2300,
                    y: 200,
                    w: 500,
                    h: 300,
                }
            };
            let mut w = SimWindow::new(id, rect);
            w.iconic = true;
            sim.add_window(w);
        }
    });
    assert_eq!(
        all_managed(&h),
        (101..=105)
            .chain(201..=205)
            .chain(301..=305)
            .collect::<Vec<isize>>(),
        "{case}: precondition: 15 plain windows tiled, observed {:#?}",
        strip_columns(&h)
    );
    h.desktop.0.lock().unwrap().cursor = (400, 300); // on MON0
    let ops = [
        "open 106..109",
        "close 102, 202, 302",
        "minimize 103, 203",
        "restore 150, 250",
        "maximize 204",
    ];
    let mut done: Vec<&str> = Vec::new();
    let _ = &mut done;
    // Open 4 on MON0 (the cursor's monitor).
    for (n, id) in [106, 107, 108, 109].into_iter().enumerate() {
        h.desktop.0.lock().unwrap().add_window(SimWindow::new(
            id,
            Rect {
                x: 200 + 160 * n as i32,
                y: 300,
                w: 500,
                h: 400,
            },
        ));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        foreground(&mut h, id);
    }
    // Close 3: one per monitor.
    for id in [102, 202, 302] {
        remove_window(&mut h, id);
    }
    // Minimize 2.
    for id in [103, 203] {
        minimize_window(&mut h, id);
    }
    // Restore 2 from the taskbar.
    for id in [150, 250] {
        restore_window(&mut h, id, false);
    }
    // Maximize 1: its title-bar button activates it, then Windows maximizes it.
    foreground(&mut h, 204);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&204)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 204));
    // One settle for the whole burst.
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: after ops {ops:?}: layout problems {problems:#?}"
    );
    let mut want: Vec<isize> = vec![
        101, 104, 105, 201, 204, 205, 301, 303, 304, 305, 106, 107, 108, 109, 150, 250,
    ];
    want.sort_unstable();
    assert_eq!(
        all_managed(&h),
        want,
        "{case}: expected the 16 live windows tiled (103/203 minimized out, 102/202/302 closed), observed {:#?}",
        strip_columns(&h)
    );
    for id in [103, 203] {
        assert!(
            h.desktop.is_iconic(id),
            "{case}: expected minimized window {id} to stay iconic"
        );
        assert!(
            h.engine.strips.values().all(|s| s.locate(id).is_none()),
            "{case}: minimized window {id} must leave the strip: {:#?}",
            strip_columns(&h)
        );
    }
    for id in [102, 202, 302] {
        assert!(
            h.engine.strips.values().all(|s| s.locate(id).is_none()),
            "{case}: closed window {id} must not stay in a strip: {:#?}",
            strip_columns(&h)
        );
    }
    for (id, mon) in [(150, "MON0"), (250, "MON1")] {
        assert!(
            h.engine.strips[&strip_key(mon)].locate(id).is_some(),
            "{case}: expected restored window {id} (its rect is on {mon}) tiled on {mon}, observed {:#?}",
            strip_columns(&h)
        );
    }
    let mon1 = strip_key("MON1");
    assert_eq!(
        h.engine.strips[&mon1].active(),
        Some(204),
        "{case}: expected the maximized window 204 to be the focused column on MON1, observed {:#?}",
        strip_columns(&h)
    );
    let work1 = work_of(&h, "MON1");
    assert_eq!(
        h.rect(204),
        work1,
        "{case}: expected maximized 204 to fill the MON1 work area {work1:?}"
    );
    h.stop_clean();
}

/// Drag 102 from MON0 (landscape) onto the portrait monitor MON2, then back onto MON0, once at
/// slow speed (settle after every step) and once at fast speed (events back to back, one settle at
/// the end). Both runs must end in the same layout: 102 back on MON0, beside the neighbour 103 it
/// was dropped on, the other monitors in their original order, and the same rects for every window.
#[test]
fn cross_monitor_drag_landscape_to_portrait_and_back_ends_in_the_same_layout_at_both_speeds() {
    // Strip columns of every monitor, and the rect of every window.
    type StripColumns = Vec<(String, Vec<Vec<isize>>)>;
    type WindowRects = Vec<(isize, Rect)>;
    fn run(speed: Speed) -> (StripColumns, WindowRects) {
        let case = format!("round trip at {} speed", speed.name());
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, "MON2");
        to_start(&mut h, "MON0");
        focus(&mut h, 102);
        let to = drop_point_on(&h, 302, 0.76);
        drag_move_to(&mut h, 102, to, speed);
        drag_drop(&mut h, 102, speed);
        if speed.slow() {
            assert!(
                h.engine.strips[&strip_key("MON2")].locate(102).is_some(),
                "{case}: expected 102 tiled on the portrait monitor MON2 after the first drop, observed {:#?}",
                strip_columns(&h)
            );
            assert!(
                h.engine.strips[&strip_key("MON0")].locate(102).is_none(),
                "{case}: expected 102 to leave MON0, observed {:#?}",
                strip_columns(&h)
            );
            let mon2 = column_ids(&h, "MON2")
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            let i102 = h.engine.strips[&strip_key("MON2")]
                .locate(102)
                .map(|(c, _)| c)
                .unwrap();
            let i302 = h.engine.strips[&strip_key("MON2")]
                .locate(302)
                .map(|(c, _)| c)
                .unwrap();
            assert!(
                i102.abs_diff(i302) == 1,
                "{case}: expected 102 beside the drop target 302 on MON2, observed columns {mon2:?}"
            );
        }
        let back = drop_point_on(&h, 103, 0.76);
        drag_move_to(&mut h, 102, back, speed);
        drag_drop(&mut h, 102, speed);
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle();
        let problems = layout_problems(&h, &case);
        assert!(
            problems.is_empty(),
            "{case}: layout problems after the round trip: {problems:#?}"
        );
        assert!(
            h.engine.strips[&strip_key("MON0")].locate(102).is_some(),
            "{case}: expected 102 back on MON0 after the return drag, observed {:#?}",
            strip_columns(&h)
        );
        assert_eq!(
            column_ids(&h, "MON2")
                .into_iter()
                .map(|c| c[0])
                .collect::<Vec<_>>(),
            vec![301, 302, 303],
            "{case}: expected MON2 in its original order after 102 left it"
        );
        let order = column_ids(&h, "MON0");
        let i102 = h.engine.strips[&strip_key("MON0")]
            .locate(102)
            .map(|(c, _)| c)
            .unwrap();
        let i103 = h.engine.strips[&strip_key("MON0")]
            .locate(103)
            .map(|(c, _)| c)
            .unwrap();
        assert!(
            i102.abs_diff(i103) == 1,
            "{case}: expected 102 beside the drop target 103 on MON0, observed columns {order:?}"
        );
        let rects: Vec<(isize, Rect)> = [101, 102, 103, 201, 202, 203, 301, 302, 303]
            .into_iter()
            .map(|id| (id, h.rect(id)))
            .collect();
        let out = (strip_columns(&h), rects);
        h.stop_clean();
        out
    }
    let (slow_cols, slow_rects) = run(Speed::Slow);
    let (fast_cols, fast_rects) = run(Speed::Fast);
    assert_eq!(
        fast_cols, slow_cols,
        "round trip slow vs fast: expected the same column order on every monitor: slow {slow_cols:#?}, fast {fast_cols:#?}"
    );
    assert_eq!(
        fast_rects, slow_rects,
        "round trip slow vs fast: expected the same rect for every window: slow {slow_rects:#?}, fast {fast_rects:#?}"
    );
}

/// Two cross-monitor drags sent back to back before a single settle: 102 from MON0 onto the
/// portrait monitor's 302, then 203 from MON1 onto MON0's 101. Both windows must arrive on the
/// destination monitor beside their target, all nine windows stay tiled, and the settle after the
/// burst leaves no overlap and nothing outside a work area.
#[test]
fn two_drags_across_monitors_in_one_burst_keep_every_window_tiled() {
    let case = "burst of two cross-monitor drags: 102 MON0->MON2, 203 MON1->MON0";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let to_portrait = drop_point_on(&h, 302, 0.76);
    drag_move_to(&mut h, 102, to_portrait, Speed::Fast);
    drag_drop(&mut h, 102, Speed::Fast);
    let to_landscape = drop_point_on(&h, 101, 0.76);
    drag_move_to(&mut h, 203, to_landscape, Speed::Fast);
    drag_drop(&mut h, 203, Speed::Fast);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    let mon0 = strip_key("MON0");
    let mon1 = strip_key("MON1");
    let mon2 = strip_key("MON2");
    assert!(
        h.engine.strips[&mon2].locate(102).is_some(),
        "{case}: expected 102 on MON2, observed {:#?}",
        strip_columns(&h)
    );
    assert!(
        h.engine.strips[&mon0].locate(203).is_some(),
        "{case}: expected 203 on MON0, observed {:#?}",
        strip_columns(&h)
    );
    assert!(
        h.engine.strips[&mon0].locate(102).is_none()
            && h.engine.strips[&mon1].locate(203).is_none(),
        "{case}: expected neither dragged window left behind, observed {:#?}",
        strip_columns(&h)
    );
    let (i102, i302) = (
        h.engine.strips[&mon2].locate(102).unwrap().0,
        h.engine.strips[&mon2].locate(302).unwrap().0,
    );
    assert!(
        i102.abs_diff(i302) == 1,
        "{case}: expected 102 beside its drop target 302 on MON2, observed {:#?}",
        strip_columns(&h)
    );
    let (i203, i101) = (
        h.engine.strips[&mon0].locate(203).unwrap().0,
        h.engine.strips[&mon0].locate(101).unwrap().0,
    );
    assert!(
        i203.abs_diff(i101) == 1,
        "{case}: expected 203 beside its drop target 101 on MON0, observed {:#?}",
        strip_columns(&h)
    );
    assert_eq!(
        all_managed(&h).len(),
        9,
        "{case}: expected all nine windows still tiled, observed {:#?}",
        strip_columns(&h)
    );
    h.stop_clean();
}

/// Resize the trailing (inner) edge of a portrait window (301 on MON2, bottom edge up by 140 px) and
/// then the trailing (inner) edge of a landscape window (101 on MON0, right edge left by 140 px) in
/// one burst before a single settle. Both columns keep the dragged length, the neighbours keep theirs
/// (three columns per strip do not fill the work area, so nothing compensates), both windows are on
/// screen at their new size and the layout invariants hold. #204: edges flush with the monitor's outer
/// boundary are not resize handles.
#[test]
fn resizing_a_portrait_edge_and_a_landscape_edge_in_one_burst_resizes_both_columns() {
    let case = "resize burst: portrait 301 then landscape 101";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 301);
    focus(&mut h, 101);
    let r301 = h.rect(301);
    let r101 = h.rect(101);
    let before301 = column_length(&h, "MON2", 301);
    let before302 = column_length(&h, "MON2", 302);
    let before303 = column_length(&h, "MON2", 303);
    let before101 = column_length(&h, "MON0", 101);
    let before102 = column_length(&h, "MON0", 102);
    let before103 = column_length(&h, "MON0", 103);
    assert_eq!(
        before301, r301.h,
        "{case}: precondition: 301's column length is its tile height {r301:?}"
    );
    assert_eq!(
        before101, r101.w,
        "{case}: precondition: 101's column length is its tile width {r101:?}"
    );
    const SHRINK: i32 = 140;
    // 1. Portrait: the bottom (trailing) edge of 301 moves up by SHRINK (inner border).
    h.desktop.0.lock().unwrap().cursor = (r301.x + r301.w / 2, r301.y + r301.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 301));
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&301).unwrap().rect = Rect {
            h: r301.h - SHRINK,
            ..r301
        };
        g.cursor = (r301.x + r301.w / 2, r301.y + r301.h - SHRINK);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 301));
    // 2. Landscape: the right (trailing) edge of 101 moves left by SHRINK (inner border), before any settle.
    h.desktop.0.lock().unwrap().cursor = (r101.x + r101.w / 2, r101.y + r101.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect = Rect {
            w: r101.w - SHRINK,
            ..r101
        };
        g.cursor = (r101.x + r101.w - SHRINK, r101.y + r101.h / 2);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert_eq!(
        column_length(&h, "MON2", 301),
        before301 - SHRINK,
        "{case}: expected the portrait column of 301 at {} after dragging its bottom edge up {SHRINK} px",
        before301 - SHRINK
    );
    assert_eq!(
        column_length(&h, "MON2", 302),
        before302,
        "{case}: portrait columns do not fill the work area, so neighbour 302 must keep its length"
    );
    assert_eq!(
        column_length(&h, "MON2", 303),
        before303,
        "{case}: portrait columns do not fill the work area, so neighbour 303 must keep its length"
    );
    assert_eq!(
        column_length(&h, "MON0", 101),
        before101 - SHRINK,
        "{case}: expected the landscape column of 101 at {} after dragging its right edge left {SHRINK} px",
        before101 - SHRINK
    );
    assert_eq!(
        column_length(&h, "MON0", 102),
        before102,
        "{case}: landscape columns do not fill the work area, so neighbour 102 must keep its length"
    );
    assert_eq!(
        column_length(&h, "MON0", 103),
        before103,
        "{case}: landscape columns do not fill the work area, so neighbour 103 must keep its length"
    );
    assert_eq!(
        h.rect(301).h,
        before301 - SHRINK,
        "{case}: expected 301 on screen at its dragged height {}; rect {:?}",
        before301 - SHRINK,
        h.rect(301)
    );
    assert_eq!(
        h.rect(101).w,
        before101 - SHRINK,
        "{case}: expected 101 on screen at its dragged width {}; rect {:?}",
        before101 - SHRINK,
        h.rect(101)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    h.stop_clean();
}

/// Focus after the focused window closes. On MON0 with five windows, 103 is focused (the strip
/// scrolls to it) and then closed: a neighbour takes focus, is revealed (the strip scrolls again),
/// is the OS foreground and is inside the work area. Then the remaining MON0 windows are closed one
/// by one: when MON0 runs empty the focus moves to a window on another monitor and that strip
/// reveals it.
#[test]
fn focus_after_the_focused_window_closes_is_a_managed_visible_tile() {
    let case = "focus after close: five windows on MON0";
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), five_per_monitor);
    to_start(&mut h, "MON0");
    let key = strip_key("MON0");
    focus(&mut h, 103);
    assert!(
        h.engine.strips[&key].in_view(103),
        "{case}: precondition: 103 is focused and revealed"
    );
    assert!(
        h.engine.strips[&key].offset > 0,
        "{case}: precondition: focusing 103 scrolled MON0, offset {}",
        h.engine.strips[&key].offset
    );
    remove_window(&mut h, 103);
    h.settle();
    let (next, in_view, offset) = {
        let s = &h.engine.strips[&key];
        (
            s.active(),
            s.active().is_some_and(|a| s.in_view(a)),
            s.offset,
        )
    };
    let next = next.unwrap_or_else(|| {
        panic!(
            "{case}: expected MON0 to focus another window after closing 103, observed {:#?}",
            strip_columns(&h)
        )
    });
    assert!(
        next == 102 || next == 104,
        "{case}: expected a neighbour (102 or 104) to take focus, observed {next}"
    );
    assert!(
        in_view,
        "{case}: expected new focus {next} to be revealed on MON0 (offset {offset}), observed out of view"
    );
    assert_eq!(
        h.desktop.foreground(),
        next,
        "{case}: expected the OS foreground to be the new focus {next}"
    );
    assert!(
        inside(h.rect(next), work_of(&h, "MON0")),
        "{case}: expected new focus {next} at {:?} inside the MON0 work area",
        h.rect(next)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems after closing 103: {problems:#?}"
    );
    // Close the rest of MON0 while it holds focus: after the last one focus moves to another monitor.
    for step in 0..4 {
        let cur = h.engine.strips[&key].active().unwrap_or_else(|| {
            panic!(
                "{case}: MON0 ran empty early (step {step}); strips {:#?}",
                strip_columns(&h)
            )
        });
        remove_window(&mut h, cur);
        h.settle();
    }
    let active_mon = h.engine.active.clone();
    assert_ne!(
        active_mon,
        "MON0",
        "{case}: expected focus to leave the now empty MON0, observed active {active_mon}; strips {:#?}",
        strip_columns(&h)
    );
    let other = strip_key(&active_mon);
    let focused = h
        .engine
        .strips
        .get(&other)
        .and_then(|s| s.active())
        .unwrap_or_else(|| {
            panic!(
                "{case}: expected the new active monitor {active_mon} to focus a window, observed {:#?}",
                strip_columns(&h)
            )
        });
    let other_strip = &h.engine.strips[&other];
    assert!(
        other_strip.in_view(focused),
        "{case}: expected {focused} on {active_mon} to be revealed (offset {}), observed out of view",
        other_strip.offset
    );
    assert_eq!(
        h.desktop.foreground(),
        focused,
        "{case}: expected the OS foreground to be {focused} on {active_mon}"
    );
    assert!(
        !h.desktop.is_iconic(focused),
        "{case}: focus {focused} is minimized"
    );
    assert!(
        inside(h.rect(focused), work_of(&h, &active_mon)),
        "{case}: expected focus {focused} at {:?} inside {active_mon}'s work area",
        h.rect(focused)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems after MON0 emptied: {problems:#?}"
    );
    h.stop_clean();
}

/// A monitor is removed while its window 302 has focus (MON1 and MON2 unplugged; the focused
/// window 302 and the windows of those monitors become minimized orphans). Windows activates a
/// window on a remaining monitor as the focused window goes away, here the off-view 104 on MON0.
/// After the topology settle the active monitor must still exist, its focused window must be a
/// revealed, managed tile (the strip scrolls to the off-view 104), the OS foreground, and the
/// windows of the removed monitors must be minimized orphans.
#[test]
fn focus_after_the_focused_monitor_is_removed_lands_on_a_present_monitor_and_reveals() {
    let case = "topology: MON1 and MON2 removed while 302 on MON2 had focus";
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        for i in 0..5 {
            sim.add_window(SimWindow::new(101 + i, many_original_rect(101 + i)));
        }
        sim.add_window(SimWindow::new(201, three_original_rect(201)));
        sim.add_window(SimWindow::new(301, three_original_rect(301)));
        sim.add_window(SimWindow::new(302, three_original_rect(302)));
        sim.foreground = 101;
    });
    to_start(&mut h, "MON0");
    focus(&mut h, 302);
    assert_eq!(
        h.engine.active, "MON2",
        "{case}: precondition: MON2 is the active monitor"
    );
    assert!(
        h.engine.strips[&strip_key("MON2")].in_view(302),
        "{case}: precondition: 302 is revealed on MON2"
    );
    assert!(
        !h.engine.strips[&strip_key("MON0")].in_view(104),
        "{case}: precondition: 104 is out of view on MON0 (offset {}), so focusing it must scroll MON0",
        h.engine.strips[&strip_key("MON0")].offset
    );
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    // Windows activates another window as the focused one is minimized: 104 on MON0.
    h.desktop.0.lock().unwrap().foreground = 104;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 104));
    h.tick_now();
    for id in [201, 301, 302] {
        assert!(
            h.engine.orphans.contains(&id),
            "{case}: expected {id} to be an orphan after its monitor went away, observed orphans {:?}",
            h.engine.orphans
        );
        assert!(
            h.desktop.is_iconic(id),
            "{case}: expected orphan {id} to be minimized while its monitor is gone"
        );
    }
    let active_mon = h.engine.active.clone();
    assert!(
        h.engine.displays.iter().any(|m| m.0 == active_mon),
        "{case}: expected the active monitor {active_mon} to still exist, displays {:?}",
        h.engine.displays
    );
    let key = strip_key(&active_mon);
    let focused = h
        .engine
        .strips
        .get(&key)
        .and_then(|s| s.active())
        .unwrap_or_else(|| {
            panic!(
                "{case}: expected a focused window on the remaining monitor {active_mon}, observed {:#?}",
                strip_columns(&h)
            )
        });
    let strip = &h.engine.strips[&key];
    assert_eq!(
        focused,
        104,
        "{case}: expected 104 (the window Windows activated) focused on {active_mon}, observed {focused}; strips {:#?}",
        strip_columns(&h)
    );
    assert!(
        strip.in_view(focused),
        "{case}: expected the engine's focus {focused} on {active_mon} to be revealed (offset {}), observed out of view",
        strip.offset
    );
    assert!(
        strip.offset > 0,
        "{case}: expected MON0 to scroll to the off-view 104, observed offset {}",
        strip.offset
    );
    assert_eq!(
        h.desktop.foreground(),
        104,
        "{case}: expected the OS foreground to be 104"
    );
    assert!(
        inside(h.rect(104), work_of(&h, "MON0")),
        "{case}: expected 104 at {:?} inside the MON0 work area",
        h.rect(104)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    h.stop_clean();
}

/// Minimize the focused window on a five-window strip, once in landscape (103 on MON0) and once in
/// portrait (303 on MON2). The strip must focus another window, reveal it (the strip scrolls when
/// it is out of view), make it the OS foreground, and drop the minimized window out of the strip.
#[test]
fn focus_after_minimizing_the_focused_window_is_visible_and_the_strip_reveals_it() {
    for (mon, gone) in [("MON0", 103), ("MON2", 303)] {
        let case = format!("minimize focused: {mon} window {gone}");
        let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), five_per_monitor);
        let key = strip_key(mon);
        focus(&mut h, gone);
        assert!(
            h.engine.strips[&key].in_view(gone),
            "{case}: precondition: {gone} is focused and revealed"
        );
        minimize_window(&mut h, gone);
        h.settle();
        let (next, revealed, offset) = {
            let s = &h.engine.strips[&key];
            (
                s.active(),
                s.active().is_some_and(|a| s.in_view(a)),
                s.offset,
            )
        };
        let next = next.unwrap_or_else(|| {
            panic!(
                "{case}: expected {mon} to focus another window after minimizing {gone}, observed {:#?}",
                strip_columns(&h)
            )
        });
        assert_ne!(
            next, gone,
            "{case}: the minimized window must not keep focus"
        );
        assert!(
            h.engine.strips[&key].locate(gone).is_none(),
            "{case}: minimized window {gone} must leave the strip: {:#?}",
            strip_columns(&h)
        );
        assert!(
            revealed,
            "{case}: expected the new focus {next} to be revealed (offset {offset}), observed out of view"
        );
        assert_eq!(
            h.desktop.foreground(),
            next,
            "{case}: expected the OS foreground to be the new focus {next}"
        );
        assert!(
            !h.desktop.is_iconic(next),
            "{case}: the new focus {next} must not be minimized"
        );
        assert!(
            inside(h.rect(next), work_of(&h, mon)),
            "{case}: expected the new focus {next} at {:?} inside {mon}'s work area",
            h.rect(next)
        );
        let problems = layout_problems(&h, &case);
        assert!(
            problems.is_empty(),
            "{case}: layout problems: {problems:#?}"
        );
        h.stop_clean();
    }
}

/// A fullscreen window on a five-window landscape strip (103 on MON0) exits fullscreen: the
/// caption bar is back and the app reports a tile-sized frame. After the exit the window must be
/// back as its strip's focused tile, revealed, the OS foreground, topmost cleared and inside the
/// work area (not covering the taskbar and not left parked).
#[test]
fn focus_after_a_fullscreen_window_exits_is_a_managed_visible_tile_inside_the_work_area() {
    let (mon, id) = ("MON0", 103);
    {
        let case = format!("fullscreen exit: {mon} window {id}");
        let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), five_per_monitor);
        let key = strip_key(mon);
        focus(&mut h, id);
        let bounds = bounds_of(&h, mon);
        let work = work_of(&h, mon);
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&id).unwrap();
            w.rect = bounds;
            w.caption = false;
        }
        h.engine
            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
        h.settle();
        assert_eq!(
            h.engine.strips[&key].fullscreen_id(),
            Some(id),
            "{case}: precondition: the borderless full-monitor window is fullscreen"
        );
        assert_eq!(
            h.rect(id),
            bounds,
            "{case}: precondition: the fullscreen window covers the monitor bounds {bounds:?}"
        );
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&id).unwrap();
            w.caption = true;
            w.rect = Rect {
                x: bounds.x + 40,
                y: bounds.y + 40,
                w: (bounds.w / 2).max(500),
                h: (bounds.h / 2).max(400),
            };
        }
        h.engine
            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
        h.settle();
        assert_eq!(
            h.engine.strips[&key].fullscreen_id(),
            None,
            "{case}: expected the window to leave fullscreen"
        );
        let (act, revealed, offset) = {
            let s = &h.engine.strips[&key];
            (
                s.active(),
                s.active().is_some_and(|a| s.in_view(a)),
                s.offset,
            )
        };
        assert_eq!(
            act,
            Some(id),
            "{case}: expected {id} to stay the focused tile after leaving fullscreen, observed {act:?}; strips {:#?}",
            strip_columns(&h)
        );
        assert!(
            revealed,
            "{case}: expected {id} to be revealed on {mon} (offset {offset}), observed out of view"
        );
        assert_eq!(
            h.desktop.foreground(),
            id,
            "{case}: expected the OS foreground to be {id} after the fullscreen exit"
        );
        assert!(
            !h.desktop.0.lock().unwrap().windows[&id].topmost,
            "{case}: expected topmost cleared after the fullscreen exit"
        );
        let r = h.rect(id);
        assert!(
            inside(r, work),
            "{case}: expected the revealed tile {r:?} inside the work area {work:?}"
        );
        let problems = layout_problems(&h, &case);
        assert!(
            problems.is_empty(),
            "{case}: layout problems: {problems:#?}"
        );
        h.stop_clean();
    }
}

/// Focus walk over a five-window strip on every monitor (right/left on the landscape monitors,
/// down/up on the portrait one), then back to the start. After every key the next column takes
/// focus, the strip reveals it without resizing any tile, the OS foreground follows and the tile
/// lies inside the work area.
#[test]
fn a_focus_walk_over_five_windows_per_monitor_reveals_every_window() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), five_per_monitor);
    for (mon, fwd, back) in [
        ("MON0", "focus_right", "focus_left"),
        ("MON1", "focus_right", "focus_left"),
        ("MON2", "focus_down", "focus_up"),
    ] {
        let case = format!("focus walk: {mon}");
        let key = strip_key(mon);
        to_start(&mut h, mon);
        let order: Vec<isize> = h.engine.strips[&key]
            .columns
            .iter()
            .map(|c| c.members[0])
            .collect();
        assert_eq!(
            order.len(),
            5,
            "{case}: expected five columns on {mon}, observed {order:?}"
        );
        let work = work_of(&h, mon);
        let mut walk = Vec::new();
        for (name, steps) in [
            (&fwd, order.iter().skip(1).copied().collect::<Vec<_>>()),
            (
                &back,
                order.iter().rev().skip(1).copied().collect::<Vec<_>>(),
            ),
        ] {
            for (i, want) in steps.into_iter().enumerate() {
                h.cmd(Command::Key {
                    name: (*name).to_string(),
                });
                h.settle();
                let s = &h.engine.strips[&key];
                assert_eq!(
                    s.active(),
                    Some(want),
                    "{case}: after {name} step {i} expected focus {want}, observed {:?}; strips {:#?}",
                    s.active(),
                    strip_columns(&h)
                );
                assert!(
                    s.in_view(want),
                    "{case}: after {name} step {i} expected focus {want} to be revealed (offset {}), observed out of view",
                    s.offset
                );
                assert_eq!(
                    h.desktop.foreground(),
                    want,
                    "{case}: after {name} step {i} expected the OS foreground to be {want}"
                );
                let r = h.rect(want);
                assert!(
                    inside(r, work),
                    "{case}: after {name} step {i} expected focus {want} at {r:?} inside the work area {work:?}"
                );
                walk.push((name, want));
                let problems = layout_problems(&h, &case);
                assert!(
                    problems.is_empty(),
                    "{case}: after {name} to {want}: layout problems {problems:#?}"
                );
            }
        }
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(order[0]),
            "{case}: expected the walk back to end on the first window {}, walk {walk:?}",
            order[0]
        );
        assert_eq!(
            h.engine.strips[&key].offset, 0,
            "{case}: expected the strip back at its start after walking back, walk {walk:?}"
        );
    }
    h.stop_clean();
}

/// Scroll a strip with three fingers (no autofocus, so the OS foreground stays on the window that
/// already had it), then bounce the foreground through an unmanaged window (a popup or the note
/// box) and back, once on the landscape monitor and once on the portrait monitor. The scrolled
/// offset must survive the bounce and the strip must still hold every window.
#[test]
fn scroll_position_survives_an_unmanaged_foreground_bounce_on_both_orientations() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    for (mon, from, to, steps) in [
        ("MON0", (500.0, 200.0), (250.0, 200.0), 10),
        ("MON2", (200.0, 400.0), (200.0, 150.0), 10),
    ] {
        let case = format!("scroll bounce: {mon}");
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg.clone(), three_per_monitor);
        let key = strip_key(mon);
        to_start(&mut h, mon);
        let held = h.engine.strips[&key].active().unwrap();
        assert_eq!(
            h.desktop.foreground(),
            held,
            "{case}: precondition: the OS foreground is the strip's focused window {held}"
        );
        swipe(&mut h, 3, from, to, steps);
        h.engine.inertia = None;
        if h.engine.settle.is_some() {
            h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
        }
        for _ in 0..4 {
            h.engine.tick().unwrap();
        }
        let scrolled = h.engine.strips[&key].offset;
        assert!(
            scrolled > 0,
            "{case}: expected the three-finger swipe to scroll {mon}, observed offset {scrolled}"
        );
        assert_eq!(
            h.desktop.foreground(),
            held,
            "{case}: three-finger scroll without autofocus must leave the OS foreground on {held}"
        );
        // An unmanaged window (a context menu, the note box) takes the foreground and gives it back.
        h.desktop.0.lock().unwrap().foreground = 999;
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 999));
        h.settle();
        h.desktop.0.lock().unwrap().foreground = held;
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, held));
        h.settle();
        for _ in 0..3 {
            h.engine.tick().unwrap();
        }
        assert_eq!(
            h.engine.strips[&key].offset, scrolled,
            "{case}: expected the scrolled offset {scrolled} to survive the unmanaged foreground bounce (returning to the window that already had the foreground), observed {}",
            h.engine.strips[&key].offset
        );
        let problems = layout_problems(&h, &case);
        assert!(
            problems.is_empty(),
            "{case}: layout problems: {problems:#?}"
        );
        h.stop_clean();
    }
}

/// Stop the daemon while a window is being dragged across monitors: `Command::Stop` during the
/// drag must restore every window to its pre-Planor rectangle (the dragged one included, at the
/// cursor) and clear the recovery journal.
#[test]
fn stop_during_a_drag_restores_every_window_and_clears_the_recovery_journal() {
    let case = "stop during a drag of 102 toward MON1";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let journal_path = h.engine.journal.path.clone();
    assert!(
        journal_path.exists(),
        "{case}: precondition: the recovery journal exists while the daemon runs"
    );
    mouse_hold(&mut h, 102, (2500, 400));
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == 102),
        "{case}: precondition: 102 is being dragged, observed {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    let moved = h.rect(102);
    assert_ne!(
        moved,
        three_original_rect(102),
        "{case}: precondition: the dragged window left its pre-Planor rect"
    );
    h.stop_clean();
    assert!(
        !journal_path.exists(),
        "{case}: expected the recovery journal removed after a clean stop"
    );
    assert!(
        h.engine.journal.entries.is_empty(),
        "{case}: expected no recovery entries left, observed {:?}",
        h.engine.journal.entries.keys().collect::<Vec<_>>()
    );
    for id in [101, 102, 103, 201, 202, 203, 301, 302, 303] {
        let want = three_original_rect(id);
        let got = h.rect(id);
        assert_eq!(
            got, want,
            "{case}: expected window {id} restored to its pre-Planor rect {want:?} after the stop during the drag"
        );
        assert!(
            !h.desktop.is_iconic(id),
            "{case}: expected window {id} not minimized after the stop"
        );
    }
    assert!(
        !h.desktop.0.lock().unwrap().windows[&102].topmost,
        "{case}: the dragged window must not stay topmost after the stop"
    );
}

/// Kill the daemon (drop the engine without `Stop`) while one window is minimized and the strip is
/// scrolled, then start a new harness over the same desktop and the same recovery journal with
/// `tile_existing_on_startup = false`. The journal must restore every window to its pre-Planor
/// rectangle, un-minimize the minimized window, and be cleared afterwards.
#[test]
fn a_killed_engine_restores_every_window_when_a_new_harness_opens_the_same_journal() {
    let case = "kill and recover over the same journal";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    minimize_window(&mut h, 103);
    h.settle();
    assert!(
        h.desktop.is_iconic(103),
        "{case}: precondition: 103 is minimized before the kill"
    );
    assert!(
        h.engine.journal.path.exists(),
        "{case}: precondition: the recovery journal exists before the kill"
    );
    let before_restart: Vec<(isize, Rect)> = [101, 102, 201, 301]
        .into_iter()
        .map(|id| (id, h.rect(id)))
        .collect();
    for (id, r) in &before_restart {
        assert_ne!(
            *r,
            three_original_rect(*id),
            "{case}: precondition: {id} was moved by Planor before the kill"
        );
    }
    let (backend, journal_path, dir) = kill_engine(h);
    assert!(
        journal_path.exists(),
        "{case}: a killed daemon leaves its recovery journal behind"
    );
    let mut restart_cfg = note_cfg();
    restart_cfg["layout"]["tile_existing_on_startup"] = toml::Value::Boolean(false);
    let mut h2 = harness_over(restart_cfg, backend, journal_path.clone(), dir);
    let problems = layout_problems(&h2, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems after the restart: {problems:#?}"
    );
    assert!(
        !journal_path.exists(),
        "{case}: expected the restarted daemon to clear the journal after restoring every window"
    );
    assert!(
        h2.engine.strips.is_empty(),
        "{case}: with tile_existing_on_startup = false the restart must not re-tile the restored windows, observed {:#?}",
        strip_columns(&h2)
    );
    for id in [101, 102, 103, 201, 202, 203, 301, 302, 303] {
        let want = three_original_rect(id);
        let got = h2.rect(id);
        assert_eq!(
            got, want,
            "{case}: expected window {id} restored to its pre-Planor rect {want:?} by the restart"
        );
        assert!(
            !h2.desktop.is_iconic(id),
            "{case}: expected the restored window {id} not minimized"
        );
    }
    h2.stop_clean();
}

/// A torn-off browser-tab window appears under the held mouse button (201 on MON0) and is therefore
/// carried, not tiled. The daemon is killed while it is in flight and a new harness starts on the
/// same desktop with the button still held and the cursor still inside the torn window: the torn
/// window must stay unmanaged until the button is released, and must then be tiled with all the
/// other windows, while the nine journal windows are restored and tiled again.
#[test]
fn a_restart_with_a_held_born_window_in_flight_keeps_it_held_until_the_button_is_released() {
    let case = "restart with the held-born window 401 in flight";
    let torn = Rect {
        x: 38,
        y: 58,
        w: 1200,
        h: 800,
    };
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let neighbours: Vec<(isize, Rect)> = [101, 102, 103]
        .into_iter()
        .map(|id| (id, h.rect(id)))
        .collect();
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (torn.x + 300, torn.y + 20);
        g.add_window(SimWindow::new(401, torn));
    }
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 401));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 401));
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 401));
    h.settle_quiet();
    assert!(
        h.engine.strips.values().all(|s| s.locate(401).is_none()),
        "{case}: precondition: a window carried under the held button must not be tiled yet, observed {:#?}",
        strip_columns(&h)
    );
    assert_eq!(
        h.rect(401),
        torn,
        "{case}: precondition: the carried window keeps the rect the app gave it"
    );
    for (id, r) in &neighbours {
        assert_eq!(
            h.rect(*id),
            *r,
            "{case}: precondition: neighbour {id} does not reflow for a window that is still carried"
        );
    }
    let (backend, journal_path, dir) = kill_engine(h);
    let mut h2 = harness_over(note_cfg(), backend, journal_path, dir);
    // The button is still down and the cursor is still inside the torn window: it is still carried.
    assert!(
        h2.engine.strips.values().all(|s| s.locate(401).is_none()),
        "{case}: expected the torn-off window 401 to stay unmanaged after the restart while the mouse button is still held, observed it tiled: {:#?}",
        strip_columns(&h2)
    );
    assert_eq!(
        h2.rect(401),
        torn,
        "{case}: expected the carried window 401 at the rect the app gave it {torn:?} after the restart"
    );
    // The nine original windows are restored and re-tiled by the new daemon.
    let restored = all_managed(&h2);
    assert_eq!(
        restored.len(),
        9,
        "{case}: expected the nine windows restored and re-tiled after the restart, observed {restored:?}; strips {:#?}",
        strip_columns(&h2)
    );
    // The button goes up and the move loop ends: the window is managed and every window is tiled.
    // The release grace (150 ms) is moved into the past as the existing held-birth test does.
    {
        let mut g = h2.desktop.0.lock().unwrap();
        g.keys_down.remove(&0x01);
    }
    h2.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 401));
    // The event polled the button and saw the release: the grace starts now. Move it into the past.
    h2.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h2.engine.expire_timers_for_test();
    h2.engine.tick().unwrap();
    h2.settle();
    assert!(
        h2.engine.strips.values().any(|s| s.locate(401).is_some()),
        "{case}: expected 401 tiled once the button was released, observed {:#?}",
        strip_columns(&h2)
    );
    assert_eq!(
        all_managed(&h2).len(),
        10,
        "{case}: expected all ten windows tiled after the release, observed {:#?}",
        strip_columns(&h2)
    );
    let problems = layout_problems(&h2, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems after the release: {problems:#?}"
    );
    h2.stop_clean();
}

/// One burst with three things at once on three monitors: 102 goes fullscreen on MON0, the
/// foreground moves to the off-view 303 on MON2 (the portrait strip scrolls to reveal it) and 202 is
/// dragged across MON1 onto the visible 203. After the single settle the fullscreen window still
/// covers the MON0 bounds, MON2 is still scrolled to 303, the dragged window is beside its drop
/// target on MON1 and is the focus, and all nine windows are tiled.
#[test]
fn fullscreen_on_one_monitor_while_another_scrolls_and_a_window_is_dragged() {
    let case = "simultaneous: fullscreen 102 on MON0, reveal 303 on MON2, drag 202 on MON1";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    // The setup leaves MON1 scrolled to its last columns: 202 and 203 are on screen there.
    assert!(
        h.engine.strips[&strip_key("MON1")].in_view(202),
        "{case}: precondition: 202 is visible on MON1"
    );
    let r202 = h.rect(202);
    let to = drop_point_on(&h, 203, 0.76);
    h.desktop.0.lock().unwrap().cursor = (r202.x + r202.w / 2, r202.y + 10);
    // 1. Enter fullscreen on MON0.
    let bounds0 = bounds_of(&h, "MON0");
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds0;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    // 2. Focus 303 on the portrait monitor: the strip must scroll to it.
    foreground(&mut h, 303);
    // 3. Grabbing 202 activates it; then drag it onto the far side of 203, before any settle.
    foreground(&mut h, 202);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 202));
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&202).unwrap();
        w.rect.x = to.0 - r202.w / 2;
        w.rect.y = to.1 - 10;
        g.cursor = to;
    }
    h.engine.tick().unwrap();
    assert!(
        matches!(
            h.engine.drag.as_ref().map(|d| (d.phase, d.destination.clone(), d.moved, d.resizing)),
            Some((crate::daemon::DragPhase::PastThreeQuarters { target: 203, .. }, Some((1, ref m)), true, false)) if m == "MON1"
        ),
        "{case}: expected the drag of 202 aimed at the far side of 203 on MON1, observed {:?}",
        h.engine
            .drag
            .as_ref()
            .map(|d| (d.phase, d.destination.clone(), d.moved, d.resizing))
    );
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 202));
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    let mon0 = strip_key("MON0");
    let mon1 = strip_key("MON1");
    let mon2 = strip_key("MON2");
    assert_eq!(
        h.engine.strips[&mon0].fullscreen_id(),
        Some(102),
        "{case}: expected 102 still fullscreen on MON0, observed {:?}; strips {:#?}",
        h.engine.strips[&mon0].fullscreen_id(),
        strip_columns(&h)
    );
    assert_eq!(
        h.rect(102),
        bounds0,
        "{case}: expected the fullscreen window to still cover the MON0 bounds {bounds0:?}"
    );
    assert!(
        h.engine.strips[&mon2].in_view(303),
        "{case}: expected 303 on MON2 to stay revealed after the scroll (offset {}), observed out of view",
        h.engine.strips[&mon2].offset
    );
    assert!(
        h.engine.strips[&mon2].offset > 0,
        "{case}: expected the MON2 strip scrolled to 303, offset {}",
        h.engine.strips[&mon2].offset
    );
    assert!(
        h.engine.strips[&mon1].locate(202).is_some(),
        "{case}: expected 202 still tiled on MON1, observed {:#?}",
        strip_columns(&h)
    );
    let i202 = h.engine.strips[&mon1].locate(202).unwrap().0;
    let i203 = h.engine.strips[&mon1].locate(203).unwrap().0;
    assert!(
        i202.abs_diff(i203) == 1,
        "{case}: expected 202 beside its drop target 203 on MON1, observed {:#?}",
        strip_columns(&h)
    );
    assert_eq!(
        h.engine.active, "MON1",
        "{case}: expected the drop to leave MON1 active"
    );
    assert_eq!(
        h.engine.strips[&mon1].active(),
        Some(202),
        "{case}: expected the dropped window 202 focused on MON1, observed {:#?}",
        strip_columns(&h)
    );
    assert!(
        h.engine.strips[&mon1].in_view(202),
        "{case}: expected the dropped 202 revealed on MON1 (offset {}), observed out of view",
        h.engine.strips[&mon1].offset
    );
    assert_eq!(
        h.desktop.foreground(),
        202,
        "{case}: expected the OS foreground to be the dropped window 202"
    );
    assert_eq!(
        all_managed(&h).len(),
        9,
        "{case}: expected all nine windows tiled, observed {:#?}",
        strip_columns(&h)
    );
    h.stop_clean();
}

/// While 101 is being dragged on MON0 the user clicks the taskbar button of another window (202 on
/// MON1): Windows minimizes 202 and later restores it. The drag of 101 must survive both clicks,
/// 202 must leave and re-enter its strip, and the drop of 101 beside 102 must leave every window
/// tiled with the invariants holding.
#[test]
fn a_taskbar_click_minimizing_and_restoring_another_window_during_a_drag_keeps_the_drag() {
    let case = "taskbar click on 202 while 101 is dragged";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let r102 = h.rect(102);
    mouse_hold(&mut h, 101, (r102.x + r102.w / 2, r102.y + r102.h / 2));
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == 101),
        "{case}: precondition: 101 is being dragged, observed {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    // Taskbar click on 202: Windows minimizes it.
    minimize_window(&mut h, 202);
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == 101),
        "{case}: expected the drag of 101 to survive minimizing another window, observed drag {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    assert!(
        h.engine.strips[&strip_key("MON1")].locate(202).is_none(),
        "{case}: minimized 202 must leave its strip: {:#?}",
        strip_columns(&h)
    );
    // Taskbar click on 202 again: Windows restores it while 101 is still carried.
    restore_window(&mut h, 202, false);
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == 101),
        "{case}: expected the drag of 101 to survive restoring 202, observed drag {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    // Drop 101 beside 102.
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    for id in [101, 202] {
        assert!(
            h.engine.strips.values().any(|s| s.locate(id).is_some()),
            "{case}: expected {id} tiled after the drag and the taskbar clicks, observed {:#?}",
            strip_columns(&h)
        );
    }
    assert!(
        !h.desktop.is_iconic(202),
        "{case}: expected 202 restored, not minimized"
    );
    let mon0 = strip_key("MON0");
    let i101 = h.engine.strips[&mon0].locate(101).unwrap().0;
    let i102 = h.engine.strips[&mon0].locate(102).unwrap().0;
    assert!(
        i101.abs_diff(i102) == 1,
        "{case}: expected the dropped 101 beside its drop target 102, observed {:#?}",
        strip_columns(&h)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    h.stop_clean();
}

/// The user clicks the taskbar button of the window that is being dragged (101): Windows minimizes
/// it, which must end the drag, and restores it, which must tile it again and focus it. Afterwards
/// nothing is left dragging, all nine windows are tiled and the invariants hold.
#[test]
fn a_taskbar_click_minimizing_the_dragged_window_ends_its_drag_and_restore_tiles_it_again() {
    let case = "taskbar click minimizing the dragged 101";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let r102 = h.rect(102);
    mouse_hold(&mut h, 101, (r102.x + r102.w / 2, r102.y + r102.h / 2));
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.id == 101),
        "{case}: precondition: 101 is being dragged"
    );
    // The mouse goes to MON0's taskbar (y 1160..1200) and the button is released: the drag ends.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.remove(&0x01);
        g.cursor = (960, 1176);
    }
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    minimize_window(&mut h, 101);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    assert!(
        h.engine.drag.is_none(),
        "{case}: expected the drag of 101 to end when its window is minimized, observed {:?}",
        h.engine.drag.as_ref().map(|d| d.id)
    );
    assert!(
        h.engine.strips.values().all(|s| s.locate(101).is_none()),
        "{case}: minimized 101 must leave the strip: {:#?}",
        strip_columns(&h)
    );
    // The user clicks the taskbar button again (well over the 250 ms close handoff): Windows
    // restores and activates 101.
    h.engine.close_handoff_fg = None;
    restore_window(&mut h, 101, true);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let k = h.engine.owning(101).unwrap_or_else(|| {
        panic!(
            "{case}: expected restored 101 to be tiled again, observed {:#?}",
            strip_columns(&h)
        )
    });
    assert!(
        h.engine.displays.iter().any(|m| m.0 == k.1),
        "{case}: restored 101 must be tiled on a connected monitor, observed {:?}",
        k.1
    );
    let (act, revealed, offset) = {
        let s = &h.engine.strips[&k];
        (
            s.active(),
            s.active().is_some_and(|a| s.in_view(a)),
            s.offset,
        )
    };
    assert_eq!(
        h.engine.active, k.1,
        "{case}: expected {} active after 101 was restored there",
        k.1
    );
    assert_eq!(
        act,
        Some(101),
        "{case}: expected restored 101 selected on {}, observed {act:?}; strips {:#?}",
        k.1,
        strip_columns(&h)
    );
    assert!(
        revealed,
        "{case}: expected restored 101 revealed on {} (offset {offset}), observed out of view",
        k.1
    );
    assert_eq!(
        h.desktop.foreground(),
        101,
        "{case}: expected the OS foreground to be the restored 101"
    );
    assert_eq!(
        all_managed(&h).len(),
        9,
        "{case}: expected all nine windows tiled again, observed {:#?}",
        strip_columns(&h)
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    h.stop_clean();
}

/// An overlay hole and the borders must stay clear of unmanaged windows through a burst: a context
/// menu (class `#32768`, topmost tool window) and a file-copy dialog (`OperationStatusWindow`) are
/// open while 4 windows open, close, minimize and maximize across three monitors before one
/// settle. The last scene drawn must cut out both rectangles as holes, both windows stay unmanaged,
/// and the tiles keep their invariants.
#[test]
fn overlay_holes_keep_context_menus_and_the_copy_dialog_clear_during_a_burst() {
    let case = "overlay holes during a burst";
    let menu_rect = Rect {
        x: 500,
        y: 300,
        w: 220,
        h: 300,
    };
    let copy_rect = Rect {
        x: 900,
        y: 200,
        w: 480,
        h: 160,
    };
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        three_per_monitor(sim);
        let mut menu = SimWindow::new(950, menu_rect);
        menu.class = "#32768".into();
        menu.topmost = true;
        menu.toolwindow = true;
        sim.add_window(menu);
        let mut copy = SimWindow::new(951, copy_rect);
        copy.class = "OperationStatusWindow".into();
        sim.add_window(copy);
        sim.foreground = 102;
    });
    assert!(
        h.engine
            .strips
            .values()
            .all(|s| s.locate(950).is_none() && s.locate(951).is_none()),
        "{case}: precondition: the context menu and the copy dialog are never tiled, observed {:#?}",
        strip_columns(&h)
    );
    h.desktop.0.lock().unwrap().cursor = (2500, 300); // MON1
    // Burst: open 106 on MON1, close 103, minimize 203, maximize 201 (its click activating it).
    h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        106,
        Rect {
            x: 2400,
            y: 300,
            w: 600,
            h: 400,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 106));
    foreground(&mut h, 106);
    remove_window(&mut h, 103);
    minimize_window(&mut h, 203);
    foreground(&mut h, 201);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 201));
    // The menu and the copy dialog stay unmanaged.
    assert!(
        h.engine
            .strips
            .values()
            .all(|s| s.locate(103).is_none() && s.locate(950).is_none() && s.locate(951).is_none()),
        "{case}: after the burst the closed 103 and the two popups must not be in any strip: {:#?}",
        strip_columns(&h)
    );
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .expect("a scene was drawn")
        .holes
        .clone();
    assert!(
        holes.contains(&menu_rect),
        "{case}: expected the context menu {menu_rect:?} cut out as an overlay hole after the burst, observed holes {holes:?}"
    );
    assert!(
        holes.contains(&copy_rect),
        "{case}: expected the copy dialog {copy_rect:?} cut out as an overlay hole after the burst, observed holes {holes:?}"
    );
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    assert!(
        h.engine
            .strips
            .values()
            .all(|s| s.locate(950).is_none() && s.locate(951).is_none()),
        "{case}: the popups must stay unmanaged after the burst: {:#?}",
        strip_columns(&h)
    );
    h.stop_clean();
}

/// A window that refuses smaller widths (`min_enforced_w`) in a fast burst: the app reports a
/// rejected frame, Planor grows that column to the width the window insists on and keeps the
/// focused tile on screen. Run on MON0 (refusing 1100 px) and on MON1 (refusing 1500 px) while
/// other windows open, close and minimize around it before one settle. The refusing window must
/// end inside its monitor's work area at the size it insists on, and no tile may overlap or lie
/// outside its work area.
#[test]
fn a_window_refusing_its_size_in_a_fast_burst_still_ends_inside_the_work_area() {
    for (mon, id, refuse) in [("MON0", 102, 1100), ("MON1", 202, 1500)] {
        let case = format!("refused size in a burst: {mon} window {id} insists on {refuse} px");
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            five_per_monitor(sim);
            sim.windows.get_mut(&id).unwrap().min_enforced_w = refuse;
        });
        let mon_id = if mon == "MON0" { 101 } else { 201 };
        focus(&mut h, id);
        assert!(
            h.engine.strips[&strip_key(mon)].in_view(id),
            "{case}: precondition: {id} is focused and revealed"
        );
        // Fast burst: the app refuses its tile size, another window opens on the same monitor, a
        // neighbour closes and a window on another monitor is minimized, all before one settle.
        let work = work_of(&h, mon);
        let cursor = (work.x + 80, work.y + 80);
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.cursor = cursor;
            g.add_window(SimWindow::new(
                150,
                Rect {
                    x: work.x + 40,
                    y: work.y + 60,
                    w: 600,
                    h: 420,
                },
            ));
        }
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 150));
        foreground(&mut h, 150);
        foreground(&mut h, id);
        let neighbour = mon_id + 2;
        remove_window(&mut h, neighbour);
        minimize_window(&mut h, 303);
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle();
        let problems = layout_problems(&h, &case);
        assert!(
            problems.is_empty(),
            "{case}: layout problems after the burst: {problems:#?}"
        );
        let r = h.rect(id);
        assert!(
            r.w >= refuse,
            "{case}: expected the refusing window {id} to end at least {refuse} px wide, observed {r:?}"
        );
        assert!(
            inside(r, work),
            "{case}: expected the refusing window {id} at {r:?} inside the {mon} work area {work:?}"
        );
        assert_eq!(
            column_length(&h, mon, id),
            refuse,
            "{case}: expected the column of {id} grown to the refused width {refuse}, observed {}",
            column_length(&h, mon, id)
        );
        let s = &h.engine.strips[&strip_key(mon)];
        assert!(
            s.in_view(id),
            "{case}: expected the refused-size window {id} to be revealed (offset {}), observed out of view",
            s.offset
        );
        h.stop_clean();
    }
}

/// Stop the daemon while a three-finger scroll has just lifted and its settle is still pending:
/// every window must be restored to its pre-Planor rectangle (mid-scroll positions included) and
/// the recovery journal must be cleared.
#[test]
fn stop_during_a_pending_scroll_settle_restores_every_window() {
    let case = "stop while a scroll settle is pending on MON0";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let journal_path = h.engine.journal.path.clone();
    to_start(&mut h, "MON0");
    swipe(&mut h, 3, (900.0, 200.0), (600.0, 200.0), 10);
    assert!(
        h.engine.settle.is_some(),
        "{case}: precondition: the lift left a scroll settle pending"
    );
    let mid = h.rect(101);
    assert_ne!(
        mid,
        three_original_rect(101),
        "{case}: precondition: the scrolled window left its pre-Planor rect"
    );
    h.stop_clean();
    assert!(
        !journal_path.exists(),
        "{case}: expected the recovery journal removed after the stop"
    );
    for id in [101, 102, 103, 201, 202, 203, 301, 302, 303] {
        let want = three_original_rect(id);
        let got = h.rect(id);
        assert_eq!(
            got, want,
            "{case}: expected window {id} restored to its pre-Planor rect {want:?} after the stop during the pending scroll settle"
        );
    }
}

/// Fifteen windows over three monitors with a burst that mixes a scroll, a minimize, a
/// cross-monitor drag, two opens and a maximize, all before one settle. After the settle 102 lies
/// on the portrait monitor beside the 304 it was dropped on, the two new windows landed on the
/// portrait monitor, 201 is minimized out of its strip, 204 is the maximized, focused tile on MON1,
/// and no window is lost, overlaps or leaves its work area.
#[test]
fn a_burst_of_scroll_minimize_drag_open_and_maximize_over_fifteen_windows_keeps_the_layout() {
    let case = "fifteen windows: burst of reveal 305, minimize 201, drag 102 to MON2, open 150 and 151, maximize 204";
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), five_per_monitor);
    to_start(&mut h, "MON0");
    to_start(&mut h, "MON2");
    focus(&mut h, 102);
    // 1. Focus the far window 305 on the portrait monitor: the strip scrolls to reveal it.
    foreground(&mut h, 305);
    // 2. Minimize 201 on MON1.
    minimize_window(&mut h, 201);
    // 3. Drag 102 onto the now visible 304 on the portrait monitor (it is the column just above 305).
    assert!(
        h.engine.strips[&strip_key("MON2")].in_view(304),
        "{case}: expected 304 visible on the scrolled portrait strip, offset {}",
        h.engine.strips[&strip_key("MON2")].offset
    );
    let to = drop_point_on(&h, 304, 0.76);
    drag_move_to(&mut h, 102, to, Speed::Fast);
    drag_drop(&mut h, 102, Speed::Fast);
    // 4. Two new windows open under the cursor (now on the portrait monitor).
    for id in [150, 151] {
        h.desktop.0.lock().unwrap().add_window(SimWindow::new(
            id,
            Rect {
                x: -1000,
                y: 300,
                w: 500,
                h: 400,
            },
        ));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        foreground(&mut h, id);
    }
    // 5. Maximize 204 on MON0 (its click activates it).
    foreground(&mut h, 204);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&204)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 204));
    // One settle for everything.
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    let problems = layout_problems(&h, case);
    assert!(
        problems.is_empty(),
        "{case}: layout problems: {problems:#?}"
    );
    let mon1 = strip_key("MON1");
    let mon2 = strip_key("MON2");
    assert!(
        h.engine.strips[&mon2].locate(102).is_some(),
        "{case}: expected 102 transferred to MON2, observed {:#?}",
        strip_columns(&h)
    );
    let i102 = h.engine.strips[&mon2].locate(102).unwrap().0;
    let i304 = h.engine.strips[&mon2].locate(304).unwrap().0;
    assert!(
        i102.abs_diff(i304) == 1,
        "{case}: expected 102 beside its drop target 304 on MON2, observed {:#?}",
        strip_columns(&h)
    );
    for id in [150, 151] {
        assert!(
            h.engine.strips[&mon2].locate(id).is_some(),
            "{case}: expected the new window {id} (opened on the cursor's monitor) tiled on MON2, observed {:#?}",
            strip_columns(&h)
        );
    }
    assert!(
        h.desktop.is_iconic(201) && h.engine.strips.values().all(|s| s.locate(201).is_none()),
        "{case}: expected 201 minimized out of its strip, observed {:#?}",
        strip_columns(&h)
    );
    assert_eq!(
        h.engine.active, "MON1",
        "{case}: expected the maximize of 204 (a MON1 window) to leave MON1 active"
    );
    let (act, revealed) = {
        let s = &h.engine.strips[&mon1];
        (s.active(), s.active().is_some_and(|a| s.in_view(a)))
    };
    assert_eq!(
        act,
        Some(204),
        "{case}: expected 204 focused on MON1, observed {act:?}; strips {:#?}",
        strip_columns(&h)
    );
    assert!(
        revealed,
        "{case}: expected maximized 204 revealed on MON1 (offset {}), observed out of view",
        h.engine.strips[&mon1].offset
    );
    let work1 = work_of(&h, "MON1");
    assert_eq!(
        h.rect(204),
        work1,
        "{case}: expected maximized 204 to fill the MON1 work area {work1:?}"
    );
    assert_eq!(
        h.desktop.foreground(),
        204,
        "{case}: expected the OS foreground to be 204"
    );
    let mut want: Vec<isize> = vec![
        101, 103, 104, 105, 202, 203, 204, 205, 301, 302, 303, 304, 305, 102, 150, 151,
    ];
    want.sort_unstable();
    assert_eq!(
        all_managed(&h),
        want,
        "{case}: expected 16 windows tiled (201 minimized, 102 moved to MON2, 150 and 151 opened), observed {:#?}",
        strip_columns(&h)
    );
    let _ = mon1;
    h.stop_clean();
}

/// A seeded, reproducible input fuzz with animation enabled (animation.enabled and
/// native_replacement on, 180 ms): 300 steps per seed mixing key commands and window events (open,
/// close, minimize, restore, maximize, drag across monitors, resize, bursts of two events) on the
/// three-monitor rig. After every step the engine ticks, settles, and the layout invariants must
/// hold: no live window lost, no two visible tiles overlap, every visible tile inside its monitor
/// work area, the foreground a managed window and the focused window revealed. The seed and the
/// step list are printed on failure.
#[test]
fn seeded_random_keys_and_window_events_with_animation_keep_every_invariant() {
    fn run(seed: u64, history: &std::cell::RefCell<Vec<String>>) {
        let mut cfg = note_cfg();
        cfg["animation"]["enabled"] = toml::Value::Boolean(true);
        cfg["animation"]["native_replacement"] = toml::Value::Boolean(true);
        cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
        for i in 0..5 {
            cfg["animation"][match i {
                0 => "open_close",
                1 => "resize",
                2 => "drag_reflow",
                3 => "stack_switch",
                _ => "scroll",
            }] = toml::Value::Boolean(true);
        }
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, five_per_monitor);
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                self.0 >> 11
            }
            fn below(&mut self, n: u64) -> u64 {
                if n == 0 { 0 } else { self.next() % n }
            }
        }
        fn pick_ids(rng: &mut Lcg, ids: &[isize]) -> Option<isize> {
            if ids.is_empty() {
                None
            } else {
                Some(ids[(rng.below(ids.len() as u64)) as usize])
            }
        }
        let mon_names = ["MON0", "MON1", "MON2"];
        let keys = [
            "focus_left",
            "focus_right",
            "focus_up",
            "focus_down",
            "move_left",
            "move_right",
            "stack_toggle",
            "focus_monitor_next",
            "focus_monitor_prev",
            "toggle_group_mode",
        ];
        let mut rng = Lcg(seed);
        let mut next_id = 400isize;
        for step in 0..300 {
            let action = rng.below(12);
            let what: String = match action {
                0..=2 => {
                    let name = keys[rng.below(keys.len() as u64) as usize];
                    h.cmd(Command::Key { name: name.into() });
                    format!("key {name}")
                }
                3..=4 => {
                    let id = next_id;
                    next_id += 1;
                    let mon = mon_names[rng.below(3) as usize];
                    let work = work_of(&h, mon);
                    let w = 420 + rng.below(360) as i32;
                    let hh = 320 + rng.below(280) as i32;
                    let x = work.x + rng.below((work.w - w).max(1) as u64) as i32;
                    let y = work.y + rng.below((work.h - hh).max(1) as u64) as i32;
                    {
                        let mut g = h.desktop.0.lock().unwrap();
                        g.add_window(SimWindow::new(id, Rect { x, y, w, h: hh }));
                        g.cursor = (work.x + work.w / 2, work.y + work.h / 2);
                    }
                    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
                    foreground(&mut h, id);
                    format!("open {id} on {mon} at ({x},{y}) {w}x{hh}")
                }
                5 => {
                    let ids = all_managed(&h);
                    if ids.len() > 4 {
                        let id = ids[rng.below(ids.len() as u64) as usize];
                        remove_window(&mut h, id);
                        format!("close {id}")
                    } else {
                        "skip close (few windows)".to_string()
                    }
                }
                6 => {
                    let ids = all_managed(&h);
                    if let Some(id) = pick_ids(&mut rng, &ids) {
                        minimize_window(&mut h, id);
                        format!("minimize {id}")
                    } else {
                        "skip minimize".to_string()
                    }
                }
                7 => {
                    let ids: Vec<isize> = {
                        let g = h.desktop.0.lock().unwrap();
                        g.windows
                            .values()
                            .filter(|w| w.iconic && !h.engine.orphans.contains(&w.id))
                            .map(|w| w.id)
                            .collect()
                    };
                    if let Some(id) = pick_ids(&mut rng, &ids) {
                        restore_window(&mut h, id, true);
                        format!("restore {id}")
                    } else {
                        "skip restore".to_string()
                    }
                }
                8 => {
                    let ids = all_managed(&h);
                    if let Some(id) = pick_ids(&mut rng, &ids) {
                        foreground(&mut h, id);
                        h.desktop
                            .0
                            .lock()
                            .unwrap()
                            .windows
                            .get_mut(&id)
                            .unwrap()
                            .zoomed = true;
                        h.engine
                            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
                        format!("maximize {id}")
                    } else {
                        "skip maximize".to_string()
                    }
                }
                9 => {
                    let cands: Vec<(isize, Rect)> = all_managed(&h)
                        .into_iter()
                        .filter_map(|id| {
                            let r = h.desktop.frame(id)?;
                            h.engine
                                .displays
                                .iter()
                                .any(|m| mostly_on(r, m.2))
                                .then_some((id, r))
                        })
                        .collect();
                    let picked = if cands.is_empty() {
                        None
                    } else {
                        Some(cands[(rng.below(cands.len() as u64)) as usize])
                    };
                    match picked {
                        None => "skip drag (no on-screen window)".to_string(),
                        Some((id, r)) => {
                            let mon = mon_names[rng.below(3) as usize];
                            let work = work_of(&h, mon);
                            let to = (
                                work.x + 40 + rng.below((work.w - 80).max(1) as u64) as i32,
                                work.y + 40 + rng.below((work.h - 80).max(1) as u64) as i32,
                            );
                            h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + 10);
                            h.engine
                                .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
                            {
                                let mut g = h.desktop.0.lock().unwrap();
                                let w = g.windows.get_mut(&id).unwrap();
                                w.rect.x = to.0 - r.w / 2;
                                w.rect.y = to.1 - 10;
                                g.cursor = to;
                            }
                            h.engine.tick().unwrap();
                            h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
                            format!("drag {id} {r:?} -> {mon} ({},{})", to.0, to.1)
                        }
                    }
                }
                10 => {
                    let cands: Vec<(isize, Rect, bool)> = all_managed(&h)
                        .into_iter()
                        .filter_map(|id| {
                            let r = h.desktop.frame(id)?;
                            if !h.engine.displays.iter().any(|m| mostly_on(r, m.2)) {
                                return None;
                            }
                            let (_, s) = h
                                .engine
                                .strips
                                .iter()
                                .find(|(_, s)| s.locate(id).is_some())?;
                            Some((id, r, s.area.horizontal()))
                        })
                        .collect();
                    let picked = if cands.is_empty() {
                        None
                    } else {
                        Some(cands[(rng.below(cands.len() as u64)) as usize])
                    };
                    match picked {
                        None => "skip resize (no on-screen window)".to_string(),
                        Some((id, r, horizontal)) => {
                            let delta = 60 + rng.below(160) as i32;
                            let (new_rect, cursor) = if horizontal {
                                (
                                    Rect {
                                        w: r.w - delta,
                                        ..r
                                    },
                                    (r.x + r.w - delta, r.y + r.h / 2),
                                )
                            } else {
                                (
                                    Rect {
                                        h: r.h - delta,
                                        ..r
                                    },
                                    (r.x + r.w / 2, r.y + r.h - delta),
                                )
                            };
                            h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
                            h.engine
                                .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
                            {
                                let mut g = h.desktop.0.lock().unwrap();
                                g.windows.get_mut(&id).unwrap().rect = new_rect;
                                g.cursor = cursor;
                            }
                            h.engine.tick().unwrap();
                            h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
                            format!("resize {id} {r:?} -> {new_rect:?}")
                        }
                    }
                }
                _ => {
                    let ids = all_managed(&h);
                    if let Some(id) = pick_ids(&mut rng, &ids) {
                        minimize_window(&mut h, id);
                        h.cmd(Command::Key {
                            name: "focus_right".into(),
                        });
                        format!("burst: minimize {id} and focus_right before one settle")
                    } else {
                        "skip burst (no window)".to_string()
                    }
                }
            };
            history.borrow_mut().push(format!("step {step}: {what}"));
            let case = format!("seed {seed:#x} step {step} [{what}]");
            // Real user actions are more than 250 ms apart. The synthetic steps run in microseconds,
            // so age the two short-lived real-time guards (the post-close handoff and the pending
            // self-activation) instead of letting them leak into the next step.
            if let Some((id, at)) = h.engine.close_handoff_fg {
                h.engine.close_handoff_fg =
                    Some((id, at.checked_sub(Duration::from_millis(400)).unwrap_or(at)));
            }
            if let Some((id, at)) = h.engine.self_activated {
                h.engine.self_activated =
                    Some((id, at.checked_sub(Duration::from_millis(400)).unwrap_or(at)));
            }
            h.engine.expire_timers_for_test();
            h.engine.tick().unwrap();
            h.settle();
            let problems = layout_problems(&h, &case);
            assert!(
                problems.is_empty(),
                "{case}: layout problems after the step (seed {seed:#x}): {problems:#?}"
            );
        }
        h.stop_clean();
    }
    for seed in [0x5EED_1234_ABCD_u64, 0x0BAD_F00D_2026_u64] {
        let history = std::cell::RefCell::new(Vec::<String>::new());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(seed, &history);
        }));
        if let Err(payload) = outcome {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "<non-string panic>".to_string());
            let hist = history.borrow();
            let recent: Vec<&String> = hist.iter().rev().take(30).collect();
            panic!(
                "random input failed for seed {seed:#x} after {} steps (last 30, newest first): {recent:#?}\nfailure: {msg}",
                hist.len()
            );
        }
    }
}
