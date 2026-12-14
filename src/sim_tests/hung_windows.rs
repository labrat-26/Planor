//! A window whose app is hung must never be touched by a call that waits for the app: `SetWindowPos` on a hung
//! app's window blocks the caller until the app pumps messages (#133), and `layout()` runs on the daemon thread. The
//! exported hang of 2026-12-10 (a 102 s `daemon.layout` span with the watchdog stalling the daemon thread) was a
//! daemon thread inside `layout()` with no call named; `keep_unmanaged_in_front` and `sync_fullscreen_topmost` are
//! the calls of that path that touch other processes' windows with a synchronous `SetWindowPos`.
use super::*;

fn z_index(h: &SimHarness, id: isize) -> usize {
    h.desktop
        .0
        .lock()
        .unwrap()
        .z_order
        .iter()
        .position(|&x| x == id)
        .unwrap()
}

/// An elevated unmanaged window (Task Manager) sits behind a tile. The rule "no window behind a tile" raises it; but
/// when its app is hung the raise is skipped, because the call would block the daemon thread for as long as the app
/// stays hung. Another unmanaged window behind the tile is still raised.
#[test]
fn a_hung_unmanaged_window_behind_a_tile_is_not_raised_but_a_healthy_one_is() {
    for hung in [false, true] {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), move |sim| {
            for (id, x) in [(990, 700), (991, 900)] {
                let mut w = SimWindow::new(
                    id,
                    Rect {
                        x,
                        y: 200,
                        w: 400,
                        h: 400,
                    },
                );
                w.class = "TaskManagerWindow".into();
                w.elevated = true;
                w.hung = hung && id == 990;
                sim.add_window(w);
            }
            // The tile is added last: it is above both.
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        // Any layout pass runs the rule.
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 101));
        h.engine.dirty = true;
        h.settle_quiet();
        assert!(
            z_index(&h, 991) < z_index(&h, 101),
            "hung={hung}: the healthy unmanaged window 991 must be raised above the tile"
        );
        if hung {
            assert!(
                z_index(&h, 990) > z_index(&h, 101),
                "the hung window 990 must not be raised (the call would block the daemon thread)"
            );
        } else {
            assert!(
                z_index(&h, 990) < z_index(&h, 101),
                "hung={hung}: the unmanaged window 990 must be raised above the tile"
            );
        }
        h.stop_clean();
    }
}
