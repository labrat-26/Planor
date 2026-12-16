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

fn mon() -> (Rect, Entry) {
    (r(0, 0, 1920, 1080), Entry::Top)
}

#[test]
fn the_mouse_tracker_reports_how_long_ago_it_moved() {
    let mut p = Planner::default();
    assert_eq!(p.mouse_moved_ago(5_000), None, "never seen");
    p.observe_mouse((10, 10), 1_000);
    // Stale assertion, changed on purpose: the first sample used to count as a movement (Some(500)), so a daemon that
    // had just started treated a mouse that never moved as "moved 0.5 s ago". It is only a position.
    assert_eq!(
        p.mouse_moved_ago(1_500),
        None,
        "the first sample is a position, not a movement"
    );
    p.observe_mouse((12, 10), 2_000);
    assert_eq!(p.mouse_moved_ago(2_500), Some(500));
    p.observe_mouse((12, 10), 4_000);
    assert_eq!(
        p.mouse_moved_ago(4_000),
        Some(2_000),
        "standing still keeps the old time"
    );
    p.observe_mouse((11, 10), 4_100);
    assert_eq!(p.mouse_moved_ago(4_100), Some(0));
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
fn moving_windows_use_the_configured_translucent_opacity_and_rest_opaque() {
    let (a, b) = (r(0, 0, 900, 600), r(200, 50, 900, 600));
    for e in ALL {
        let moving = matches!(e, Effect::FullscreenEnter | Effect::FullscreenExit);
        let mid = sample_with_opacity(e, a, b, 0.4, 0.85);
        let expected = if moving { 1.0 } else { 0.85 };
        assert!(
            (mid.opacity - expected).abs() < 1e-6,
            "{e:?}: {}",
            mid.opacity
        );
        assert_eq!(sample_with_opacity(e, a, b, 1.0, 0.85).opacity, 1.0);
    }
    assert_eq!(
        sample_with_opacity(Effect::Open, a, b, 0.4, 0.1).opacity,
        0.2,
        "clamped to the documented 20% floor"
    );
    assert_eq!(
        sample_with_opacity(Effect::Open, a, b, 0.4, 1.5).opacity,
        1.0,
        "clamped to opaque"
    );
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

// ---- the animations as the owner specified them (docs/animation.html) -------------------------------------------------

const MON: Rect = Rect {
    x: 0,
    y: 0,
    w: 1920,
    h: 1080,
};

#[test]
fn nothing_is_ever_faded() {
    let (a, b) = (r(0, -600, 900, 600), r(0, 0, 900, 600));
    for e in ALL {
        for i in 0..=20 {
            assert_eq!(
                sample(e, a, b, i as f64 / 20.).opacity,
                1.,
                "{e:?}: windows slide and resize, they do not fade"
            );
        }
    }
}

#[test]
fn a_landscape_window_slides_in_from_above_the_monitor_at_full_size() {
    let slot = r(960, 0, 957, 1032);
    let f = open_from(slot, MON, Entry::Top);
    assert_eq!(
        (f.x, f.w, f.h),
        (slot.x, slot.w, slot.h),
        "same size, same column"
    );
    assert!(f.y + f.h <= MON.y, "entirely above the monitor: {f:?}");
    assert_eq!(
        f.y + f.h,
        MON.y,
        "just outside, so the slide starts at once"
    );
}

#[test]
fn a_portrait_window_slides_across_from_the_side_without_another_monitor() {
    let slot = r(0, 600, 1080, 900);
    let left = open_from(slot, r(0, 0, 1080, 1920), Entry::Left);
    assert_eq!(
        (left.y, left.w, left.h),
        (slot.y, slot.w, slot.h),
        "never top to bottom"
    );
    assert_eq!(left.x + left.w, 0, "just left of the monitor");
    let right = open_from(slot, r(0, 0, 1080, 1920), Entry::Right);
    assert_eq!(
        (right.x, right.y, right.w, right.h),
        (1080, slot.y, slot.w, slot.h)
    );
}

#[test]
fn the_entry_side_is_top_on_landscape_and_the_free_side_on_portrait() {
    let mon = r(0, 0, 1080, 1920);
    let (left_mon, right_mon) = (r(-1920, 0, 1920, 1080), r(1080, 0, 1920, 1080));
    assert_eq!(
        entry_for(r(0, 0, 1920, 1080), &[right_mon], true),
        Entry::Top
    );
    assert_eq!(
        entry_for(mon, &[right_mon], false),
        Entry::Left,
        "monitor on the right: enter from the left"
    );
    assert_eq!(
        entry_for(mon, &[left_mon], false),
        Entry::Right,
        "monitor on the left: enter from the right"
    );
    assert_eq!(
        entry_for(mon, &[], false),
        Entry::Left,
        "no other monitor: the left"
    );
    assert_eq!(
        entry_for(mon, &[left_mon, right_mon], false),
        Entry::Left,
        "both sides taken: the default"
    );
}

#[test]
fn minimize_slides_straight_down_past_the_monitor_without_resizing() {
    let win = r(960, 0, 957, 1032);
    let t = minimize_target(win, MON);
    assert_eq!(
        (t.x, t.w, t.h),
        (win.x, win.w, win.h),
        "not resized, not moved sideways"
    );
    assert_eq!(
        t.y,
        MON.y + MON.h,
        "starts where the monitor ends, past the taskbar"
    );
}

#[test]
fn an_opening_window_slides_in_and_ends_in_its_slot() {
    let slot = r(960, 0, 957, 1032);
    let s = resolve(
        &[Request {
            id: 7,
            effect: Effect::Open,
            origin: Some(1),
        }],
        |_| None,
        |id| (id == 7).then_some(slot),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(
        (s[0].from, s[0].to),
        (open_from(slot, MON, Entry::Top), slot)
    );
}

#[test]
fn a_closing_window_slides_back_out_the_way_it_came_in() {
    let last = r(960, 0, 957, 1032);
    let s = resolve(
        &[Request {
            id: 7,
            effect: Effect::Close,
            origin: None,
        }],
        |id| (id == 7).then_some(last),
        |_| None,
        |_| Some(mon()),
        3,
    );
    assert_eq!(s[0].from, last);
    assert_eq!(
        s[0].to,
        open_from(last, MON, Entry::Top),
        "the reverse of open"
    );
}

#[test]
fn minimize_goes_down_and_restore_comes_back_up_from_below() {
    let win = r(200, 0, 957, 1032);
    let target = minimize_target(win, MON);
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
    assert_eq!(
        (res[0].from, res[0].to),
        (target, win),
        "like open, but from the bottom, in both orientations"
    );
    // The same on a portrait monitor with another monitor beside it.
    let pm = (r(0, 0, 1080, 1920), Entry::Left);
    let pwin = r(0, 100, 1080, 900);
    let down = resolve(
        &[Request {
            id: 1,
            effect: Effect::Minimize,
            origin: None,
        }],
        |_| Some(pwin),
        |_| None,
        |_| Some(pm),
        3,
    );
    assert_eq!(down[0].to, r(0, 1920, 1080, 900));
}

#[test]
fn a_mouse_that_was_never_seen_moving_is_not_recent() {
    let mut p = Planner::default();
    p.observe_mouse((100, 100), 5_000);
    assert!(
        p.mouse_moved_ago(5_100)
            .is_none_or(|ago| ago > ORIGIN_MOUSE_WINDOW_MS),
        "the first sample is a position, not a movement"
    );
    p.observe_mouse((100, 100), 6_000);
    assert!(
        p.mouse_moved_ago(6_000)
            .is_none_or(|ago| ago > ORIGIN_MOUSE_WINDOW_MS),
        "still not moving"
    );
    p.observe_mouse((140, 100), 7_000);
    assert_eq!(p.mouse_moved_ago(7_500), Some(500), "a real move is recent");
}

// ---- a minimized window keeps its snapshot so the unminimize slide has a picture to show ----

fn sprite(id: isize, effect: Effect) -> Sprite {
    Sprite {
        id,
        effect,
        from: r(0, 0, 10, 10),
        to: r(0, 10, 10, 10),
        underneath: None,
    }
}

#[test]
fn a_minimized_windows_snapshot_is_kept_until_it_is_restored() {
    let mut k = KeptSnapshots::default();
    k.observe(&[sprite(5, Effect::Minimize)], &[1, 2]);
    assert!(k.contains(5), "kept after the minimize sprite ends");
    k.observe(&[], &[1, 2]);
    assert!(k.contains(5), "still kept while it stays minimized");
    k.observe(&[sprite(5, Effect::Restore)], &[1, 2]);
    assert!(
        !k.contains(5),
        "the restore takes it over; the live tile keeps it from then on"
    );
}

#[test]
fn a_kept_snapshot_is_dropped_when_the_window_is_back_among_the_tiles_or_gone() {
    let mut k = KeptSnapshots::default();
    k.observe(&[sprite(5, Effect::Minimize)], &[]);
    k.observe(&[], &[5]);
    assert!(!k.contains(5), "visible again (restored without a sprite)");
    k.observe(&[sprite(6, Effect::Minimize)], &[]);
    k.observe(&[sprite(6, Effect::Close)], &[]);
    assert!(!k.contains(6), "closed while minimized: nothing to restore");
}

#[test]
fn only_a_few_snapshots_are_kept_oldest_dropped_first() {
    let mut k = KeptSnapshots::default();
    for id in 0..(MAX_KEPT_SNAPSHOTS as isize + 3) {
        k.observe(&[sprite(id, Effect::Minimize)], &[]);
    }
    assert!(
        !k.contains(0) && !k.contains(1) && !k.contains(2),
        "the oldest are gone"
    );
    assert!(
        k.contains(MAX_KEPT_SNAPSHOTS as isize + 2),
        "the newest is kept"
    );
    assert_eq!(k.len(), MAX_KEPT_SNAPSHOTS);
}

// ---- whole pixels: a fractional offset smears a window's title bar and text ----

#[test]
fn a_slide_lands_on_whole_pixels_and_keeps_its_exact_size() {
    let (from, to) = (r(960, -1032, 957, 1032), r(960, 0, 957, 1032));
    for i in 0..=40 {
        let f = sample(Effect::Open, from, to, i as f64 / 40.);
        let s = snap(from, to, f.rect);
        assert_eq!(
            (s.w, s.h),
            (957., 1032.),
            "a slide never resizes the picture"
        );
        assert_eq!(
            (s.x.fract(), s.y.fract()),
            (0., 0.),
            "whole pixels at step {i}: {s:?}"
        );
    }
}

#[test]
fn a_resize_snaps_every_edge_to_a_whole_pixel() {
    let (from, to) = (r(0, 0, 957, 1032), r(0, 0, 1920, 1032));
    for i in 0..=40 {
        let f = sample(Effect::FullscreenEnter, from, to, i as f64 / 40.);
        let s = snap(from, to, f.rect);
        for v in [s.x, s.y, s.w, s.h, s.x + s.w, s.y + s.h] {
            assert_eq!(v.fract(), 0., "step {i}: {s:?}");
        }
    }
}

// ---- non-empty monitor: slide out from / back underneath the neighbour tile ----

#[test]
fn tuck_behind_landscape_portrait_and_grouped_fallback() {
    // Landscape: window to the right of neighbour aligns its right edge with neighbour's right edge.
    let left = r(0, 0, 957, 1032);
    let right = r(963, 0, 957, 1032);
    assert_eq!(tuck_behind(right, left, true), (left, ClipSide::RightOf));
    // Landscape: window to the left of neighbour aligns its left edge with neighbour's left edge.
    assert_eq!(tuck_behind(left, right, true), (right, ClipSide::LeftOf));
    // Landscape with unequal widths: right window wider than left neighbour still aligns right edge.
    let narrow = r(0, 0, 600, 1032);
    let wide = r(606, 0, 957, 1032);
    assert_eq!(
        tuck_behind(wide, narrow, true),
        (r(600 - 957, 0, 957, 1032), ClipSide::RightOf)
    );

    // Portrait: vertical strip tucks above/below neighbour along Y.
    let top = r(0, 0, 1080, 933);
    let bottom = r(0, 939, 1080, 933);
    assert_eq!(tuck_behind(bottom, top, false), (top, ClipSide::Below));
    assert_eq!(tuck_behind(top, bottom, false), (bottom, ClipSide::Above));

    // Grouped sibling in a single landscape column (same x/w, offset y): falls back to vertical tuck.
    let upper = r(0, 0, 1920, 990);
    let lower = r(0, 996, 1920, 990);
    assert_eq!(tuck_behind(upper, lower, true), (lower, ClipSide::Above));
    assert_eq!(tuck_behind(lower, upper, true), (upper, ClipSide::Below));
}

#[test]
fn clip_rect_for_underneath_clips_to_visible_half_plane_or_none() {
    let bound = r(0, 0, 1920, 1032);
    let anchor = r(0, 0, 957, 1032);
    assert_eq!(
        clip_rect_for_underneath(bound, anchor, ClipSide::RightOf),
        Some(r(957, 0, 1920 - 957, 1032))
    );
    assert_eq!(
        clip_rect_for_underneath(bound, bound, ClipSide::RightOf),
        None,
        "anchor covers full monitor -> completely hidden"
    );
    let right_anchor = r(722, 0, 957, 1032);
    assert_eq!(
        clip_rect_for_underneath(bound, right_anchor, ClipSide::LeftOf),
        Some(r(0, 0, 722, 1032))
    );
    // Portrait
    let pbound = r(0, 0, 1080, 1872);
    let panchor = r(0, 0, 1080, 933);
    assert_eq!(
        clip_rect_for_underneath(pbound, panchor, ClipSide::Below),
        Some(r(0, 933, 1080, 1872 - 933))
    );
    let panchor_bot = r(0, 939, 1080, 933);
    assert_eq!(
        clip_rect_for_underneath(pbound, panchor_bot, ClipSide::Above),
        Some(r(0, 0, 1080, 939))
    );
}

#[test]
fn non_empty_open_slides_out_from_underneath_origin_and_empty_open_keeps_edge_slide() {
    let left = r(0, 0, 957, 1032);
    let right = r(963, 0, 957, 1032);
    // Non-empty monitor: window 2 opens right of origin window 1.
    let s = resolve(
        &[Request {
            id: 2,
            effect: Effect::Open,
            origin: Some(1),
        }],
        |_| None,
        |id| match id {
            1 => Some(left),
            2 => Some(right),
            _ => None,
        },
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].from, left);
    assert_eq!(s[0].to, right);
    assert_eq!(
        s[0].underneath,
        Some(Underneath {
            anchor: 1,
            anchor_rect: left,
            clip: ClipSide::RightOf,
        })
    );

    // Empty monitor: origin is None -> keeps current top-edge slide with underneath: None.
    let full = r(0, 0, 1920, 1032);
    let empty = resolve(
        &[Request {
            id: 1,
            effect: Effect::Open,
            origin: None,
        }],
        |_| None,
        |id| (id == 1).then_some(full),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(empty[0].from, open_from(full, MON, Entry::Top));
    assert_eq!(empty[0].to, full);
    assert_eq!(empty[0].underneath, None);
}

#[test]
fn a_dropped_window_opens_from_its_drop_rect_not_from_the_origin_neighbour() {
    let left = r(0, 0, 957, 1032);
    let right = r(963, 0, 957, 1032);
    let dropped = r(420, 180, 1018, 1091);
    let s = resolve(
        &[Request {
            id: 2,
            effect: Effect::Open,
            origin: Some(1),
        }],
        |id| (id == 2).then_some(dropped),
        |id| match id {
            1 => Some(left),
            2 => Some(right),
            _ => None,
        },
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].from, dropped, "slide starts where the tab was dropped");
    assert_eq!(s[0].to, right);
    assert_eq!(
        s[0].underneath, None,
        "drop start does not tuck under a neighbour"
    );
}

#[test]
fn non_empty_close_slides_underneath_neighbour_and_last_close_keeps_edge_slide() {
    let left = r(0, 0, 957, 1032);
    let right = r(963, 0, 957, 1032);

    // Closing right window while the left neighbour grows to fill the monitor: stays on top
    // and slides out the monitor edge (Win+W 2026-12-16 #5), not underneath the neighbour.
    let close_right = resolve(
        &[Request {
            id: 2,
            effect: Effect::Close,
            origin: Some(1),
        }],
        |id| match id {
            1 => Some(left),
            2 => Some(right),
            _ => None,
        },
        |id| (id == 1).then_some(r(0, 0, 1920, 1032)),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(close_right[0].from, right);
    assert_eq!(close_right[0].to, open_from(right, MON, Entry::Top));
    assert_eq!(close_right[0].underneath, None);

    // Closing leftmost window while the right neighbour grows to fill the monitor: same top-layer
    // edge slide.
    let close_left = resolve(
        &[Request {
            id: 1,
            effect: Effect::Close,
            origin: Some(2),
        }],
        |id| match id {
            1 => Some(left),
            2 => Some(right),
            _ => None,
        },
        |id| (id == 2).then_some(r(0, 0, 1920, 1032)),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(close_left[0].from, left);
    assert_eq!(close_left[0].to, open_from(left, MON, Entry::Top));
    assert_eq!(close_left[0].underneath, None);

    // Closing the last window on the monitor (origin: None): keeps current top-edge slide.
    let full = r(0, 0, 1920, 1032);
    let close_last = resolve(
        &[Request {
            id: 1,
            effect: Effect::Close,
            origin: None,
        }],
        |id| (id == 1).then_some(full),
        |_| None,
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(close_last[0].from, full);
    assert_eq!(close_last[0].to, open_from(full, MON, Entry::Top));
    assert_eq!(close_last[0].underneath, None);
}

#[test]
fn coalesced_closes_use_the_top_layer_edge_slide_not_a_closing_or_offscreen_anchor() {
    let full = r(0, 0, 1920, 1032);
    let left_off = r(-963, 0, 957, 1032);
    let mid = r(0, 0, 957, 1032);
    let right = r(963, 0, 957, 1032);
    // Two closes in one scene: middle and right close, leaving the leftmost window grown to the
    // full monitor. The first close's origin is a closing window; the second's anchor was scrolled
    // off-monitor. Both must stay on top and slide out the monitor edge, not tuck under anything.
    let closes = resolve(
        &[
            Request {
                id: 2,
                effect: Effect::Close,
                origin: Some(1),
            },
            Request {
                id: 3,
                effect: Effect::Close,
                origin: Some(2),
            },
        ],
        |id| match id {
            1 => Some(left_off),
            2 => Some(mid),
            3 => Some(right),
            _ => None,
        },
        |id| (id == 1).then_some(full),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(closes.len(), 2, "both closing windows animate: {closes:?}");
    for sp in &closes {
        assert_eq!(
            sp.underneath, None,
            "a coalesced close stays on top of the growing neighbour: {sp:?}"
        );
        assert_eq!(sp.to, open_from(sp.from, MON, Entry::Top));
    }

    // Four windows: closing the rightmost pair leaves two half tiles in view. Both closes stay on
    // top so neither is clipped out while the remaining tiles scroll in.
    let left_off_2 = r(-1926, 0, 957, 1032);
    let right_off = r(-963, 0, 957, 1032);
    let pair = resolve(
        &[
            Request {
                id: 3,
                effect: Effect::Close,
                origin: Some(2),
            },
            Request {
                id: 4,
                effect: Effect::Close,
                origin: Some(2),
            },
        ],
        |id| match id {
            1 => Some(left_off_2),
            2 => Some(right_off),
            3 => Some(mid),
            4 => Some(right),
            _ => None,
        },
        |id| match id {
            1 => Some(mid),
            2 => Some(right),
            _ => None,
        },
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(pair.len(), 2);
    for sp in &pair {
        assert_eq!(sp.underneath, None, "both closes stay on top: {sp:?}");
        assert_eq!(sp.to, open_from(sp.from, MON, Entry::Top));
    }

    // A single close beside a neighbour that fills the monitor uses the edge slide even when the
    // anchor's old rectangle was scrolled off-monitor / clipped.
    let single = resolve(
        &[Request {
            id: 2,
            effect: Effect::Close,
            origin: Some(1),
        }],
        |id| match id {
            1 => Some(left_off),
            2 => Some(mid),
            _ => None,
        },
        |id| (id == 1).then_some(full),
        |_| Some(mon()),
        MAX_CONCURRENT,
    );
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].underneath, None);
    assert_eq!(single[0].to, open_from(mid, MON, Entry::Top));

    // Portrait: two stacked closes leaving the top window grown to the portrait work area.
    let pmon = (r(0, 0, 1080, 1920), Entry::Left);
    let pfull = r(0, 0, 1080, 1872);
    let ptop_off = r(0, -939, 1080, 933);
    let pmid = r(0, 0, 1080, 933);
    let pbottom = r(0, 939, 1080, 933);
    let portrait = resolve(
        &[
            Request {
                id: 2,
                effect: Effect::Close,
                origin: Some(1),
            },
            Request {
                id: 3,
                effect: Effect::Close,
                origin: Some(2),
            },
        ],
        |id| match id {
            1 => Some(ptop_off),
            2 => Some(pmid),
            3 => Some(pbottom),
            _ => None,
        },
        |id| (id == 1).then_some(pfull),
        |_| Some(pmon),
        MAX_CONCURRENT,
    );
    assert_eq!(portrait.len(), 2);
    for sp in &portrait {
        assert_eq!(sp.underneath, None);
        assert_eq!(sp.to, open_from(sp.from, pmon.0, pmon.1));
    }
}

#[test]
fn portrait_non_empty_open_and_close_slide_underneath_vertically() {
    let pmon = (r(0, 0, 1080, 1920), Entry::Left);
    let top = r(0, 0, 1080, 933);
    let bottom = r(0, 939, 1080, 933);
    let opened = resolve(
        &[Request {
            id: 2,
            effect: Effect::Open,
            origin: Some(1),
        }],
        |_| None,
        |id| match id {
            1 => Some(top),
            2 => Some(bottom),
            _ => None,
        },
        |_| Some(pmon),
        MAX_CONCURRENT,
    );
    assert_eq!((opened[0].from, opened[0].to), (top, bottom));
    assert_eq!(
        opened[0].underneath,
        Some(Underneath {
            anchor: 1,
            anchor_rect: top,
            clip: ClipSide::Below,
        })
    );
    let closed = resolve(
        &[Request {
            id: 2,
            effect: Effect::Close,
            origin: Some(1),
        }],
        |id| match id {
            1 => Some(top),
            2 => Some(bottom),
            _ => None,
        },
        |id| (id == 1).then_some(r(0, 0, 1080, 1872)),
        |_| Some(pmon),
        MAX_CONCURRENT,
    );
    assert_eq!(
        (closed[0].from, closed[0].to),
        (bottom, open_from(bottom, pmon.0, pmon.1))
    );
    assert_eq!(closed[0].underneath, None);
}

#[test]
fn underneath_clip_tracks_simultaneously_resizing_neighbour_with_zero_bleed() {
    let bound = r(0, 0, 1920, 1140);
    // Neighbour shrinks from full width (1920) to left half (960) while new window slides out on RightOf.
    let n_from = r(0, 0, 1920, 1140);
    let n_to = r(0, 0, 960, 1140);
    for step in 0..=20 {
        let p = step as f64 / 20.0;
        let nf = snap(
            n_from,
            n_to,
            sample(Effect::FullscreenExit, n_from, n_to, p).rect,
        );
        let anchor = r(nf.x as i32, nf.y as i32, nf.w as i32, nf.h as i32);
        let clip = clip_rect_for_underneath(bound, anchor, ClipSide::RightOf);
        if step == 0 {
            assert_eq!(
                clip, None,
                "at t=0 neighbour fills monitor so underneath sprite must be 100% clipped"
            );
        } else {
            let c = clip.expect("revealed half-plane exists once neighbour shrinks");
            assert!(
                c.x >= anchor.x + anchor.w,
                "clip must never bleed over neighbour at step={step}"
            );
            assert!(
                c.x + c.w <= bound.x + bound.w && c.y >= bound.y && c.y + c.h <= bound.y + bound.h
            );
        }
    }
    // Portrait monitor: neighbour shrinks vertically while sibling emerges Below.
    let pbound = r(-1080, 0, 1080, 1872);
    let pn_from = r(-1080, 0, 1080, 1872);
    let pn_to = r(-1080, 0, 1080, 936);
    for step in 1..=20 {
        let p = step as f64 / 20.0;
        let nf = snap(
            pn_from,
            pn_to,
            sample(Effect::FullscreenExit, pn_from, pn_to, p).rect,
        );
        let anchor = r(nf.x as i32, nf.y as i32, nf.w as i32, nf.h as i32);
        let c = clip_rect_for_underneath(pbound, anchor, ClipSide::Below).unwrap();
        assert!(
            c.y >= anchor.y + anchor.h,
            "portrait clip must never bleed over top neighbour"
        );
        assert_eq!(c.x, pbound.x);
        assert_eq!(c.w, pbound.w);
    }
}

#[test]
fn rapid_interrupt_fullscreen_and_open_close_keeps_whole_pixels_and_valid_bounds() {
    let half = r(0, 0, 960, 1140);
    let full = r(0, 0, 1920, 1140);
    // Mid-flight FullscreenEnter at p=0.4 interrupted by FullscreenExit back to half.
    let mid_f = snap(
        half,
        full,
        sample(Effect::FullscreenEnter, half, full, 0.4).rect,
    );
    let mid = r(
        mid_f.x as i32,
        mid_f.y as i32,
        mid_f.w as i32,
        mid_f.h as i32,
    );
    assert!(mid.w > half.w && mid.w < full.w);
    for step in 0..=20 {
        let p = step as f64 / 20.0;
        let f = snap(mid, half, sample(Effect::FullscreenExit, mid, half, p).rect);
        assert_eq!(f.x.fract(), 0.0);
        assert_eq!(f.y.fract(), 0.0);
        assert_eq!(f.w.fract(), 0.0);
        assert_eq!(f.h.fract(), 0.0);
        assert!(f.w >= half.w as f32 && f.w <= mid.w as f32);
        assert_eq!(f.h, 1140.0);
    }
    // Mid-flight Open interrupted by Close keeps exact tile size on every frame.
    let off = open_from(half, full, Entry::Top);
    let mid_open = snap(off, half, sample(Effect::Open, off, half, 0.35).rect);
    let mid_o = r(
        mid_open.x as i32,
        mid_open.y as i32,
        mid_open.w as i32,
        mid_open.h as i32,
    );
    assert_eq!((mid_o.w, mid_o.h), (half.w, half.h));
    for step in 0..=20 {
        let p = step as f64 / 20.0;
        let f = snap(mid_o, off, sample(Effect::Close, mid_o, off, p).rect);
        assert_eq!((f.w, f.h), (half.w as f32, half.h as f32));
        assert_eq!(f.x.fract(), 0.0);
        assert_eq!(f.y.fract(), 0.0);
    }
}

#[test]
fn portrait_monitor_flanked_and_negative_coords_slides_cleanly() {
    let portrait = r(-1080, 0, 1080, 1920);
    let right_mon = r(0, 0, 1920, 1080);
    let left_mon = r(-3000, 0, 1920, 1080);
    assert_eq!(entry_for(portrait, &[right_mon], false), Entry::Left);
    assert_eq!(entry_for(portrait, &[left_mon], false), Entry::Right);
    assert_eq!(
        entry_for(portrait, &[left_mon, right_mon], false),
        Entry::Left
    );
    let slot = r(-1080, 0, 1080, 936);
    let start = open_from(slot, portrait, Entry::Left);
    assert_eq!(start, r(-2160, 0, 1080, 936));
    let end = snap(start, slot, sample(Effect::Open, start, slot, 1.0).rect);
    assert_eq!(
        (end.x as i32, end.y as i32, end.w as i32, end.h as i32),
        (-1080, 0, 1080, 936)
    );
}

#[test]
fn open_next_to_sliding_full_width_anchor_slides_from_right_edge_not_left() {
    // Incident #76: full-width anchor (0,0,1920,1140) scrolled left to (-963,0,1920,1140) while a
    // new half-width window opened at (963,0,957,1140). The new window must slide in from the right
    // monitor edge (1920) behind the moving anchor — never tucked on the left at x=0.
    let mon = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let anchor_prev = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let anchor_now = Rect {
        x: -963,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let new_slot = Rect {
        x: 963,
        y: 0,
        w: 957,
        h: 1140,
    };
    let reqs = vec![Request {
        id: 2,
        effect: Effect::Open,
        origin: Some(1),
    }];
    let sprites = resolve(
        &reqs,
        |id| (id == 1).then_some(anchor_prev),
        |id| match id {
            1 => Some(anchor_now),
            2 => Some(new_slot),
            _ => None,
        },
        |_| Some((mon, Entry::Right)),
        8,
    );
    assert_eq!(sprites.len(), 1);
    assert_eq!(
        sprites[0].underneath, None,
        "must not tuck underneath on the left"
    );
    assert_eq!(
        sprites[0].from.x, 1920,
        "must enter from the right monitor edge"
    );
    assert_eq!(sprites[0].to, new_slot);
}

#[test]
fn open_next_to_a_shrinking_anchor_slides_from_the_slot_edge_without_a_void() {
    // Incident 229 probe (2026-12-15, isolated Chromium copy): a full-width tile (0,0,1920,1140)
    // shrinks to (0,0,957,1140) while a second window opens at (963,0,957,1140). Tucking the new
    // window behind the anchor swept its right edge 957 -> 1920 and left desktop wallpaper (and
    // any unmanaged window) visible in the new tile for the whole animation. The new window must
    // enter at full size from the monitor's right edge, flush with the slot's outer edge.
    let mon = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let anchor_prev = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let anchor_now = Rect {
        x: 0,
        y: 0,
        w: 957,
        h: 1140,
    };
    let new_slot = Rect {
        x: 963,
        y: 0,
        w: 957,
        h: 1140,
    };
    let reqs = vec![Request {
        id: 2,
        effect: Effect::Open,
        origin: Some(1),
    }];
    // The real landscape daemon reports Entry::Top for every slot; the vacated-slot rule must not
    // depend on that entry side.
    let sprites = resolve(
        &reqs,
        |id| (id == 1).then_some(anchor_prev),
        |id| match id {
            1 => Some(anchor_now),
            2 => Some(new_slot),
            _ => None,
        },
        |_| Some((mon, Entry::Top)),
        8,
    );
    assert_eq!(sprites.len(), 1);
    assert_eq!(
        sprites[0].underneath, None,
        "the new window slides from the monitor edge, not from behind the anchor"
    );
    assert_eq!(
        sprites[0].from,
        Rect {
            x: 1920,
            y: 0,
            w: 957,
            h: 1140
        },
        "full size just beyond the right edge of the monitor"
    );
    assert_eq!(sprites[0].to, new_slot);
    // At every sample the new window's visible part reaches the monitor's right edge, and its left
    // edge never trails the anchor's receding right edge by more than the tile gap.
    let anchor_from = anchor_prev;
    let gap = new_slot.x - (anchor_now.x + anchor_now.w);
    for i in 0..=40 {
        let p = i as f64 / 40.;
        let a = sample(Effect::Open, anchor_from, anchor_now, p).rect;
        let b = sample(Effect::Open, sprites[0].from, sprites[0].to, p).rect;
        let (a_edge, b_left, b_right) = (
            f64::from(a.x) + f64::from(a.w),
            f64::from(b.x),
            f64::from(b.x) + f64::from(b.w),
        );
        assert!(
            b_right >= 1920. - 0.5,
            "step {i}: the new window must reach the right monitor edge (right = {b_right})"
        );
        assert!(
            b_left <= a_edge + gap as f64 + 0.5,
            "step {i}: void of {:.1} px between anchor edge {a_edge} and new window edge {b_left} (gap {gap})",
            b_left - a_edge
        );
    }
    // Mirror: an anchor that shrinks from the right leaves a slot on its left, which enters from
    // the monitor's left edge instead of tucking behind the anchor.
    let mirror_slot = Rect {
        x: 0,
        y: 0,
        w: 957,
        h: 1140,
    };
    let left_anchor_prev = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let left_anchor_now = Rect {
        x: 963,
        y: 0,
        w: 957,
        h: 1140,
    };
    let mirror = resolve(
        &reqs,
        |id| (id == 1).then_some(left_anchor_prev),
        |id| match id {
            1 => Some(left_anchor_now),
            2 => Some(mirror_slot),
            _ => None,
        },
        |_| Some((mon, Entry::Top)),
        8,
    );
    assert_eq!(mirror.len(), 1);
    assert_eq!(mirror[0].underneath, None);
    assert_eq!(
        mirror[0].from,
        Rect {
            x: -957,
            y: 0,
            w: 957,
            h: 1140
        }
    );
    assert_eq!(mirror[0].to, mirror_slot);
}
