//! Pure animation model tests (`src/anim.rs`): no desktop, no GPU.
use planor::Rect;
use planor::anim::*;

fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

const ALL: [Effect; 6] = [
    Effect::Open,
    Effect::Close,
    Effect::Minimize,
    Effect::Restore,
    Effect::FullscreenEnter,
    Effect::FullscreenExit,
];

#[test]
fn sample_starts_and_ends_on_the_given_rects() {
    let (from, to) = (r(0, 0, 100, 100), r(200, 40, 400, 300));
    for e in ALL {
        assert_eq!(sample(e, from, to, 0.).rect, RectF::from(from), "{e:?}");
        assert_eq!(sample(e, from, to, 1.).rect, RectF::from(to), "{e:?}");
    }
}

#[test]
fn appearing_effects_fade_in_and_vanishing_ones_fade_out() {
    let (a, b) = (r(0, 0, 10, 10), r(0, 0, 100, 100));
    for e in [Effect::Open, Effect::Restore] {
        assert!(e.appears() && !e.vanishes());
        assert_eq!(sample(e, a, b, 0.).opacity, 0.);
        assert_eq!(sample(e, a, b, 1.).opacity, 1.);
    }
    for e in [Effect::Close, Effect::Minimize] {
        assert!(e.vanishes() && !e.appears());
        assert_eq!(sample(e, b, a, 0.).opacity, 1.);
        assert_eq!(sample(e, b, a, 1.).opacity, 0.);
    }
}

#[test]
fn the_window_is_solid_before_it_stops_moving() {
    let (a, b) = (r(0, 0, 10, 10), r(0, 0, 100, 100));
    assert_eq!(sample(Effect::Open, a, b, 0.6).opacity, 1.);
    assert_eq!(sample(Effect::Open, a, b, 0.9).opacity, 1.);
    // Close mirrors Open: solid for the first 40 %, then fades out over the rest.
    assert_eq!(sample(Effect::Close, b, a, 0.4).opacity, 1.);
    assert!(sample(Effect::Close, b, a, 0.7).opacity < 1.);
}

#[test]
fn opacity_is_monotonic_and_within_bounds() {
    let (a, b) = (r(0, 0, 10, 10), r(50, 0, 100, 100));
    for e in ALL {
        let mut prev = sample(e, a, b, 0.).opacity;
        for i in 1..=100 {
            let o = sample(e, a, b, i as f64 / 100.).opacity;
            assert!((0.0..=1.0).contains(&o), "{e:?} {o}");
            if e.appears() {
                assert!(o >= prev, "{e:?} must not dim while appearing");
            } else {
                assert!(o <= prev, "{e:?} must not brighten while vanishing");
            }
            prev = o;
        }
    }
}

#[test]
fn out_of_range_progress_is_clamped() {
    let (a, b) = (r(0, 0, 10, 10), r(100, 0, 20, 20));
    assert_eq!(
        sample(Effect::Open, a, b, -3.),
        sample(Effect::Open, a, b, 0.)
    );
    assert_eq!(
        sample(Effect::Open, a, b, 7.),
        sample(Effect::Open, a, b, 1.)
    );
}

#[test]
fn progress_is_eased_and_zero_duration_is_instant() {
    assert_eq!(progress(0, 180, false), 0.);
    assert_eq!(progress(180, 180, false), 1.);
    assert_eq!(progress(500, 180, false), 1.);
    assert_eq!(progress(0, 0, false), 1., "no duration means at once");
    let half = progress(90, 180, false);
    assert!(
        half > 0.5 && half < 1.,
        "ease-out is ahead of linear: {half}"
    );
    assert_eq!(progress(90, 180, false), planor::motion(0.5, false));
}

#[test]
fn origin_is_the_tile_under_a_recent_mouse_else_the_focused_one() {
    assert_eq!(pick_origin(Some(500), Some(7), Some(1)), Some(7));
    assert_eq!(
        pick_origin(Some(ORIGIN_MOUSE_WINDOW_MS), Some(7), Some(1)),
        Some(7)
    );
    assert_eq!(
        pick_origin(Some(ORIGIN_MOUSE_WINDOW_MS + 1), Some(7), Some(1)),
        Some(1)
    );
    assert_eq!(
        pick_origin(None, Some(7), Some(1)),
        Some(1),
        "mouse never moved"
    );
    assert_eq!(
        pick_origin(Some(100), None, Some(1)),
        Some(1),
        "nothing under the mouse"
    );
    assert_eq!(pick_origin::<i32>(None, None, None), None);
}

#[test]
fn a_window_opens_on_the_side_facing_the_origin_and_grows_to_its_slot() {
    let slot = r(1000, 0, 800, 600);
    let left = open_from(Some(r(100, 0, 800, 600)), slot, true);
    assert_eq!(
        (left.x, left.w, left.y, left.h),
        (1000, 200, 0, 600),
        "origin on the left"
    );
    let right = open_from(Some(r(2000, 0, 800, 600)), slot, true);
    assert_eq!((right.x, right.w), (1600, 200), "origin on the right");
    assert_eq!(right.x + right.w, slot.x + slot.w);
}

#[test]
fn portrait_turns_the_open_motion_by_ninety_degrees() {
    let slot = r(0, 800, 600, 1000);
    let above = open_from(Some(r(0, 0, 600, 700)), slot, false);
    assert_eq!((above.y, above.h, above.x, above.w), (800, 250, 0, 600));
    let below = open_from(Some(r(0, 2000, 600, 700)), slot, false);
    assert_eq!(below.y + below.h, slot.y + slot.h);
    assert_eq!(below.w, slot.w, "full width across the strip axis");
}

#[test]
fn without_an_origin_the_window_grows_from_its_own_centre() {
    let slot = r(100, 100, 1000, 500);
    let f = open_from(None, slot, true);
    assert!(f.w < slot.w && f.h < slot.h);
    assert_eq!(
        (f.x * 2 + f.w, f.y * 2 + f.h),
        (slot.x * 2 + slot.w, slot.y * 2 + slot.h)
    );
}

#[test]
fn open_start_is_never_empty_even_for_a_tiny_slot() {
    let f = open_from(Some(r(0, 0, 10, 10)), r(20, 0, 1, 1), true);
    assert!(f.w >= 1 && f.h >= 1);
}

#[test]
fn minimize_shrinks_to_the_bottom_centre_of_the_monitor() {
    let mon = r(1920, 0, 2560, 1440);
    let t = minimize_target(r(2000, 40, 800, 600), mon);
    assert_eq!(t.y + t.h, mon.y + mon.h);
    assert_eq!(t.x * 2 + t.w, mon.x * 2 + mon.w);
    assert!(t.w < 800 && t.h < 600);
}

#[test]
fn plan_keeps_one_request_per_window_and_a_bounded_number() {
    let spec = |id, effect| Spec {
        id,
        effect,
        from: r(0, 0, 1, 1),
        to: r(0, 0, 2, 2),
    };
    let p = plan(
        vec![
            spec(1, Effect::Open),
            spec(2, Effect::Open),
            spec(1, Effect::Close),
        ],
        MAX_CONCURRENT,
    );
    assert_eq!(p.len(), 2);
    assert_eq!(
        p.iter().find(|s| s.id == 1).unwrap().effect,
        Effect::Close,
        "the later request wins"
    );
    let many: Vec<Spec> = (0..10).map(|i| spec(i, Effect::Open)).collect();
    assert_eq!(plan(many, MAX_CONCURRENT).len(), MAX_CONCURRENT);
    assert!(plan(vec![], 3).is_empty());
    assert!(plan(vec![spec(1, Effect::Open)], 0).is_empty());
}

#[test]
fn an_effect_needs_every_gate_open() {
    assert!(effect_enabled(true, true, true, true, false));
    assert!(
        !effect_enabled(false, true, true, true, false),
        "master off"
    );
    assert!(
        !effect_enabled(true, false, true, true, false),
        "effect off"
    );
    assert!(
        !effect_enabled(true, true, false, true, false),
        "OS reduced motion is followed"
    );
    assert!(
        effect_enabled(true, true, false, false, false),
        "reduced motion not followed"
    );
    assert!(
        !effect_enabled(true, true, true, true, true),
        "app opted out"
    );
}

#[test]
fn effects_map_to_the_documented_config_keys() {
    assert_eq!(Effect::Open.config_key(), "open_close");
    assert_eq!(Effect::Close.config_key(), "open_close");
    assert_eq!(Effect::Minimize.config_key(), "minimize");
    assert_eq!(Effect::Restore.config_key(), "minimize");
    assert_eq!(Effect::FullscreenEnter.config_key(), "fullscreen");
    assert_eq!(Effect::FullscreenExit.config_key(), "fullscreen");
}

#[test]
fn opt_out_matches_executable_names_ignoring_case_and_path() {
    assert!(opted_out(
        r"C:\Program Files\Slack\Slack.exe",
        "code.exe, slack.exe"
    ));
    assert!(opted_out("SLACK.EXE", "slack.exe"));
    assert!(opted_out("/usr/bin/code.exe", "a.exe;code.exe"));
    assert!(
        !opted_out("slack.exe", "slackbot.exe"),
        "no substring matches"
    );
    assert!(!opted_out("slack.exe", ""));
    assert!(!opted_out("", "slack.exe, ,"));
}

#[test]
fn snapshot_memory_is_bounded_oldest_first() {
    assert_eq!(snapshot_bytes(1920, 1080), 1920 * 1080 * 4);
    assert_eq!(snapshot_bytes(-5, 100), 0);
    let e = [(1, 100, 50), (2, 100, 900), (3, 100, 10)];
    assert!(
        evict_over_cap(&e, 300).is_empty(),
        "exactly at the cap fits"
    );
    assert_eq!(evict_over_cap(&e, 250), vec![2], "the oldest goes first");
    assert_eq!(evict_over_cap(&e, 150), vec![2, 1]);
    assert_eq!(evict_over_cap(&e, 0), vec![2, 1, 3]);
}

#[test]
fn stalls_snap_the_animation_to_its_end_state() {
    assert_eq!(missed_frames(16_667., 16_667.), 0);
    assert_eq!(missed_frames(33_333., 16_667.), 1);
    assert_eq!(missed_frames(50_000., 16_667.), 2);
    assert_eq!(
        missed_frames(4_000., 8_333.),
        0,
        "an early frame is not a miss"
    );
    assert_eq!(missed_frames(10., 0.), 0, "unknown refresh never snaps");
    assert!(!should_snap(1));
    assert!(should_snap(STALL_LIMIT_FRAMES));
    // The same stall costs more frames on a high-refresh screen.
    assert!(should_snap(missed_frames(25_000., 8_333.)));
    assert!(!should_snap(missed_frames(25_000., 16_667.)));
}

// ---- planner bookkeeping and sprite resolution ----

fn mon() -> (Rect, bool) {
    (r(0, 0, 1920, 1080), true)
}

#[test]
fn the_mouse_tracker_reports_how_long_ago_it_moved() {
    let mut p = Planner::default();
    assert_eq!(p.mouse_moved_ago(5_000), None, "never seen");
    p.observe_mouse((10, 10), 1_000);
    assert_eq!(p.mouse_moved_ago(1_500), Some(500));
    p.observe_mouse((10, 10), 3_000);
    assert_eq!(
        p.mouse_moved_ago(3_000),
        Some(2_000),
        "standing still keeps the old time"
    );
    p.observe_mouse((11, 10), 3_100);
    assert_eq!(p.mouse_moved_ago(3_100), Some(0));
    assert_eq!(p.mouse_pos(), Some((11, 10)));
}

#[test]
fn a_later_request_for_the_same_window_replaces_the_earlier_one() {
    let mut p = Planner::default();
    p.request(Request {
        id: 1,
        effect: Effect::Open,
        origin: None,
    });
    p.request(Request {
        id: 2,
        effect: Effect::Open,
        origin: None,
    });
    p.request(Request {
        id: 1,
        effect: Effect::Close,
        origin: None,
    });
    assert_eq!(p.pending().len(), 2);
    assert_eq!(
        p.take_pending().iter().find(|q| q.id == 1).unwrap().effect,
        Effect::Close
    );
    assert!(!p.has_pending());
}

#[test]
fn remembered_rects_follow_the_layout_and_forget_departed_windows() {
    let mut p = Planner::default();
    p.remember(&[(1, r(0, 0, 10, 10)), (2, r(20, 0, 10, 10))]);
    assert_eq!(p.last_rect(2), Some(r(20, 0, 10, 10)));
    p.remember(&[(1, r(5, 0, 10, 10))]);
    assert_eq!(p.last_rect(1), Some(r(5, 0, 10, 10)));
    assert_eq!(p.last_rect(2), None, "gone from the layout");
    p.keep(2, r(20, 0, 10, 10));
    assert_eq!(
        p.last_rect(2),
        Some(r(20, 0, 10, 10)),
        "kept for a closing window"
    );
    p.forget(2);
    assert_eq!(p.last_rect(2), None);
}

#[test]
fn an_opening_window_starts_beside_its_origin_and_ends_in_its_slot() {
    let slot = r(1000, 0, 800, 600);
    let origin = r(100, 0, 800, 600);
    let reqs = [Request {
        id: 7,
        effect: Effect::Open,
        origin: Some(1),
    }];
    let s = resolve(
        &reqs,
        |id| (id == 1).then_some(origin),
        |id| (id == 7).then_some(slot),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].to, slot);
    assert_eq!(s[0].from, open_from(Some(origin), slot, true));
    assert_ne!(s[0].from, s[0].to);
}

#[test]
fn a_closing_window_shrinks_back_from_its_last_rect() {
    let last = r(1000, 0, 800, 600);
    let reqs = [Request {
        id: 7,
        effect: Effect::Close,
        origin: None,
    }];
    let s = resolve(
        &reqs,
        |id| (id == 7).then_some(last),
        |_| None,
        |_| Some(mon()),
        3,
    );
    assert_eq!(s[0].from, last);
    assert!(s[0].to.w < last.w || s[0].to.h < last.h, "it gets smaller");
}

#[test]
fn minimize_and_restore_use_the_monitors_bottom_centre() {
    let win = r(200, 100, 800, 600);
    let m = mon().0;
    let target = minimize_target(win, m);
    let min = resolve(
        &[Request {
            id: 1,
            effect: Effect::Minimize,
            origin: None,
        }],
        |_| Some(win),
        |_| None,
        |_| Some(mon()),
        3,
    );
    assert_eq!((min[0].from, min[0].to), (win, target));
    let res = resolve(
        &[Request {
            id: 1,
            effect: Effect::Restore,
            origin: None,
        }],
        |_| None,
        |_| Some(win),
        |_| Some(mon()),
        3,
    );
    assert_eq!((res[0].from, res[0].to), (target, win));
}

#[test]
fn fullscreen_runs_between_the_last_rect_and_the_new_slot() {
    let (tile, full) = (r(0, 0, 900, 1000), r(0, 0, 1920, 1080));
    let s = resolve(
        &[Request {
            id: 1,
            effect: Effect::FullscreenEnter,
            origin: None,
        }],
        |_| Some(tile),
        |_| Some(full),
        |_| Some(mon()),
        3,
    );
    assert_eq!((s[0].from, s[0].to), (tile, full));
    let none = resolve(
        &[Request {
            id: 1,
            effect: Effect::FullscreenEnter,
            origin: None,
        }],
        |_| Some(full),
        |_| Some(full),
        |_| Some(mon()),
        3,
    );
    assert!(none.is_empty(), "nothing moves, nothing to animate");
}

#[test]
fn a_request_without_geometry_is_dropped_and_the_window_just_snaps() {
    let reqs = [
        Request {
            id: 1,
            effect: Effect::Open,
            origin: None,
        },
        Request {
            id: 2,
            effect: Effect::Close,
            origin: None,
        },
        Request {
            id: 3,
            effect: Effect::Open,
            origin: None,
        },
    ];
    let s = resolve(
        &reqs,
        |_| None,
        |id| (id == 3).then(|| r(0, 0, 500, 500)),
        |_| Some(mon()),
        3,
    );
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].id, 3);
    let off_screen = resolve(&reqs, |_| None, |_| Some(r(0, 0, 5, 5)), |_| None, 3);
    assert!(off_screen.is_empty(), "no monitor, no sprite");
}

#[test]
fn a_bulk_open_animates_only_the_first_few_windows() {
    let reqs: Vec<Request> = (0..10)
        .map(|i| Request {
            id: i,
            effect: Effect::Open,
            origin: None,
        })
        .collect();
    let s = resolve(
        &reqs,
        |_| None,
        |id| Some(r(id as i32 * 100, 0, 90, 90)),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(s.len(), MAX_CONCURRENT);
}

#[test]
fn portrait_open_runs_along_the_vertical_axis() {
    let slot = r(0, 800, 600, 1000);
    let origin = r(0, 0, 600, 700);
    let s = resolve(
        &[Request {
            id: 7,
            effect: Effect::Open,
            origin: Some(1),
        }],
        |_| Some(origin),
        |_| Some(slot),
        |_| Some((r(0, 0, 1080, 1920), false)),
        3,
    );
    assert_eq!(s[0].from.w, slot.w, "full width across a vertical strip");
    assert!(s[0].from.h < slot.h);
}

#[test]
fn a_fullscreen_switch_never_fades_the_window_out() {
    // The window is the same content getting bigger or smaller: fading it would blank the screen mid-switch.
    let (tile, full) = (r(0, 0, 900, 1000), r(0, 0, 1920, 1080));
    for e in [Effect::FullscreenEnter, Effect::FullscreenExit] {
        for i in 0..=10 {
            let p = i as f64 / 10.;
            assert_eq!(sample(e, tile, full, p).opacity, 1., "{e:?} at {p}");
        }
    }
}
