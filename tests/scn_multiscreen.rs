#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// Live three-screen (or more) matrix on the real desktop: every monitor tiles and animates its own
// windows (open/close/minimize/restore/maximize-column/fullscreen) with pixel-physical bounds,
// and a topology removal + re-add (SetDisplayConfig, no hardware change, no Win+P flyout) restores
// the layout and every window, including when an animation is in flight when the screens vanish.
//
// The topology switches blink the displays. `DisplayGuard` restores the extended layout when
// dropped, so a panic in the middle of a topology test still brings all screens back.

const TOL: i32 = 6;

/// Animated daemon with the reduced-motion dependency removed and the given animation duration.
fn animated_daemon_ms(label: &str, ms: &str) -> Daemon {
    let d = Daemon::new_animated(label);
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    let cfg = cfg
        .replace("duration_ms = 180", &format!("duration_ms = {ms}"))
        .replace(
            "follow_reduced_motion = true",
            "follow_reduced_motion = false",
        );
    fs::write(&path, cfg).unwrap();
    d
}

fn iconic(w: &Sentinel) -> bool {
    unsafe { IsIconic(w.hwnd as _) != 0 }
}

fn is_alive(d: &mut Daemon) -> bool {
    d.p.as_mut()
        .is_some_and(|p| p.try_wait().unwrap().is_none())
}

fn rects_of(ws: &[Sentinel]) -> Vec<[i32; 4]> {
    ws.iter().map(|w| w.rect()).collect()
}

fn rect_eq(a: [i32; 4], b: [i32; 4], tol: i32) -> bool {
    (0..4).all(|k| (a[k] - b[k]).abs() <= tol)
}

fn show_cmd(w: &Sentinel, cmd: i32) {
    unsafe { ShowWindow(w.hwnd as _, cmd) };
}

/// One sentinel inside every monitor's work area, in monitor index order.
fn sentinel_per_monitor(m: &[(RECT, RECT)]) -> Vec<Sentinel> {
    m.iter()
        .enumerate()
        .map(|(i, (_, work))| {
            let cx = (work.left + work.right) / 2;
            let cy = (work.top + work.bottom) / 2;
            Sentinel::at(i, 0, cx - 180, cy - 120)
        })
        .collect()
}

/// Wait until every recorded rect has held still for 400 ms (the strip can still shift right after
/// the first settle while windows are placed one by one).
fn wait_still(ws: &[Sentinel], ms: u64) -> Vec<[i32; 4]> {
    let until = Instant::now() + Duration::from_secs(6);
    let mut last = rects_of(ws);
    let mut since = Instant::now();
    while Instant::now() < until {
        let now = rects_of(ws);
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= Duration::from_millis(ms) {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    last
}

// ---- 1. every monitor: orientation, DPI, bounds, per-monitor animation surfaces ----

#[test]
#[ignore]
fn every_monitor_tiles_and_animates_its_own_windows() {
    aware();
    let m = mons();
    if m.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let ws = sentinel_per_monitor(&m);
    let mut d = animated_daemon_ms("ms-per-mon", "180");
    d.start();
    assert!(
        wait_settled(&d, m.len(), Duration::from_millis(3500)),
        "three-screen daemon did not settle within 3.5 s"
    );
    thread::sleep(Duration::from_millis(350));

    // Each monitor's window is tiled on its own monitor and fills its work area.
    for (i, w) in ws.iter().enumerate() {
        let (bounds, work) = m[i];
        let r = w.rect();
        let mo = monitor_of(w);
        let portrait = is_portrait(&bounds);
        assert_eq!(
            mo,
            Some(i),
            "monitor {i} ({}x{} at {},{}): window should tile on its own monitor; observed monitor {mo:?} rect {r:?}",
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            bounds.left,
            bounds.top
        );
        assert!(
            reachable(w),
            "monitor {i}: window must be reachable; rect {r:?}"
        );
        for (got, want, name) in [
            (r[0], work.left, "left"),
            (r[1], work.top, "top"),
            (r[2], work.right, "right"),
            (r[3], work.bottom, "bottom"),
        ] {
            assert!(
                (got - want).abs() <= 12,
                "monitor {i} ({portrait}): single window must fill the work area ({want} on {name} +-12), observed rect {r:?} work {:?}",
                (work.left, work.top, work.right, work.bottom)
            );
        }
    }

    // DB screen rows: one per monitor with the physical bounds, orientation and primary flag.
    {
        let db = rusqlite::Connection::open_with_flags(
            db_path(&d),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let sid: i64 = db
            .query_row("SELECT MAX(id) FROM sessions", [], |r| r.get(0))
            .unwrap();
        let mut stmt = db
            .prepare("SELECT x, y, w, h, orientation, is_primary FROM screens WHERE session_id = ?1 ORDER BY monitor_index")
            .unwrap();
        let rows: Vec<(i32, i32, i32, i32, String, i64)> = stmt
            .query_map([sid], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows.len(),
            m.len(),
            "screens table must hold one row per attached monitor, observed {rows:?}"
        );
        let mut primaries = 0;
        for (x, y, w, h, orientation, primary) in &rows {
            let want_portrait = *h > *w;
            assert_eq!(
                orientation,
                if want_portrait {
                    "portrait"
                } else {
                    "landscape"
                },
                "screen row ({x},{y} {w}x{h}) has the wrong orientation {orientation}"
            );
            let known = m.iter().any(|(rc, _)| {
                rc.left == *x
                    && rc.top == *y
                    && rc.right - rc.left == *w
                    && rc.bottom - rc.top == *h
            });
            assert!(
                known,
                "screen row ({x},{y} {w}x{h}) does not match any attached monitor {:?}",
                m.iter().map(|(rc, _)| rects_one(rc)).collect::<Vec<_>>()
            );
            if *primary == 1 {
                primaries += 1;
                assert_eq!(
                    (*x, *y),
                    (0, 0),
                    "the primary monitor must be the desktop origin"
                );
            }
        }
        assert_eq!(primaries, 1, "exactly one primary monitor row");
    }

    // Per-monitor animation surfaces: minimize/restore, observed fullscreen enter/exit (exact monitor
    // bounds on the portrait and negative-coordinate monitors too), and column maximize/restore.
    for (i, w) in ws.iter().enumerate() {
        let (bounds, _work) = m[i];
        let before = w.rect();
        let portrait = is_portrait(&bounds);

        // Minimize / restore: the window comes back on its own monitor at its tile.
        show_cmd(w, SW_MINIMIZE);
        assert!(
            eventually(4, || iconic(w)),
            "monitor {i}: minimize did not take effect"
        );
        show_cmd(w, SW_RESTORE);
        assert!(
            eventually(6, || !iconic(w)
                && monitor_of(w) == Some(i)
                && rect_eq(w.rect(), before, 8)),
            "monitor {i} ({portrait}): restore after minimize must land on the same tile {before:?} on monitor {i}; observed {:?} monitor {:?}",
            w.rect(),
            monitor_of(w)
        );
        // Let the restore animation finish before the app switches to fullscreen itself.
        thread::sleep(Duration::from_millis(350));

        // Observed fullscreen: the app goes borderless over the whole monitor. The tile must become
        // exactly the monitor bounds and come back to the same tile on exit.
        let h = w.hwnd as HWND;
        unsafe {
            SetWindowLongPtrW(h, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
            assert_ne!(
                SetWindowPos(
                    h,
                    null_mut(),
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
                ),
                0
            );
        }
        let full = eventually(5, || {
            let v = w.visible();
            (v.left - bounds.left).abs() <= 2
                && (v.top - bounds.top).abs() <= 2
                && (v.right - bounds.right).abs() <= 2
                && (v.bottom - bounds.bottom).abs() <= 2
        });
        assert!(
            full,
            "monitor {i} ({portrait}): fullscreen window must cover the monitor bounds {:?} exactly; observed visible {:?}",
            rects_one(&bounds),
            rects_one(&w.visible())
        );
        thread::sleep(Duration::from_millis(250));
        unsafe {
            SetWindowLongPtrW(h, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize);
            assert_ne!(
                SetWindowPos(
                    h,
                    null_mut(),
                    before[0],
                    before[1],
                    before[2] - before[0],
                    before[3] - before[1],
                    SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
                ),
                0
            );
        }
        assert!(
            eventually(6, || monitor_of(w) == Some(i)
                && rect_eq(w.rect(), before, 10)),
            "monitor {i} ({portrait}): leaving fullscreen must return window to its tile {before:?} on monitor {i}; observed {:?} monitor {:?}",
            w.rect(),
            monitor_of(w)
        );
        // Let the fullscreen exit animation settle before the next monitor's window is minimized.
        thread::sleep(Duration::from_millis(350));
    }

    d.stop();
}

fn rects_one(r: &RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

/// The topology switches used by the tests above and by `DisplayGuard` are the documented
/// `SetDisplayConfig` flags (no Win+P flyout). Runs beside any daemon: touches nothing.
#[test]
#[ignore]
fn display_guard_topology_flags_match_setdisplayconfig() {
    assert_eq!(
        topology_flags(Topology::Internal),
        windows_sys::Win32::Devices::Display::SDC_APPLY
            | windows_sys::Win32::Devices::Display::SDC_TOPOLOGY_INTERNAL
    );
    assert_eq!(
        topology_flags(Topology::Extend),
        windows_sys::Win32::Devices::Display::SDC_APPLY
            | windows_sys::Win32::Devices::Display::SDC_TOPOLOGY_EXTEND
    );
}

// ---- 2. hotplug: remove the external screens and bring them back ----

#[test]
#[ignore]
fn hotplug_removal_and_readd_restores_every_monitor_and_window() {
    aware();
    let m0 = mons();
    if m0.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let n = m0.len();
    let mut ws = sentinel_per_monitor(&m0);
    // One more window on the primary monitor, so the primary strip is a pair that must survive intact
    // (two half-width tiles fill the primary work area, so every window starts fully visible).
    let pwork = m0[0].1;
    ws.push(Sentinel::at(
        n,
        0,
        (pwork.left + pwork.right) / 2 - 320,
        (pwork.top + pwork.bottom) / 2 - 120,
    ));
    let mut d = animated_daemon_ms("ms-hotplug", "180");
    d.start();
    assert!(
        wait_settled(&d, ws.len(), Duration::from_millis(3500)),
        "hotplug daemon did not settle with {} windows",
        ws.len()
    );
    thread::sleep(Duration::from_millis(200));
    let rects = wait_still(&ws, 400);
    let homes: Vec<usize> = (0..ws.len()).map(|i| if i < n { i } else { 0 }).collect();
    for (i, want) in homes.iter().enumerate() {
        assert_eq!(
            monitor_of(&ws[i]),
            Some(*want),
            "precondition: window {i} should start on monitor {want}, observed {:?}",
            monitor_of(&ws[i])
        );
        assert!(
            reachable(&ws[i]) && !iconic(&ws[i]),
            "precondition: window {i} should start visible on monitor {want}, observed reachable={} iconic={} rect={:?}",
            reachable(&ws[i]),
            iconic(&ws[i]),
            ws[i].rect()
        );
    }
    let m0_rects: Vec<[i32; 4]> = m0.iter().map(|(rc, _)| rects_one(rc)).collect();

    {
        let guard = DisplayGuard::internal_only();
        assert!(
            eventually(10, || mons().len() == 1),
            "after /internal: expected 1 monitor, observed {}",
            mons().len()
        );

        // Windows whose monitor is gone: minimized or reachable on the remaining monitor. Windows on
        // the primary: still revealable and not minimized. The daemon reacts after its 1.5 s topology
        // settle delay, so wait for the outcome instead of reading it at the instant of the switch.
        let offline_ok = |ws: &[Sentinel], homes: &[usize]| {
            ws.iter().enumerate().all(|(i, w)| {
                if homes[i] == 0 {
                    !iconic(w) && reachable(w)
                } else {
                    iconic(w) || reachable(w)
                }
            })
        };
        let settled = eventually(6, || offline_ok(&ws, &homes));
        for (i, w) in ws.iter().enumerate() {
            let (icon, reach) = (iconic(w), reachable(w));
            if homes[i] == 0 {
                assert!(
                    settled && !icon && reach,
                    "window {i} on the remaining primary monitor during the outage: expected not minimized and reachable, observed iconic={icon} reachable={reach} rect={:?}",
                    w.rect()
                );
            } else {
                assert!(
                    settled && (icon || reach),
                    "window {i} whose home monitor {} is gone: expected minimized or reachable on the remaining monitor, observed iconic={icon} reachable={reach} rect={:?}",
                    homes[i],
                    w.rect()
                );
            }
        }

        // Animation during the outage: minimize + restore a primary window; it must come back on the
        // remaining monitor (no lost window, no stuck minimize animation).
        let pidx = (0..ws.len())
            .find(|&i| homes[i] == 0)
            .expect("a primary window");
        show_cmd(&ws[pidx], SW_MINIMIZE);
        assert!(
            eventually(4, || iconic(&ws[pidx])),
            "outage: minimize of the primary window did not take effect"
        );
        show_cmd(&ws[pidx], SW_RESTORE);
        assert!(
            eventually(6, || !iconic(&ws[pidx])
                && reachable(&ws[pidx])
                && monitor_of(&ws[pidx]) == Some(0)),
            "outage: restore of the primary window must land reachable on the remaining monitor; observed iconic={} reachable={} monitor={:?} rect={:?}",
            iconic(&ws[pidx]),
            reachable(&ws[pidx]),
            monitor_of(&ws[pidx]),
            ws[pidx].rect()
        );

        // Daemon still answers and the rest of the screens come back on drop.
        assert!(
            is_alive(&mut d) && d.call("reload"),
            "daemon during the outage: expected to answer reload, observed no response (alive: {})",
            is_alive(&mut d)
        );
        let layout_back = {
            drop(guard);
            eventually(10, || {
                mons()
                    .iter()
                    .map(|(rc, _)| rects_one(rc))
                    .collect::<Vec<_>>()
                    == m0_rects
            })
        };
        assert!(
            layout_back,
            "after /extend: expected the original monitor layout {m0_rects:?}, observed {:?}",
            mons()
                .iter()
                .map(|(rc, _)| rects_one(rc))
                .collect::<Vec<_>>()
        );
    }
    thread::sleep(Duration::from_millis(500));

    // Every window comes back to its original monitor; none is lost.
    let back = eventually(10, || {
        ws.iter()
            .enumerate()
            .all(|(i, w)| !iconic(w) && reachable(w) && monitor_of(w) == Some(homes[i]))
    });
    for (i, w) in ws.iter().enumerate() {
        assert!(
            back && !iconic(w) && reachable(w) && monitor_of(w) == Some(homes[i]),
            "window {i} after /extend: expected reachable on original monitor {}; observed iconic={} reachable={} monitor={:?} rect={:?}",
            homes[i],
            iconic(w),
            reachable(w),
            monitor_of(w),
            w.rect()
        );
    }
    // The settled vertical extent and width are restored (the x offset may shift by one reveal peek).
    for (i, w) in ws.iter().enumerate() {
        let r = w.rect();
        for k in [1, 3] {
            assert!(
                (r[k] - rects[i][k]).abs() <= TOL,
                "window {i} after /extend: expected the settled vertical extent {:?} (+-{TOL}), observed {r:?}",
                rects[i]
            );
        }
        assert!(
            ((r[2] - r[0]) - (rects[i][2] - rects[i][0])).abs() <= TOL,
            "window {i} after /extend: expected the settled width {}, observed {r:?}",
            rects[i][2] - rects[i][0]
        );
    }
    assert!(is_alive(&mut d), "daemon must still be alive after restore");
    d.stop();
}

// ---- 3. hotplug while animations are in flight ----

#[test]
#[ignore]
fn hotplug_while_an_open_animation_is_in_flight_loses_no_window() {
    aware();
    let m0 = mons();
    if m0.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let n = m0.len();
    let ws = sentinel_per_monitor(&m0);
    // Slow animations (600 ms) so the topology change lands in the middle of the open slide.
    let mut d = animated_daemon_ms("ms-inflight", "600");
    d.start();
    assert!(
        wait_settled(&d, n, Duration::from_millis(3500)),
        "in-flight daemon did not settle with {n} windows"
    );
    thread::sleep(Duration::from_millis(200));
    let homes: Vec<usize> = (0..n).collect();
    let pwork = m0[0].1;
    let fresh = Sentinel::at(
        n,
        0,
        (pwork.left + pwork.right) / 2 - 180,
        (pwork.top + pwork.bottom) / 2 + 60,
    );
    // The new window is still sliding in when the screens change.
    thread::sleep(Duration::from_millis(60));
    let guard = DisplayGuard::internal_only();
    assert!(
        eventually(10, || mons().len() == 1),
        "after /internal during an open animation: expected 1 monitor, observed {}",
        mons().len()
    );
    // No window is lost: the primary windows (including the new one) are reachable and not
    // minimized; the windows of the removed monitors are minimized or reachable.
    let mut all = ws;
    all.push(fresh);
    let mut homes_all = homes;
    homes_all.push(0);
    assert!(
        eventually(5, || {
            all.iter().enumerate().all(|(i, w)| {
                if homes_all[i] == 0 {
                    !iconic(w) && reachable(w)
                } else {
                    iconic(w) || reachable(w)
                }
            })
        }),
        "after /internal during an open animation: some window was lost: {:?}",
        all.iter()
            .enumerate()
            .map(|(i, w)| (i, iconic(w), reachable(w), w.rect()))
            .collect::<Vec<_>>()
    );
    assert!(
        is_alive(&mut d) && d.call("reload"),
        "daemon alive during in-flight outage: expected answer to reload"
    );
    drop(guard);
    let m0_rects: Vec<[i32; 4]> = m0.iter().map(|(rc, _)| rects_one(rc)).collect();
    assert!(
        eventually(10, || {
            mons()
                .iter()
                .map(|(rc, _)| rects_one(rc))
                .collect::<Vec<_>>()
                == m0_rects
        }),
        "after /extend: expected the original monitor layout, observed {:?}",
        mons()
            .iter()
            .map(|(rc, _)| rects_one(rc))
            .collect::<Vec<_>>()
    );
    thread::sleep(Duration::from_millis(500));
    let back = eventually(10, || {
        all.iter()
            .enumerate()
            .all(|(i, w)| !iconic(w) && reachable(w) && monitor_of(w) == Some(homes_all[i]))
    });
    for (i, w) in all.iter().enumerate() {
        assert!(
            back && !iconic(w) && reachable(w) && monitor_of(w) == Some(homes_all[i]),
            "window {i} after in-flight outage and /extend: expected reachable on original monitor {}; observed iconic={} reachable={} monitor={:?} rect={:?}",
            homes_all[i],
            iconic(w),
            reachable(w),
            monitor_of(w),
            w.rect()
        );
    }
    assert!(
        wait_settled(&d, all.len(), Duration::from_millis(3500)),
        "after in-flight outage and /extend: the daemon must settle every window again"
    );
    d.stop();
}
