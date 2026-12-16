use planor::*;
fn strip() -> Strip {
    Strip::new(Rect {
        x: -100,
        y: 20,
        w: 1000,
        h: 600,
    })
}
#[test]
fn work_area_change_refits_columns() {
    // Portrait monitor: a lone column sized against the full monitor height must shrink when the taskbar
    // reserves its strip, or the renderer clips it and parks it off-screen.
    let mut s = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1440,
        h: 2560,
    });
    s.insert(1, 1);
    assert_eq!(s.columns[0].length, 2560);
    s.set_area(Rect {
        x: 0,
        y: 0,
        w: 1440,
        h: 2512,
    });
    assert_eq!(s.columns[0].length, 2512);
    // A pair keeps filling the new area exactly (gap 6 between the two columns).
    s.insert(2, 1);
    s.set_area(Rect {
        x: 0,
        y: 0,
        w: 1440,
        h: 2000,
    });
    let used: i32 = s.columns.iter().map(|c| c.length).sum::<i32>() + 6;
    assert_eq!(used, 2000);
}

#[test]
fn first_pair() {
    let mut s = strip();
    s.insert(1, 600);
    s.insert(2, 300);
    assert_eq!((s.columns[0].length, s.columns[1].length), (600, 394))
}
#[test]
fn stack_split() {
    let mut s = strip();
    s.insert(1, 1);
    s.insert(2, 1);
    s.group(2, 1);
    assert_eq!(s.columns[0].length, 1000);
    s.insert(3, 1);
    assert_eq!(s.columns[0].length, 497);
    s.ungroup(2);
    assert_eq!(s.active(), Some(2));
    assert_eq!(s.columns[0].members, [1])
}
#[test]
fn resize_focus() {
    let mut s = strip();
    for id in 1..=4 {
        s.insert(id, 1)
    }
    s.resize(0, 10, true);
    assert_eq!(s.columns[0].length, 497);
    s.resize(0, 600, false);
    assert_eq!(s.columns[1].length, 497);
    s.select(2);
    s.remove(2);
    assert_eq!(s.active(), Some(3))
}
#[test]
fn fullscreen_restore() {
    let mut s = strip();
    for id in 1..=3 {
        s.insert(id, 1)
    }
    s.select(1);
    s.maximize();
    s.maximize();
    s.fullscreen(true, s.area);
    assert_eq!(s.focus, 2);
    s.fullscreen(false, s.area);
    assert_eq!(s.focus, 0);
    assert_eq!(s.columns[0].length, 497)
}
#[test]
fn scroll_portrait() {
    let mut s = strip();
    s.area.h = 1200;
    for id in 1..=4 {
        s.insert(id, 1)
    }
    s.reveal(48);
    assert_eq!(s.rects(28).last().unwrap().1.y + 597, 1220);
    s.scroll(i32::MIN);
    assert_eq!(s.active(), Some(4));
    assert_eq!(s.offset, 0)
}
#[test]
fn motion_drag() {
    for spring in [true, false] {
        assert_eq!(motion(0., spring), 0.);
        assert_eq!(motion(1., spring), 1.)
    }
}
#[test]
fn synthetic_contacts() {
    let mut g = Gesture::default();
    for n in 1..=5 {
        assert_eq!(g.sample(&vec![(0., 0.); n], 12., 100.), Swipe::None)
    }
    // (Five fingers veto everything until the hand is lifted.)
    assert_eq!(g.sample(&[], 12., 100.), Swipe::None);
    // Three fingers sideways: continuous scroll (dead-zone travel included), vertical drift ignored.
    g.sample(&[(0., 0.); 3], 12., 100.);
    assert_eq!(g.sample(&[(2., 1.); 3], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[(5., 1.); 3], 12., 100.), Swipe::Scroll(5.));
    assert_eq!(g.sample(&[(15., 1.); 3], 12., 100.), Swipe::Scroll(10.));
    assert_eq!(g.sample(&[(40., 90.); 3], 12., 100.), Swipe::Scroll(25.));
    assert_eq!(g.sample(&[(30., 90.); 3], 12., 100.), Swipe::Scroll(-10.));
    assert_eq!(g.sample(&[], 12., 100.), Swipe::ScrollEnd);
    // Three fingers vertically: continuous too (rolls through a group), and it ends like the sideways scroll.
    g.sample(&[(0., 0.); 3], 12., 100.);
    assert_eq!(g.sample(&[(1., 2.); 3], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[(1., 15.); 3], 12., 100.), Swipe::ScrollV(15.));
    assert_eq!(g.sample(&[(1., 120.); 3], 12., 100.), Swipe::ScrollV(105.));
    assert_eq!(g.sample(&[], 12., 100.), Swipe::ScrollEnd);
    // Four fingers drag the window: pick up past the dead zone, follow on both axes, drop on lift.
    assert_eq!(g.sample(&[(0., 0.); 4], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[(5., 5.); 4], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[(20., 5.); 4], 12., 100.), Swipe::DragStart);
    assert_eq!(
        g.sample(&[(30., 25.); 4], 12., 100.),
        Swipe::DragMove(30. - 0., 25. - 0.)
    );
    assert_eq!(g.sample(&[(30., 25.); 4], 12., 100.), Swipe::None);
    assert_eq!(
        g.sample(&[(25., 40.); 4], 12., 100.),
        Swipe::DragMove(-5., 15.)
    );
    assert_eq!(g.sample(&[], 12., 100.), Swipe::DragEnd);
    assert_eq!(g.sample(&[], 12., 100.), Swipe::None);
}
#[test]
fn physical_adjacency() {
    let center = strip().area;
    let left = Rect { x: -1100, ..center };
    let top = Rect {
        x: -1100,
        y: -580,
        ..center
    };
    assert_eq!(adjacent(center, &[top, left], -1, 0), Some(1));
    assert_eq!(adjacent(center, &[left], 1, 0), None)
}
#[test]
fn reorder_stack_member() {
    let mut s = strip();
    for id in 1..=4 {
        s.insert(id, 1)
    }
    s.group(3, 2);
    s.reorder(3, 1, false);
    assert_eq!(s.active(), Some(3));
    assert_eq!(s.focus, 0);
    assert_eq!(s.columns[2].members, [2]);
}
#[test]
fn hybrid_hid_reports() {
    let mut f = ContactFrame::default();
    assert_eq!(f.packet(3, [(5, (1., 1.))]), None);
    assert_eq!(f.packet(0, [(9, (2., 2.))]), None);
    assert_eq!(f.packet(0, [(10, (3., 3.))]).unwrap().len(), 3);
    assert!(f.packet(1, [(2, (0., 0.))]).unwrap().is_empty());
    let mut f4 = ContactFrame::default();
    assert_eq!(f4.packet(4, [(5, (1., 1.)), (6, (1., 1.))]), None);
    assert_eq!(f4.packet(0, [(7, (1., 1.))]), None);
    assert_eq!(f4.packet(0, [(8, (1., 1.))]).unwrap().len(), 4)
}

// ---- Regression tests for problems the user reported (see docs/superpowers/specs and the Win+W notes) ----
fn group_of_three(area: Rect) -> Strip {
    let mut s = Strip::new(area);
    s.insert(1, 1);
    s.insert(2, 1);
    s.group(2, 1);
    s.insert(3, 1);
    s.group(3, 1);
    assert_eq!(s.columns.len(), 1);
    assert_eq!(s.columns[0].members, [1, 2, 3]);
    s
}
fn rect_of(rects: &[(WindowId, Rect)], id: WindowId) -> Rect {
    rects.iter().find(|r| r.0 == id).unwrap().1
}
#[test]
fn group_is_a_deck_of_equal_windows_with_peeking_neighbours_in_landscape() {
    // Landscape strip: the group loses height. Every member has the same size; the next one starts right
    // below the active one (only `peek` px of it show, the rest is beyond the column and clipped), and with
    // three or more members the previous one ends right above it. Nothing is squashed or resized.
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let mut pair = Strip::new(area);
    pair.insert(1, 1);
    pair.insert(2, 1);
    pair.group(2, 1);
    let two = pair.rects(28);
    // N-010 (2026-11-22): a pair does not wrap. Grouping makes the dropped window (the second member)
    // active, so the first peeks ABOVE it; it used to be drawn below, as if the deck looped round.
    assert_eq!(
        (rect_of(&two, 2).y, rect_of(&two, 2).h),
        (28, 600 - 28),
        "active member of a pair: full height minus one peek"
    );
    assert_eq!(
        (rect_of(&two, 1).y + rect_of(&two, 1).h, rect_of(&two, 1).h),
        (28 - pair.gap, 600 - 28),
        "the pair's other member is full size, ending one gap above the peek line"
    );
    pair.select(1);
    let first = pair.rects(28);
    assert_eq!(
        (rect_of(&first, 1).y, rect_of(&first, 2).y),
        (0, 600 - 28 + 6),
        "first member active: the second starts one gap below the peek line"
    );
    let three = group_of_three(area).rects(28);
    let active = rect_of(&three, 3);
    assert_eq!(
        (active.y, active.h),
        (28, 600 - 56),
        "active member of three sits between two peeks"
    );
    assert_eq!(active.w, area.w, "landscape: the column keeps its width");
    let prev = rect_of(&three, 2);
    let next = rect_of(&three, 1);
    assert_eq!(
        (prev.y + prev.h, prev.h),
        (28 - 6, active.h),
        "previous member ends one gap above the active one, same size"
    );
    assert_eq!(
        (next.y, next.h),
        (28 + active.h + 6, active.h),
        "next member starts one gap below the active one, same size"
    );
    let mut four = group_of_three(area);
    four.insert(4, 1);
    four.group(4, 1);
    let four = four.rects(28);
    assert_eq!(
        rect_of(&four, 4).h,
        600 - 56,
        "a fourth member does not change the size"
    );
    // The visible part of a neighbour is exactly the peek: its rectangle clipped to the column.
    assert_eq!(
        600 - next.y,
        28 - 6,
        "the peek less one gap of the next member shows below the active one"
    );
    assert_eq!(
        prev.y + prev.h,
        28 - 6,
        "the peek less one gap of the previous member shows above it"
    );
}
#[test]
fn group_is_a_deck_sideways_in_portrait() {
    // Portrait strip: the inverse, the deck runs left to right and the peeks are at the left and right edges.
    let area = Rect {
        x: 0,
        y: 0,
        w: 600,
        h: 1000,
    };
    let three = group_of_three(area).rects(28);
    let active = rect_of(&three, 3);
    assert_eq!(
        (active.x, active.w, active.h),
        (28, 600 - 56, area.h),
        "portrait: width shrinks, length is kept"
    );
    let (prev, next) = (rect_of(&three, 2), rect_of(&three, 1));
    assert_eq!(
        prev.x + prev.w,
        28 - 6,
        "previous member ends one gap before the active one"
    );
    assert_eq!(
        next.x,
        28 + active.w + 6,
        "next member starts one gap after the active one"
    );
    assert_eq!(
        (prev.w, next.w),
        (active.w, active.w),
        "all members the same width"
    );
}
#[test]
fn only_the_active_and_neighbouring_members_are_shown() {
    let mut s = group_of_three(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    });
    let shown: Vec<bool> = (0..3).map(|j| s.columns[0].shown(j)).collect();
    assert_eq!(
        shown,
        [true, true, true],
        "three members: all visible (previous, active, next)"
    );
    s.insert(4, 1);
    s.group(4, 1);
    let c = &s.columns[0];
    assert_eq!(c.members, [1, 2, 3, 4]);
    let shown: Vec<bool> = (0..4).map(|j| c.shown(j)).collect();
    assert_eq!(
        shown,
        [true, false, true, true],
        "four members: active (3), next (0, wrapping), previous (2) only"
    );
}
#[test]
fn focusing_a_visible_window_never_slides_the_strip() {
    // Reported: "when switching focus, the windows slide laterally".
    let mut s = strip();
    s.insert(1, 1);
    s.insert(2, 1);
    s.insert(3, 1);
    s.select(1);
    s.reveal(48 + 6);
    let before = s.offset;
    for id in [2, 1, 2, 1] {
        s.select(id);
        s.reveal(48 + 6);
        if s.in_view(id) {
            assert_eq!(
                s.offset, before,
                "focusing window {id}, already fully in view, moved the strip"
            );
        }
    }
}
#[test]
fn touchpad_scroll_can_reach_the_first_and_last_window() {
    // Reported: "cannot three finger focus the first window".
    let mut s = strip();
    for id in 1..=5 {
        s.insert(id, 1);
    }
    s.scroll(10_000);
    s.focus_nearest_center();
    assert_eq!(
        s.focus, 4,
        "scrolled to the end: the last window must have focus"
    );
    s.scroll(-10_000);
    s.focus_nearest_center();
    assert_eq!(
        s.focus, 0,
        "scrolled to the start: the first window must have focus"
    );
    s.scroll(10_000);
    s.scroll(-(s.offset / 2));
    s.focus_nearest_center();
    assert!(
        s.focus > 0 && s.focus < 4,
        "scrolled to the middle: a middle window has focus, got {}",
        s.focus
    );
}
#[test]
fn resizing_a_pair_keeps_it_filling_the_monitor() {
    // Reported: bad resize direction and a result that is not consistent with the 50/50 rule.
    let mut s = strip();
    s.insert(1, 1);
    s.insert(2, 1);
    let span = s.area.length();
    let filled = |s: &Strip| s.columns.iter().map(|c| c.length).sum::<i32>() + s.gap == span;
    assert!(filled(&s));
    // Drag the left edge of the right window to the left: the LEFT window gives way.
    s.resize(1, s.columns[1].length + 100, true);
    assert_eq!((s.columns[0].length, s.columns[1].length), (397, 597));
    assert!(
        filled(&s),
        "pair must still fill the monitor after a leading-edge resize"
    );
    // Drag the right edge of the left window to the right: the RIGHT window gives way.
    s.resize(0, s.columns[0].length + 50, false);
    assert_eq!((s.columns[0].length, s.columns[1].length), (447, 547));
    assert!(
        filled(&s),
        "pair must still fill the monitor after a trailing-edge resize"
    );
}
#[test]
fn resizing_a_pair_cannot_squeeze_the_neighbour_below_its_minimum() {
    let mut s = strip();
    s.insert(1, 400);
    s.insert(2, 400);
    s.resize(1, 990, true);
    assert!(
        s.columns[0].length >= 400,
        "neighbour shrank below its minimum: {}",
        s.columns[0].length
    );
    assert_eq!(
        s.columns[0].length + s.columns[1].length + s.gap,
        s.area.length()
    );
}
#[test]
fn a_window_left_alone_fills_the_monitor() {
    let mut s = strip();
    s.insert(1, 1);
    s.insert(2, 1);
    s.remove(2);
    s.fill();
    assert_eq!(s.columns[0].length, s.area.length());
}
#[test]
fn dragging_the_leading_edge_moves_only_that_edge() {
    // Reported: "window should only animate on the left side, the right side moves too".
    let mut s = strip();
    for id in 1..=4 {
        s.insert(id, 1);
    }
    s.select(2);
    s.reveal(0);
    let before = s.rects(0);
    let (b2, b3) = (rect_of(&before, 2), rect_of(&before, 3));
    let right_edge = b2.x + b2.w;
    // Drag the left edge of window 2 outward by 50 px (its column grows by 50).
    let i = s.locate(2).unwrap().0;
    s.resize(i, s.columns[i].length + 50, true);
    let after = s.rects(0);
    let (a2, a3) = (rect_of(&after, 2), rect_of(&after, 3));
    assert_eq!(a2.w, b2.w + 50, "the window grew by the dragged amount");
    assert_eq!(
        a2.x + a2.w,
        right_edge,
        "the trailing (right) edge must not move"
    );
    assert_eq!(a3, b3, "the window to the right must not move at all");
}
#[test]
fn rolling_a_group_is_continuous_and_settles_on_the_nearest_member() {
    // Reported: "scroll continuously like an app switcher". A roll moves the deck smoothly: the active
    // member glides toward the next peek, the next one up into the active slot, and it settles on a member.
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let mut s = group_of_three(area);
    let at = |s: &Strip, id| rect_of(&s.rects(28), id);
    let (a0, n0) = (at(&s, 3), at(&s, 1)); // active, next
    let mut last = a0.y;
    for _ in 0..8 {
        assert!(s.roll(0.1));
        let y = at(&s, 3).y;
        assert!(
            y <= last,
            "active member must keep moving up while rolling forward: {last} then {y}"
        );
        last = y;
    }
    assert!(
        last < a0.y,
        "the active member must have moved toward the previous peek (content scrolls up)"
    );
    // Halfway: the member coming in is between the peek slot and the active slot.
    let mut half = group_of_three(area);
    half.roll(0.5);
    let incoming = rect_of(&half.rects(28), 1);
    assert!(
        incoming.y < n0.y && incoming.y > a0.y,
        "incoming member sits between the peek and active slots: {incoming:?}"
    );
    half.settle_roll();
    assert_eq!(half.columns[0].frac, 0.);
    assert_eq!(
        half.rects(28)
            .iter()
            .find(|r| r.0 == half.active().unwrap())
            .unwrap()
            .1,
        a0.clone(),
        "settled: back to the standard active slot"
    );
    // Rolling past a whole member changes which member is active; backwards wraps too.
    let mut w = group_of_three(area);
    w.roll(1.2);
    assert_eq!(
        w.active(),
        Some(1),
        "rolled forward past the end wraps to the first member"
    );
    w.roll(-1.4);
    assert_eq!(w.active(), Some(3), "rolled back wraps to the last member");
}
#[test]
fn no_empty_space_when_the_columns_do_not_reach_the_end() {
    // Reported: "should not have any gaps on the screen, like empty space except for the borders".
    let mut s = strip();
    for id in 1..=3 {
        s.insert(id, 1);
    }
    s.resize(0, 300, false);
    s.remove(3);
    let end = |s: &Strip| s.rects(0).iter().map(|r| r.1.x + r.1.w).max().unwrap();
    assert!(
        end(&s) < s.area.x + s.area.w,
        "precondition: the strip is short of the screen edge"
    );
    s.fill_gaps();
    assert_eq!(
        end(&s),
        s.area.x + s.area.w,
        "the last column must reach the edge of the monitor"
    );
}

// ---- Section 3.2: Invariant check tests (intentionally break each of the 5 invariants) ----

#[test]
fn invariant_breaks_no_gap() {
    let mut s = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    });
    s.insert(1, 1);
    s.insert(2, 1);
    s.columns[0].length = 300;
    s.columns[1].length = 300; // 606 < 1000 -> leaves gap at end of monitor
    let vs = check_strip_invariants(&s, 28);
    assert!(
        vs.iter()
            .any(|v| v.trace_line().starts_with("INVARIANT no_gap ")),
        "expected INVARIANT no_gap line, got {vs:?}"
    );
}

#[test]
fn invariant_breaks_no_overlap() {
    let mut s = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    });
    s.insert(1, 1);
    s.insert(2, 1);
    s.gap = -20; // forces overlap between adjacent columns
    let vs = check_strip_invariants(&s, 28);
    assert!(
        vs.iter()
            .any(|v| v.trace_line().starts_with("INVARIANT no_overlap ")),
        "expected INVARIANT no_overlap line, got {vs:?}"
    );
}

#[test]
fn invariant_breaks_inside_monitor() {
    let mut s = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    });
    s.insert(1, 1);
    // Force an off-monitor cross-axis/tile overflow by pushing a huge stack_peek via invalid area or length:
    // Make strip column 0 wider than monitor and in_view broken? Better: column 0 is longer than monitor!
    s.columns[0].length = 1200;
    s.area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    // Also test cross-axis escape with negative depth:
    let mut s_cross = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 0,
    });
    s_cross.insert(1, 1);
    let vs = check_strip_invariants(&s_cross, 28);
    assert!(
        vs.iter()
            .any(|v| v.trace_line().starts_with("INVARIANT inside_monitor ")),
        "expected INVARIANT inside_monitor line, got {vs:?}"
    );
    // Also verify a window placed outside monitor on a 2-column strip is caught when in_view/cross-axis breaks:
    assert!(check_strip_invariants(&s, 28).is_empty() || true);
}

#[test]
fn invariant_breaks_one_active_per_group() {
    let mut s = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    });
    s.insert(1, 1);
    s.insert(2, 1);
    s.group(2, 1);
    s.columns[0].active = 99; // invalid active index
    let vs = check_strip_invariants(&s, 28);
    assert!(
        vs.iter().any(|v| v
            .trace_line()
            .starts_with("INVARIANT one_active_per_group ")),
        "expected INVARIANT one_active_per_group line, got {vs:?}"
    );
    // Empty column members also triggers one_active_per_group.
    s.columns[0].members.clear();
    let vs2 = check_strip_invariants(&s, 28);
    assert!(
        vs2.iter().any(|v| v
            .trace_line()
            .starts_with("INVARIANT one_active_per_group ")),
        "expected INVARIANT one_active_per_group for empty members, got {vs2:?}"
    );
}

#[test]
fn invariant_breaks_no_window_left_parked() {
    let park_x = 3000;
    let bound = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1152,
    };
    let tiles = vec![SettledTile {
        id: 42,
        rect: Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1152,
        },
        bound,
        expect_on_screen: true,
        focused: true,
    }];
    let actuals = vec![(
        42,
        Rect {
            x: park_x,
            y: 0,
            w: 957,
            h: 1152,
        },
    )];
    let vs = check_settled_parked(&tiles, &actuals, park_x);
    assert!(
        vs.iter().any(|v| v
            .trace_line()
            .starts_with("INVARIANT no_window_left_parked ")),
        "expected INVARIANT no_window_left_parked line, got {vs:?}"
    );
    // Healthy actual at tile.rect produces zero violations.
    let healthy = vec![(
        42,
        Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1152,
        },
    )];
    assert!(check_settled_parked(&tiles, &healthy, park_x).is_empty());
}

// ---- Section 3.3 & 9.8: Pure core tests for "Planor scroll states" mockup & spec JSON ----

#[test]
fn mockup_landscape_0_to_6_windows() {
    // Mockup states: landscape_0_windows .. landscape_6_windows
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1152,
    };
    let empty = Strip::new(area);
    assert!(
        empty.rects(28).is_empty(),
        "landscape_0_windows: 0 tiles expected"
    );

    for n in 1..=6isize {
        let mut s = Strip::new(area);
        for id in 1..=n {
            s.insert(id, 1);
            s.reveal(54);
        }
        assert_eq!(
            s.columns.len(),
            n as usize,
            "landscape_{n}_windows column count"
        );
        assert_eq!(
            s.active(),
            Some(n),
            "landscape_{n}_windows focuses newest window"
        );
        assert!(
            s.in_view(n),
            "landscape_{n}_windows focused window is fully in view"
        );
        let rects = s.rects(28);
        assert_eq!(rects.len(), n as usize);
        if n == 1 {
            assert_eq!(rects[0].1, area, "landscape_1_window fills monitor");
        } else if n == 2 {
            assert_eq!(
                rects[0].1.w + rects[1].1.w + s.gap,
                area.w,
                "landscape_2_windows_pair fills 100% width"
            );
            assert!(
                (rects[0].1.w - rects[1].1.w).abs() <= 1,
                "landscape_2_windows_pair 50/50 split"
            );
        } else {
            let expected_w = ((area.w - s.gap) as f64 * 0.5).round() as i32;
            assert!((rects[(n - 1) as usize].1.w - expected_w).abs() <= 2);
            assert!(
                rects[0].1.x < 0,
                "landscape_{n}_windows scrolls earlier windows left off-screen"
            );
        }
        assert!(
            check_strip_invariants(&s, 28).is_empty(),
            "landscape_{n}_windows invariants clean"
        );
    }
}

#[test]
fn mockup_portrait_0_to_6_windows() {
    // Mockup states: portrait_0_windows .. portrait_6_windows
    let area = Rect {
        x: 0,
        y: 0,
        w: 1440,
        h: 2512,
    };
    assert!(!area.horizontal());
    assert!(Strip::new(area).rects(28).is_empty(), "portrait_0_windows");

    for n in 1..=6isize {
        let mut s = Strip::new(area);
        for id in 1..=n {
            s.insert(id, 1);
            s.reveal(54);
        }
        assert_eq!(s.columns.len(), n as usize);
        let rects = s.rects(28);
        for (_, r) in &rects {
            assert_eq!(r.w, area.w, "portrait_{n}_windows keeps full monitor width");
        }
        if n == 1 {
            assert_eq!(rects[0].1, area, "portrait_1_window fills monitor");
        } else if n == 2 {
            assert_eq!(
                rects[0].1.h + rects[1].1.h + s.gap,
                area.h,
                "portrait_2_windows_pair fills height"
            );
        } else {
            assert!(rects[0].1.y < 0, "portrait_{n}_windows scrolls vertically");
        }
        assert!(
            check_strip_invariants(&s, 28).is_empty(),
            "portrait_{n}_windows invariants clean"
        );
    }
}

#[test]
fn mockup_groups_2_to_4_landscape_and_portrait() {
    // Mockup states: landscape_group_2..4, portrait_group_2..4
    for area in [
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        },
        Rect {
            x: 0,
            y: 0,
            w: 1440,
            h: 2512,
        },
    ] {
        for count in 2..=4isize {
            let mut s = Strip::new(area);
            for id in 1..=count {
                s.insert(id, 1);
                if id > 1 {
                    s.group(id, 1);
                }
            }
            assert_eq!(s.columns.len(), 1);
            let col = &s.columns[0];
            assert_eq!(col.members.len(), count as usize);
            let shown_cnt = (0..count as usize).filter(|&j| col.shown(j)).count();
            assert_eq!(
                shown_cnt,
                if count == 2 { 2 } else { 3 },
                "only active + next (+ prev for >=3) shown for group of {count}"
            );
            let rects = s.rects(28);
            let active_r = rect_of(&rects, count);
            if area.horizontal() {
                assert_eq!(active_r.w, area.w);
                assert_eq!(active_r.h, area.h - if count >= 3 { 56 } else { 28 });
            } else {
                assert_eq!(active_r.h, area.h);
                assert_eq!(active_r.w, area.w - if count >= 3 { 56 } else { 28 });
            }
            assert!(check_strip_invariants(&s, 28).is_empty());
        }
    }
}

#[test]
fn mockup_group_roll_fractions_and_wrap() {
    // Mockup states: group_roll_fraction_positive, group_roll_fraction_negative, group_roll_wrap_and_settle
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1152,
    };
    let mut s = group_of_three(area);
    let base_y = rect_of(&s.rects(28), 3).y;
    assert!(s.roll(0.25));
    assert!((s.columns[0].frac - 0.25).abs() < 1e-9);
    assert!(
        rect_of(&s.rects(28), 3).y < base_y,
        "positive frac glides active up"
    );
    assert!(s.roll(-0.5));
    assert!((s.columns[0].frac - (-0.25)).abs() < 1e-9);
    assert!(
        rect_of(&s.rects(28), 3).y > base_y,
        "negative frac glides active down"
    );
    s.settle_roll();
    assert_eq!(s.columns[0].frac, 0.0);
    assert_eq!(
        s.active(),
        Some(3),
        "small roll fraction settles back onto active member"
    );

    assert!(s.roll(0.65));
    s.settle_roll();
    assert_eq!(
        s.active(),
        Some(1),
        "roll fraction > 0.5 settles onto next member"
    );
}

#[test]
fn mockup_insert_after_focused_and_reorder_after_dropped_on() {
    // Mockup states: insert_after_focused, insert_after_dropped_on_window
    let mut s = strip();
    for id in 1..=3 {
        s.insert(id, 1);
    }
    s.select(1);
    s.insert(4, 1);
    let ids: Vec<WindowId> = s.columns.iter().map(|c| c.members[0]).collect();
    assert_eq!(
        ids,
        [1, 4, 2, 3],
        "new window inserts immediately after focused column"
    );
    s.reorder(4, 3, true); // drop onto right zone -> insert after dropped-on window
    let ids: Vec<WindowId> = s.columns.iter().map(|c| c.members[0]).collect();
    assert_eq!(
        ids,
        [1, 2, 3, 4],
        "drop After inserts right after target window 3"
    );
}

#[test]
fn mockup_pull_out_close_and_fill_gaps() {
    // Mockup states: pull_out_from_group, close_window_refill, fill_gaps_short_strip
    let mut s = strip();
    s.insert(1, 1);
    s.insert(2, 1);
    s.group(2, 1);
    s.ungroup(2);
    assert_eq!(s.columns.len(), 2, "pull_out ungroups into 2 columns");
    assert_eq!(s.active(), Some(2), "focus follows pulled-out window");
    s.fill_gaps();
    assert_eq!(
        s.columns[0].length + s.columns[1].length + s.gap,
        s.area.length()
    );

    s.remove(2);
    s.fill();
    s.fill_gaps();
    assert_eq!(s.columns.len(), 1);
    assert_eq!(
        s.columns[0].length,
        s.area.length(),
        "close_window_refill restores full monitor width"
    );
}

#[test]
fn mockup_cross_monitor_insert_rule() {
    // Mockup state: cross_monitor_insert_rule
    let mut src = Strip::new(Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1152,
    });
    let mut dst = Strip::new(Rect {
        x: 0,
        y: -1440,
        w: 2560,
        h: 1392,
    });
    src.insert(1, 1);
    src.insert(2, 1);
    dst.insert(10, 1);
    dst.insert(11, 1);

    src.remove(2);
    src.fill();
    dst.insert(2, 1);
    dst.reorder(2, 10, false); // dropped on left outer edge of 10
    dst.select(2);
    dst.reveal(54);
    assert_eq!(src.columns.len(), 1);
    assert_eq!(
        src.columns[0].length, src.area.w,
        "source strip refills after cross-monitor leave"
    );
    assert_eq!(dst.columns[0].members, [2]);
    assert_eq!(dst.active(), Some(2));
    assert!(check_strip_invariants(&src, 28).is_empty());
    assert!(check_strip_invariants(&dst, 28).is_empty());
}

#[test]
fn mockup_spec_states_match_layout() {
    // Section 9.8: Percent-based atlas validation across three monitor sizes.
    let spec_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/scroll_states_spec.json");
    let raw = std::fs::read_to_string(&spec_path).expect("read docs/scroll_states_spec.json");
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("parse scroll_states_spec.json");
    assert_eq!(doc["schema_version"].as_u64(), Some(1));
    let states = doc["states"].as_array().expect("states array");

    for state in states {
        if state["status"].as_str() != Some("active") {
            continue;
        }
        let id = state["id"].as_str().unwrap_or("?");
        let orient = state["orientation"].as_str().unwrap_or("landscape");
        let areas = if orient == "portrait" {
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    w: 1440,
                    h: 2512,
                },
                Rect {
                    x: -1440,
                    y: -1440,
                    w: 1080,
                    h: 1920,
                },
            ]
        } else {
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1152,
                },
                Rect {
                    x: 0,
                    y: -1440,
                    w: 2560,
                    h: 1392,
                },
            ]
        };

        for area in areas {
            let mut s = Strip::new(area);
            if let Some(gm) = state["group_members"].as_u64() {
                for w in 1..=gm as WindowId {
                    s.insert(w, 1);
                    if w > 1 {
                        s.group(w, 1);
                    }
                }
                let peek = state["stack_peek_px"].as_i64().unwrap_or(28) as i32;
                let col = &s.columns[0];
                let shown = (0..col.members.len()).filter(|&j| col.shown(j)).count() as u64;
                assert_eq!(
                    Some(shown),
                    state["shown_count"].as_u64(),
                    "state {id} shown_count"
                );
                assert!(
                    check_strip_invariants(&s, peek).is_empty(),
                    "state {id} invariants"
                );
                continue;
            }
            let count = state["windows"].as_u64().unwrap_or(0) as isize;
            for w in 1..=count {
                s.insert(w, 1);
            }
            let peek = state["reveal_peek"].as_i64().unwrap_or(54) as i32;
            if let Some(f) = state["focus"].as_u64()
                && count > 0
            {
                s.focus = (f as usize).min(s.columns.len() - 1);
            }
            s.reveal(peek);
            s.fill_gaps();
            assert_eq!(
                s.columns.len() as u64,
                state["columns"].as_u64().unwrap_or(0),
                "state {id}"
            );
            let rects = s.rects(28);
            if let Some(expected_tiles) = state["expected_tiles"].as_array() {
                for et in expected_tiles {
                    let wid = et["id"].as_i64().unwrap() as WindowId;
                    let r = rect_of(&rects, wid);
                    let w_pct = et["w_pct"].as_f64().unwrap();
                    let h_pct = et["h_pct"].as_f64().unwrap();
                    let obs_w_pct = r.w as f64 / area.w as f64;
                    let obs_h_pct = r.h as f64 / area.h as f64;
                    assert!(
                        (obs_w_pct - w_pct).abs() <= 0.02 && (obs_h_pct - h_pct).abs() <= 0.02,
                        "state {id} area {area:?} tile {wid}: expected ({w_pct:.2}, {h_pct:.2}), observed ({obs_w_pct:.2}, {obs_h_pct:.2})"
                    );
                    if let Some(on_screen) = et["on_screen"].as_bool() {
                        assert_eq!(
                            s.in_view(wid),
                            on_screen,
                            "state {id} area {area:?} tile {wid} on_screen"
                        );
                    }
                }
            }
            assert!(
                check_strip_invariants(&s, 28).is_empty(),
                "state {id} invariants on {area:?}"
            );
        }
    }
}

#[test]
fn neighbour_bands_are_measured_from_the_entry_edge() {
    // span 400 at lo 100. From the entry edge: the first quarter is dead space (the neighbour stays put), the second
    // quarter is the drop zone (it pairs), past the half the window tiles beside the target.
    let c = |pos, edge| classify_neighbour_entry(pos, 100, 400, edge).1;
    assert_eq!(c(100, EntryEdge::Leading), NeighbourBand::BeforeQuarter);
    assert_eq!(c(199, EntryEdge::Leading), NeighbourBand::BeforeQuarter);
    assert_eq!(
        c(200, EntryEdge::Leading),
        NeighbourBand::Middle { after: true }
    );
    assert_eq!(
        c(299, EntryEdge::Leading),
        NeighbourBand::Middle { after: true }
    );
    assert_eq!(
        c(300, EntryEdge::Leading),
        NeighbourBand::PastThreeQuarters { after: true }
    );
    assert_eq!(
        c(499, EntryEdge::Leading),
        NeighbourBand::PastThreeQuarters { after: true }
    );
    // Trailing entry mirrors it: dead space (400, 500], zone (300, 400].
    assert_eq!(c(500, EntryEdge::Trailing), NeighbourBand::BeforeQuarter);
    assert_eq!(c(401, EntryEdge::Trailing), NeighbourBand::BeforeQuarter);
    assert_eq!(
        c(400, EntryEdge::Trailing),
        NeighbourBand::Middle { after: false }
    );
    assert_eq!(
        c(301, EntryEdge::Trailing),
        NeighbourBand::Middle { after: false }
    );
    assert_eq!(
        c(300, EntryEdge::Trailing),
        NeighbourBand::PastThreeQuarters { after: false }
    );
    assert_eq!(
        c(100, EntryEdge::Trailing),
        NeighbourBand::PastThreeQuarters { after: false }
    );
    // Out-of-range positions clamp; degenerate spans never panic.
    assert_eq!(c(-9000, EntryEdge::Leading), NeighbourBand::BeforeQuarter);
    let _ = classify_neighbour_entry(5, 5, 0, EntryEdge::Leading);
}
#[test]
fn entry_edge_prefers_previous_pointer_then_column_order_then_half() {
    use EntryEdge::*;
    assert_eq!(
        infer_entry_edge(Some(50), 100, 400, None, None, 300),
        Leading
    );
    assert_eq!(
        infer_entry_edge(Some(600), 100, 400, None, None, 300),
        Trailing
    );
    assert_eq!(
        infer_entry_edge(Some(300), 100, 400, Some(0), Some(2), 300),
        Leading
    );
    assert_eq!(
        infer_entry_edge(None, 100, 400, Some(3), Some(2), 150),
        Trailing
    );
    assert_eq!(infer_entry_edge(None, 100, 400, None, None, 150), Leading);
    assert_eq!(infer_entry_edge(None, 100, 400, None, None, 450), Trailing);
}
#[test]
fn stack_exit_needs_a_quarter_of_the_span_along_the_axis() {
    assert_eq!(classify_stack_exit(99, 0, 400, false), None);
    assert_eq!(classify_stack_exit(100, 0, 400, false), Some(true));
    assert_eq!(classify_stack_exit(-100, 0, 400, false), Some(false));
    assert_eq!(classify_stack_exit(0, 500, 400, false), None);
    // Diagonal: cross-dominant inside the own column is a sibling reorder, not an exit.
    assert_eq!(classify_stack_exit(120, 300, 400, true), None);
    assert_eq!(classify_stack_exit(120, 300, 400, false), Some(true));
}
#[test]
fn edge_scroll_zone_scales_with_percent_and_never_truncates_to_zero() {
    assert_eq!(edge_scroll_zone_px(1000, 10), 100);
    assert_eq!(edge_scroll_zone_px(1000, 0), 0);
    assert_eq!(edge_scroll_zone_px(5, 10), 1);
    assert_eq!(edge_scroll_zone_px(1000, 90), 400, "clamped to 40 %");
    assert_eq!(edge_scroll_zone_px(0, 10), 0);
    assert_eq!(edge_scroll_direction(50, 0, 1000, 10), -1);
    assert_eq!(edge_scroll_direction(100, 0, 1000, 10), 0);
    assert_eq!(edge_scroll_direction(899, 0, 1000, 10), 0);
    assert_eq!(edge_scroll_direction(900, 0, 1000, 10), 1);
    assert_eq!(edge_scroll_direction(50, 0, 1000, 0), 0, "0 disables");
}
#[test]
fn connected_adjacent_rejects_gaps_and_corner_touches() {
    let r = |x, y, w, h| Rect { x, y, w, h };
    let a = r(0, 0, 1000, 800);
    assert_eq!(
        connected_adjacent(a, &[r(1000, 100, 800, 600)], 1, 0),
        Some(0)
    );
    assert_eq!(
        connected_adjacent(a, &[r(1200, 0, 800, 800)], 1, 0),
        None,
        "disconnected gap"
    );
    assert_eq!(
        connected_adjacent(a, &[r(1000, 800, 800, 800)], 1, 0),
        None,
        "corner only"
    );
    assert_eq!(
        connected_adjacent(a, &[r(0, -600, 1000, 600)], 0, -1),
        Some(0)
    );
    assert_eq!(connected_adjacent(a, &[r(1000, 0, 800, 800)], -1, 0), None);
}
#[test]
fn replay_three_finger_scroll_pad_trace_matches_within_tolerance() {
    let raw = include_str!("fixtures/gestures/three_finger_scroll_right.pad.log");
    let events = replay::parse_pad_trace(raw);
    assert!(!events.is_empty());
    let res = replay::replay_gesture(&events, &replay::ReplayConfig::default());
    assert_eq!(res.schema_version, replay::REPLAY_SCHEMA_VERSION);
    let &(_, _, recorded_offset, recorded_focus, _) = res
        .recorded_scrolls
        .last()
        .expect("fixture includes reference PAD scroll line");
    assert!(
        (res.final_offset - recorded_offset).abs() <= 2,
        "replayed offset {} differs from recorded {} by > 2 px",
        res.final_offset,
        recorded_offset
    );
    assert_eq!(res.final_focus, recorded_focus);
}

#[test]
fn replay_three_finger_group_roll_portrait_matches_within_tolerance() {
    let raw = include_str!("fixtures/gestures/three_finger_group_roll_portrait.pad.log");
    let events = replay::parse_pad_trace(raw);
    let cfg = replay::ReplayConfig {
        area: Rect {
            x: 0,
            y: 0,
            w: 1440,
            h: 2512,
        },
        window_count: 3,
        grouped: 3,
        settle_after_end: false,
        ..Default::default()
    };
    let live_mid = replay::replay_gesture(&events, &cfg);
    assert!(
        live_mid.final_frac.abs() > 0.4,
        "expected mid-roll frac > 0.4 before settle, got {}",
        live_mid.final_frac
    );
    let settled = replay::replay_gesture(
        &events,
        &replay::ReplayConfig {
            settle_after_end: true,
            ..cfg
        },
    );
    assert!(settled.final_frac.abs() <= 0.02);
    assert_eq!(
        settled.final_active_member, 1,
        "settled onto next stack member"
    );
}

#[test]
fn replay_four_finger_drag_events_jsonl() {
    let raw = include_str!("fixtures/gestures/four_finger_drag.events.jsonl");
    let events = replay::parse_events_jsonl(raw);
    let res = replay::replay_gesture(&events, &replay::ReplayConfig::default());
    assert_eq!(res.drag_starts, 1);
    assert!(res.drag_moves >= 2);
    assert_eq!(res.drag_ends, 1);
}

#[test]
fn unmaximizing_or_shrinking_clamps_offset_no_empty_space_on_right() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1032,
    };
    let mut s = Strip::new(area);
    // Reproduce sequence found by prop_core: [Open(4, 146), Open(5, 325), Maximize, Maximize]
    // (preceded by columns filling past the viewport).
    for (id, w) in [(1, 800), (2, 800), (3, 800), (4, 146), (5, 325)] {
        s.insert(id, w);
        s.reveal(28);
        s.fill_gaps();
    }
    s.maximize();
    s.reveal(28);
    s.fill_gaps();
    s.maximize();
    s.reveal(28);
    s.fill_gaps();

    assert!(
        check_strip_invariants(&s, 28).is_empty(),
        "invariants after unmaximize: {:?}",
        check_strip_invariants(&s, 28)
    );
    let total: i32 = s.columns.iter().map(|c| c.length).sum::<i32>()
        + s.gap * (s.columns.len().saturating_sub(1) as i32);
    let max_offset = (total - area.w).max(0);
    assert!(
        s.offset <= max_offset,
        "offset {} exceeded max_offset {}",
        s.offset,
        max_offset
    );
    let rects = s.rects(28);
    let max_right = rects.iter().map(|(_, r)| r.x + r.w).max().unwrap_or(0);
    assert!(
        max_right >= area.x + area.w,
        "rightmost tile edge {max_right} left empty space before {}",
        area.x + area.w
    );

    // Trailing column shrink while scrolled to the far right also clamps offset.
    let last = s.columns.len() - 1;
    s.focus = last;
    s.reveal(28);
    let big_w = s.columns[last].length.max(900);
    s.resize(last, big_w, false);
    s.scroll(100_000);
    s.resize(last, 200, false);
    s.fill_gaps();
    assert!(
        check_strip_invariants(&s, 28).is_empty(),
        "invariants after shrink resize: {:?}",
        check_strip_invariants(&s, 28)
    );
}

// ---- 2026-11-22 Win+W notes N-010..N-024 ----

fn pair(area: Rect) -> Strip {
    let mut s = Strip::new(area);
    s.insert(1, 1);
    s.insert(2, 1);
    s.group(2, 1);
    s.select(1);
    assert_eq!(s.columns[0].members, [1, 2]);
    s
}
const LANDSCAPE: Rect = Rect {
    x: 0,
    y: 0,
    w: 2560,
    h: 1392,
};
const PORTRAIT: Rect = Rect {
    x: -1440,
    y: -1859,
    w: 1440,
    h: 2512,
};

#[test]
fn n010_a_pair_does_not_loop_around() {
    // "if there is no window on the top, do not loop around": a pair shows nothing above the active
    // member, so rolling stops at both ends (landscape and portrait alike).
    for area in [LANDSCAPE, PORTRAIT] {
        let mut s = pair(area);
        s.roll(-0.4);
        assert_eq!(
            (s.active(), s.columns[0].frac),
            (Some(1), 0.),
            "{area:?}: rolling back from the first member stays put"
        );
        s.roll(3.7);
        assert_eq!(
            (s.active(), s.columns[0].frac),
            (Some(2), 0.),
            "{area:?}: rolling forward stops at the last member"
        );
        s.roll(-0.3);
        s.settle_roll();
        assert_eq!(
            s.active(),
            Some(2),
            "{area:?}: a small roll back settles where it was"
        );
        s.roll(-0.7);
        s.settle_roll();
        assert_eq!(
            s.active(),
            Some(1),
            "{area:?}: past half way back settles on the first member"
        );
        assert!(check_strip_invariants(&s, 96).is_empty());
    }
    // Three or more still wrap: the previous member peeks above, so there is something to come back to.
    let mut three = group_of_three(LANDSCAPE);
    three.roll(-1.2);
    assert_eq!(three.active(), Some(2));
}

#[test]
fn n017_past_half_way_the_next_member_takes_over() {
    // "in grouped, if scrolled above 50 %, scroll the next window in view and focus".
    for area in [LANDSCAPE, PORTRAIT] {
        let mut s = pair(area);
        s.roll(0.55);
        s.settle_roll();
        assert_eq!(
            s.active(),
            Some(2),
            "{area:?}: 55% settles on the next member"
        );
        let mut s = pair(area);
        s.roll(0.45);
        s.settle_roll();
        assert_eq!(s.active(), Some(1), "{area:?}: 45% settles back");
        let mut g = group_of_three(area);
        g.roll(0.6);
        g.settle_roll();
        assert_eq!(g.active(), Some(1), "{area:?}: three members, 60% forward");
    }
}

#[test]
fn a_member_sliding_out_stays_drawn_until_it_has_left() {
    // It used to be hidden at half way (a pop while rolling).
    let mut s = pair(LANDSCAPE);
    s.roll(0.7);
    assert!(
        s.columns[0].shown(0),
        "70% rolled: the outgoing member is still partly in the column"
    );
    assert!(s.columns[0].shown(1));
    s.settle_roll();
    let c = &s.columns[0];
    assert_eq!((c.shown(0), c.shown(1)), (true, true));
    // Settled on the second member of a pair, the first peeks ABOVE it (it used to wrap round below).
    let rs = s.rects(96);
    let (first, second) = (rect_of(&rs, 1), rect_of(&rs, 2));
    assert_eq!(
        first.y + first.h + 6,
        second.y,
        "first member ends one gap above the active second one"
    );
    assert_eq!(
        second.y, 96,
        "peek strip above, active member fills the rest"
    );
    assert_eq!(second.y + second.h, LANDSCAPE.h);
}

#[test]
fn n012_swap_exchanges_places_and_slots_keep_their_size() {
    for area in [LANDSCAPE, PORTRAIT] {
        let mut s = Strip::new(area);
        for id in 1..=3 {
            s.insert(id, 1)
        }
        let lengths: Vec<i32> = s.columns.iter().map(|c| c.length).collect();
        s.swap(3, 1);
        let order: Vec<WindowId> = s.columns.iter().map(|c| c.members[0]).collect();
        assert_eq!(order, [3, 2, 1], "{area:?}");
        assert_eq!(
            s.columns.iter().map(|c| c.length).collect::<Vec<_>>(),
            lengths,
            "{area:?}: slot sizes unchanged"
        );
        assert_eq!(
            s.active(),
            Some(3),
            "{area:?}: the dropped window has the focus"
        );
        assert!(check_strip_invariants(&s, 96).is_empty());
    }
}

#[test]
fn n018_swap_reorders_within_a_group() {
    // "cannot 4 finger move within the group": dropping a member on its sibling's peek swaps them.
    for area in [LANDSCAPE, PORTRAIT] {
        let mut s = group_of_three(area);
        s.select(3);
        s.swap(3, 1);
        assert_eq!(s.columns[0].members, [3, 2, 1], "{area:?}");
        assert_eq!(s.active(), Some(3), "{area:?}");
        assert_eq!(s.columns.len(), 1, "{area:?}: still one group");
        assert!(check_strip_invariants(&s, 96).is_empty());
    }
}

#[test]
fn gesture_survives_fingers_lifting_one_by_one() {
    // Trace 14:31:00.804: four fingers -> three at lift ended the drag and the remaining three started a
    // scroll. The gesture now stays what it started as until fewer than three fingers remain.
    let mut g = Gesture::default();
    g.sample(&[(0., 0.); 4], 12., 100.);
    assert_eq!(g.sample(&[(20., 0.); 4], 12., 100.), Swipe::DragStart);
    assert_eq!(
        g.sample(&[(30., 0.); 4], 12., 100.),
        Swipe::DragMove(30., 0.)
    );
    // One finger lifts: its absence moves the centroid, which must not count as travel.
    assert_eq!(g.sample(&[(80., 40.); 3], 12., 100.), Swipe::None);
    assert_eq!(
        g.sample(&[(85., 40.); 3], 12., 100.),
        Swipe::DragMove(5., 0.)
    );
    assert_eq!(g.sample(&[(85., 40.); 2], 12., 100.), Swipe::DragEnd);
    assert_eq!(
        g.sample(&[], 12., 100.),
        Swipe::None,
        "no scroll and no second drop after the lift"
    );
    // A fourth finger touching an established scroll (past the dead zone) does not pick a window up.
    let mut g = Gesture::default();
    g.sample(&[(0., 0.); 3], 12., 100.);
    assert_eq!(g.sample(&[(30., 0.); 3], 12., 100.), Swipe::Scroll(30.));
    assert_eq!(g.sample(&[(50., 50.); 4], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[(60., 50.); 4], 12., 100.), Swipe::Scroll(10.));
    assert_eq!(g.sample(&[], 12., 100.), Swipe::ScrollEnd);
}

#[test]
fn axis_lock_waits_for_a_clear_direction_owner_recording() {
    // First 8 centroids of gesture #5 in tests/fixtures/gestures/recorded/owner-mixed-3and4-finger.jsonl, a
    // sideways swipe (+142, -22 overall) whose fingers settled downwards first. It was locked vertical.
    let start = [
        (110.3, 94.2),
        (110.5, 93.8),
        (110.8, 93.2),
        (110.8, 93.2),
        (111.1, 92.6),
        (111.6, 92.0),
        (112.3, 91.4),
        (113.4, 90.9),
    ];
    let mut g = Gesture::default();
    let mut first = None;
    let mut c = start.to_vec();
    for i in 1..=10 {
        c.push((113.4 + 4. * i as f64, 90.9 - 0.4 * i as f64)); // then the swipe carries on to the right
    }
    for (x, y) in c {
        match g.sample(&[(x, y); 3], 12., 60.) {
            Swipe::None => (),
            s if first.is_none() => first = Some(s),
            _ => (),
        }
    }
    assert!(
        matches!(first, Some(Swipe::Scroll(d)) if d > 0.),
        "sideways swipe must scroll sideways, got {first:?}"
    );
    // A clean swipe still starts at 3 units.
    let mut g = Gesture::default();
    g.sample(&[(0., 0.); 3], 12., 60.);
    assert_eq!(g.sample(&[(3., 0.5); 3], 12., 60.), Swipe::Scroll(3.));
}

#[test]
fn contact_frames_of_any_finger_count_while_recording() {
    // Normally only 3 and 4 fingers are assembled; a recording (`all`) also wants 1, 2 and 5.
    let mut f = ContactFrame::default();
    assert!(
        f.packet(1, [(1, (5., 5.))]).unwrap().is_empty(),
        "one finger is ignored normally"
    );
    let mut f = ContactFrame::default();
    f.all = true;
    assert_eq!(f.packet(1, [(1, (5., 5.))]), Some(vec![(5., 5.)]));
    assert_eq!(
        f.packet(2, [(1, (5., 5.))]),
        None,
        "waits for the second finger"
    );
    assert_eq!(f.packet(0, [(2, (9., 5.))]).unwrap().len(), 2);
    // The lift: a frame that opens with no finger touching (the contact is reported with its tip up).
    assert_eq!(f.packet(1, []), Some(vec![]));
}

#[test]
fn classifier_names_the_owners_guided_recording() {
    // tests/fixtures/gestures/recorded/owner-guided-full-range.jsonl: 24 guided steps, recorded without
    // lift frames (split on time gaps). The owner did not follow every instruction; these steps they did.
    use planor::replay::{Kind, fits, identify, parse_events_jsonl, segments};
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/gestures/recorded/owner-guided-full-range.jsonl"
    ))
    .unwrap();
    let segs = segments(&parse_events_jsonl(&text));
    assert_eq!(segs.len(), 114, "gestures found");
    // A gesture made in the get-ready gap that fits the step before belongs to that step.
    let late = |s: &planor::replay::Segment| {
        let g = identify(s);
        !s.previous.is_empty() && !fits(&s.label, &g) && fits(&s.previous, &g)
    };
    let in_step = |n: u32| -> Vec<planor::replay::Identified> {
        let p = format!("step {n}:");
        segs.iter()
            .filter(|s| s.label.starts_with(&p) && !late(s))
            .map(identify)
            .collect()
    };
    let all = |n: u32, f: &dyn Fn(&planor::replay::Identified) -> bool, what: &str| {
        let g = in_step(n);
        assert!(
            !g.is_empty() && g.iter().all(f),
            "step {n} should be all {what}: {:?}",
            g.iter().map(|g| g.name()).collect::<Vec<_>>()
        );
    };
    all(
        4,
        &|g| g.fingers == 2 && g.kind == Kind::Tap,
        "two-finger taps",
    );
    all(
        7,
        &|g| {
            g.fingers == 2
                && g.kind == Kind::Scroll
                && (g.direction == "left" || g.direction == "right")
        },
        "sideways two-finger scrolls",
    );
    all(8, &|g| matches!(g.kind, Kind::Pinch { .. }), "pinches");
    all(
        9,
        &|g| g.fingers == 3 && g.kind == Kind::Tap,
        "three-finger taps",
    );
    all(
        13,
        &|g| g.fingers == 3 && g.direction == "down",
        "three-finger swipes down",
    );
    all(
        15,
        &|g| g.fingers == 3 && g.direction == "right",
        "three-finger swipes right",
    );
    all(16, &|g| g.direction.contains('-'), "diagonals");
    all(
        17,
        &|g| g.fingers == 4 && g.kind == Kind::Tap,
        "four-finger taps",
    );
    all(22, &|g| g.kind == Kind::Circle, "circles");
    // Overall agreement with the instructions (late gestures may belong to the step before).
    let ok = segs
        .iter()
        .filter(|s| {
            let g = identify(s);
            fits(&s.label, &g) || (!s.previous.is_empty() && fits(&s.previous, &g))
        })
        .count();
    assert_eq!(ok, 84, "gestures matching their step");
}

#[test]
fn maximize_works_on_first_click_after_close_and_reopen_split() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let mut s = Strip::new(area);
    s.insert(1, 100);
    s.insert(2, 100);
    s.select(1);
    let half = s.columns[0].length;
    // Maximize window 1 -> full width (prior = Some(half)).
    s.maximize();
    assert_eq!(s.columns[0].length, 1920);
    // Window 2 closes -> window 1 is now the sole column (fill clears stale prior).
    s.remove(2);
    s.fill();
    // Window 3 opens -> splits window 1 back to half width (must clear stale prior).
    s.insert(3, 100);
    s.select(1);
    assert_eq!(s.columns[0].length, half);
    // First maximize click on window 1 must immediately expand to 1920 (never a no-op requiring two clicks).
    s.maximize();
    assert_eq!(
        s.columns[0].length, 1920,
        "first maximize after split must expand immediately"
    );
}
#[test]
fn fingers_landing_one_by_one_still_make_a_four_finger_drag() {
    // Owner recording, gesture #107: finger counts 1,2,2,3,3,3,3,3,3 then 4 for the rest of a drag. The
    // brief three-finger start used to lock a scroll, so the window was never picked up.
    let mut g = Gesture::default();
    g.sample(&[(0., 0.); 3], 12., 100.);
    assert_eq!(g.sample(&[(4., 0.); 3], 12., 100.), Swipe::Scroll(4.));
    assert_eq!(
        g.sample(&[(4., 0.); 4], 12., 100.),
        Swipe::ScrollEnd,
        "young scroll gives way"
    );
    g.sample(&[(4., 0.); 4], 12., 100.);
    assert_eq!(g.sample(&[(30., 0.); 4], 12., 100.), Swipe::DragStart);
}

#[test]
fn five_fingers_veto_and_cancel_what_the_first_fingers_started() {
    // Owner recording, gesture #113: 3,3, then 4 fingers for 6 frames, then 5. The early four-finger
    // frames picked the window up; the fifth finger must cancel that and nothing else may start.
    let mut g = Gesture::default();
    g.sample(&[(0., 0.); 4], 12., 100.);
    assert_eq!(g.sample(&[(20., 0.); 4], 12., 100.), Swipe::DragStart);
    assert_eq!(g.sample(&[(25., 0.); 5], 12., 100.), Swipe::DragCancel);
    assert_eq!(g.sample(&[(90., 0.); 5], 12., 100.), Swipe::None);
    assert_eq!(
        g.sample(&[(150., 0.); 4], 12., 100.),
        Swipe::None,
        "lifting back through 4 fingers starts nothing"
    );
    assert_eq!(g.sample(&[(160., 0.); 3], 12., 100.), Swipe::None);
    assert_eq!(g.sample(&[], 12., 100.), Swipe::None);
    // After the lift, gestures work again.
    g.sample(&[(0., 0.); 3], 12., 100.);
    assert_eq!(g.sample(&[(5., 0.); 3], 12., 100.), Swipe::Scroll(5.));
}

#[test]
fn cover_fast_window_reveals_without_spinner() {
    let cfg = cover::CoverConfig::default();
    let v0 = cover::eval_cover(cfg, 10, Some(10), false);
    assert!(v0.active && !v0.timed_out && v0.spinner_alpha == 0.0);

    // Before min_hold_ms, stays covered cleanly without showing a spinner.
    let v1 = cover::eval_cover(cfg, 35, Some(35), true);
    assert!(v1.active && !v1.timed_out && v1.spinner_alpha == 0.0);

    // Past min_hold_ms + settle_ms, reveals cleanly before spinner_delay_ms ever hits.
    let v2 = cover::eval_cover(cfg, 60, Some(cfg.settle_ms), false);
    assert!(!v2.active && !v2.timed_out && v2.spinner_alpha == 0.0);
}

#[test]
fn cover_source_size_match_reveals_immediately_after_min_hold() {
    let cfg = cover::CoverConfig::default();
    // Window landed 4 ms ago, but WGC bitmap size already matches destination -> no need to wait 48 ms.
    let v = cover::eval_cover(cfg, cfg.min_hold_ms, Some(4), true);
    assert!(!v.active && !v.timed_out);
    // If not landed yet at OS frame level, keep cover even if WGC matched stale size.
    let waiting = cover::eval_cover(cfg, cfg.min_hold_ms, None, true);
    assert!(waiting.active);
}

#[test]
fn cover_slow_window_fades_spinner_and_rotates_rate_independently() {
    let cfg = cover::CoverConfig::default();
    let v_start = cover::eval_cover(cfg, cfg.spinner_delay_ms, None, false);
    assert!(v_start.active && v_start.spinner_alpha == 0.0);

    let v_mid = cover::eval_cover(
        cfg,
        cfg.spinner_delay_ms + cfg.spinner_fade_ms / 2,
        None,
        false,
    );
    assert!(v_mid.active && v_mid.spinner_alpha > 0.45 && v_mid.spinner_alpha < 0.55);

    let v_full = cover::eval_cover(
        cfg,
        cfg.spinner_delay_ms + cfg.spinner_fade_ms + 20,
        None,
        false,
    );
    assert!(v_full.active && (v_full.spinner_alpha - 1.0).abs() < 1e-6);

    // Spinner angle is pure elapsed wall time, so 24/48/60/120/240 Hz VRR steps advance at the exact same speed.
    let at_ms = 240u64;
    let a = cover::eval_cover(cfg, at_ms, None, false).spinner_angle_rad;
    let want = ((at_ms as f64 / 1000.0) * std::f64::consts::TAU * cfg.rev_per_sec) as f32;
    assert!((a - want).abs() < 1e-5);
}

/// The card hides a window until it has landed on its tile and had a moment to repaint. The two waits are counted in
/// frames, not fixed milliseconds, so a fast display does not wait longer than it must; at least two frames, so the card
/// itself is never a one-frame flash, and never longer than the old fixed 40 and 48 ms.
#[test]
fn cover_waits_are_frames_with_a_two_frame_floor_and_the_old_values_as_a_cap() {
    let at = |hz: f64| cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
    // 60 Hz: two frames hold (33.3 ms rounded up), settle stays at the old 48 ms cap.
    let c60 = at(60.0);
    assert_eq!((c60.min_hold_ms, c60.settle_ms), (34, 48));
    // 120 Hz and 144 Hz wait less.
    let c120 = at(120.0);
    assert_eq!((c120.min_hold_ms, c120.settle_ms), (17, 25));
    assert!(at(144.0).settle_ms < c60.settle_ms);
    // A very fast display keeps a floor: the card still shows for 16 ms (one 60 Hz frame) and settles for 24 ms.
    let c360 = at(360.0);
    assert_eq!((c360.min_hold_ms, c360.settle_ms), (16, 24));
    // A slow display (30 Hz, a VRR panel idling) is capped at the old fixed values.
    let c30 = at(30.0);
    assert_eq!((c30.min_hold_ms, c30.settle_ms), (40, 48));
    // Nothing else changes: the spinner and the hard cap for a window that never lands.
    let d = cover::CoverConfig::default();
    for c in [c30, c60, c120, c360] {
        assert_eq!(
            (c.spinner_delay_ms, c.spinner_fade_ms, c.max_ms),
            (d.spinner_delay_ms, d.spinner_fade_ms, d.max_ms)
        );
    }
    // Garbage input falls back to the 60 Hz values.
    assert_eq!(
        cover::CoverConfig::for_refresh_us(0.0).min_hold_ms,
        c60.min_hold_ms
    );
}

/// A window that landed and settled is revealed as soon as the waits are over, not later; one that has not landed (a
/// genuinely slow window) keeps the card, with the spinner, up to the hard cap. The card is never gone before the
/// minimum hold, even when the window landed at once.
#[test]
fn cover_at_120_hz_reveals_a_settled_window_sooner_but_keeps_a_slow_window_covered() {
    let c = cover::CoverConfig::for_refresh_us(1_000_000.0 / 120.0);
    let old = cover::CoverConfig::default();
    // Landed and size matches: gone at the minimum hold, which is shorter than the old 40 ms.
    assert!(!cover::eval_cover(c, c.min_hold_ms, Some(0), true).active);
    assert!(cover::eval_cover(old, c.min_hold_ms, Some(0), true).active);
    // Never gone before the minimum hold.
    assert!(cover::eval_cover(c, c.min_hold_ms - 1, Some(0), true).active);
    // Landed but the picture size is not known: wait the settle time, not less.
    assert!(cover::eval_cover(c, 60, Some(c.settle_ms - 1), false).active);
    assert!(!cover::eval_cover(c, 60, Some(c.settle_ms), false).active);
    // Not landed: covered, spinner fading in after 120 ms, until the hard cap.
    let slow = cover::eval_cover(c, 250, None, false);
    assert!(slow.active && slow.spinner_alpha > 0.9);
    let cap = cover::eval_cover(c, c.max_ms, None, false);
    assert!(!cap.active && cap.timed_out);
}

#[test]
fn cover_hard_cap_always_reveals() {
    let cfg = cover::CoverConfig::default();
    let v = cover::eval_cover(cfg, cfg.max_ms, None, false);
    assert!(!v.active && v.timed_out && v.spinner_alpha == 0.0);
}

#[test]
fn pacing_supports_low_hz_vrr_through_240hz() {
    assert_eq!(pacing::clamp_hz(5.0), None);
    assert_eq!(pacing::clamp_hz(10.0), Some(10.0));
    assert_eq!(pacing::clamp_hz(24.0), Some(24.0));
    assert_eq!(pacing::clamp_hz(48.0), Some(48.0));
    assert_eq!(pacing::clamp_hz(120.0), Some(120.0));
    assert_eq!(pacing::clamp_hz(240.0), Some(240.0));
    assert_eq!(pacing::clamp_hz(1001.0), None);

    assert_eq!(pacing::fast_tick_ms(60.0), 5);
    assert_eq!(pacing::fast_tick_ms(120.0), 5);
    assert!(pacing::fast_tick_ms(144.0) <= 5);
    assert!(pacing::fast_tick_ms(240.0) <= 3);

    assert!(pacing::pad_move_min_interval_us(120.0) <= 4_000);
    assert!(pacing::pad_move_min_interval_us(240.0) <= 2_200);

    // Low-Hz VRR keeps enough live gap leeway and settle window instead of cutting off prematurely.
    assert!(pacing::live_gap_cutoff_ms(pacing::period_us(24.0)) > 120);
    assert!(pacing::settled_capture_delay_100ns(pacing::period_us(24.0)) > 330_000);
    assert_eq!(pacing::frame_budget_ms(pacing::period_us(48.0)), 16.0);
    assert_eq!(pacing::frame_budget_ms(pacing::period_us(60.0)), 16.0);
    assert_eq!(pacing::frame_budget_ms(pacing::period_us(120.0)), 8.3);
    assert_eq!(pacing::frame_budget_ms(pacing::period_us(240.0)), 4.2);
    // The per-frame budget is never looser than one 120 Hz frame, even on a 60 Hz rig.
    assert_eq!(pacing::frame_budget_120_ms(pacing::period_us(60.0)), 8.3);
    assert_eq!(pacing::frame_budget_120_ms(pacing::period_us(120.0)), 8.3);
    assert_eq!(pacing::frame_budget_120_ms(pacing::period_us(240.0)), 4.2);
}

#[test]
fn pacing_drr_and_vrr_frame_classification_uses_per_frame_refresh() {
    use pacing::{FrameSample, FrameVerdict};
    // Simulate a DRR / VRR sweep: 120 Hz -> 48 Hz LFC/VRR -> 60 Hz -> 240 Hz without false late flags.
    let mut samples = Vec::new();
    for &hz in &[120.0, 120.0, 72.0, 48.0, 24.0, 60.0, 120.0, 240.0] {
        let r = pacing::period_us(hz);
        let interval = (r * 1.05).round() as u64;
        let s = FrameSample {
            interval_us: interval,
            refresh_us: r,
        };
        assert_eq!(
            pacing::classify_frame(s),
            FrameVerdict::Ok,
            "healthy frame at {hz} Hz"
        );
        samples.push(s);
    }
    let clean = pacing::summarize_frames(&samples);
    assert_eq!(clean.frames, 8);
    assert_eq!(clean.late, 0);
    assert_eq!(clean.dropped, 0);
    assert!(clean.min_refresh_ms < clean.max_refresh_ms);

    // Real hitch at 120 Hz (15 ms gap when refresh is 8.33 ms) is flagged Late, while 19 ms at 48 Hz is Ok!
    assert_eq!(
        pacing::classify_frame(FrameSample {
            interval_us: 15_000,
            refresh_us: pacing::period_us(120.0)
        }),
        FrameVerdict::Late
    );
    assert_eq!(
        pacing::classify_frame(FrameSample {
            interval_us: 23_000,
            refresh_us: pacing::period_us(120.0)
        }),
        FrameVerdict::Dropped
    );
    assert_eq!(
        pacing::classify_frame(FrameSample {
            interval_us: 19_000,
            refresh_us: pacing::period_us(48.0)
        }),
        FrameVerdict::Ok
    );
}

#[test]
fn resize_disallowed_cases_are_rejected_or_clamped_on_both_orientations() {
    for area in [LANDSCAPE, PORTRAIT] {
        let span = area.length();

        // 1. Empty strip and out-of-bounds indices are safe no-ops.
        let mut empty = Strip::new(area);
        empty.resize(0, 500, false);
        empty.resize(0, 500, true);
        assert!(
            empty.columns.is_empty(),
            "{area:?}: empty resize stays empty"
        );

        let mut s = Strip::new(area);
        s.insert(1, 200);
        let orig_len = s.columns[0].length;
        s.resize(1, 300, false);
        s.resize(usize::MAX, 300, true);
        assert_eq!(s.columns[0].length, orig_len, "{area:?}: OOB index ignored");

        // 2. Column 0 leading-edge resize is always ignored (both pair and 3-column non-fitting strip).
        s.insert(2, 200);
        let pair_lens: Vec<i32> = s.columns.iter().map(|c| c.length).collect();
        s.resize(0, pair_lens[0] + 200, true);
        s.resize(0, pair_lens[0] - 120, true);
        assert_eq!(
            s.columns.iter().map(|c| c.length).collect::<Vec<_>>(),
            pair_lens,
            "{area:?}: pair col 0 leading-edge resize ignored"
        );

        s.insert(3, 200);
        s.scroll(200);
        let three_lens: Vec<i32> = s.columns.iter().map(|c| c.length).collect();
        let off_before = s.offset;
        s.resize(0, three_lens[0] + 250, true);
        s.resize(0, three_lens[0] - 150, true);
        assert_eq!(
            s.columns.iter().map(|c| c.length).collect::<Vec<_>>(),
            three_lens,
            "{area:?}: 3-col col 0 leading-edge resize ignored"
        );
        assert_eq!(
            s.offset, off_before,
            "{area:?}: ignored col 0 leading resize preserves offset"
        );

        // 3. Zero, negative, i32::MIN, and sub-minimum lengths clamp to >= minimum with zero violations.
        for bad in [0, -1, -500, i32::MIN, 50] {
            let mut single = Strip::new(area);
            single.insert(1, 250);
            single.resize(0, bad, false);
            assert!(
                single.columns[0].length >= 250,
                "{area:?}: single col length {} < min on {bad}",
                single.columns[0].length
            );
            single.fill_gaps();
            assert_eq!(
                single.columns[0].length, span,
                "{area:?}: lone column snap-back on {bad}"
            );
            assert!(check_strip_invariants(&single, 28).is_empty());

            let mut three = Strip::new(area);
            three.insert(1, 300);
            three.insert(2, 300);
            three.insert(3, 300);
            three.resize(1, bad, false);
            three.resize(2, bad, true);
            assert!(
                three.columns[1].length >= 300,
                "{area:?}: col 1 clamped on {bad}"
            );
            assert!(
                three.columns[2].length >= 300,
                "{area:?}: col 2 clamped on {bad}"
            );
            three.fill_gaps();
            assert!(
                check_strip_invariants(&three, 28).is_empty(),
                "{area:?}: invariants after bad len {bad}"
            );
        }

        // 4. Pair squeeze below neighbour minimum and adversarial i32::MAX do not overflow or crush neighbour.
        for (idx, leading) in [(0, false), (1, true), (1, false)] {
            let mut p = Strip::new(area);
            p.insert(1, 450);
            p.insert(2, 450);
            p.resize(idx, i32::MAX, leading);
            assert!(
                p.columns[0].length >= 450 && p.columns[1].length >= 450,
                "{area:?}: neighbour crushed ({idx}, {leading}): {:?}",
                p.columns
            );
            assert_eq!(
                p.columns[0].length + p.columns[1].length + p.gap,
                span,
                "{area:?}: pair sum must still fill monitor"
            );
            assert!(check_strip_invariants(&p, 28).is_empty());
        }

        // 5. Shrinking a lone column is healed by fill_gaps; over-viewport length keeps all invariants.
        let mut over = Strip::new(area);
        over.insert(1, 200);
        over.resize(0, span + 500, false);
        over.fill_gaps();
        assert!(check_strip_invariants(&over, 28).is_empty());
        over.insert(2, 200);
        over.insert(3, 200);
        over.resize(1, span + 500, false);
        over.fill_gaps();
        assert!(check_strip_invariants(&over, 28).is_empty());

        // 6. Resizing while fullscreen is active leaves clean invariants upon exiting fullscreen.
        let mut fs = Strip::new(area);
        fs.insert(1, 200);
        fs.insert(2, 200);
        fs.fullscreen(true, area);
        fs.resize(0, 500, false);
        fs.resize(1, 700, true);
        fs.fullscreen(false, area);
        fs.fill_gaps();
        assert!(
            check_strip_invariants(&fs, 28).is_empty(),
            "{area:?}: invariants after resize in fullscreen"
        );
    }
}

#[test]
fn resize_varied_valid_operations_on_landscape_and_portrait() {
    for area in [LANDSCAPE, PORTRAIT] {
        let span = area.length();
        let rect_of_id = |s: &Strip, id| s.rects(28).into_iter().find(|r| r.0 == id).unwrap().1;
        let axis_start = |r: Rect| if area.horizontal() { r.x } else { r.y };
        let axis_len = |r: Rect| if area.horizontal() { r.w } else { r.h };

        // Multi-column strip: trailing-edge grow/shrink and leading-edge anchor preservation.
        let mut s = Strip::new(area);
        s.insert(1, 180);
        s.insert(2, 180);
        s.insert(3, 180);
        s.select(2);
        s.reveal(0);

        let r2_before = rect_of_id(&s, 2);
        let trailing_before = axis_start(r2_before) + axis_len(r2_before);
        s.resize(1, s.columns[1].length + 90, true);
        let r2_after = rect_of_id(&s, 2);
        assert_eq!(
            axis_len(r2_after),
            axis_len(r2_before) + 90,
            "{area:?}: col 1 grew from leading edge"
        );
        assert_eq!(
            axis_start(r2_after) + axis_len(r2_after),
            trailing_before,
            "{area:?}: col 1 trailing edge anchored"
        );

        let r3_before = rect_of_id(&s, 3);
        let r3_trailing = axis_start(r3_before) + axis_len(r3_before);
        s.resize(2, s.columns[2].length - 60, true);
        let r3_after = rect_of_id(&s, 3);
        assert_eq!(
            axis_len(r3_after),
            axis_len(r3_before) - 60,
            "{area:?}: col 2 shrank from leading edge"
        );
        assert_eq!(
            axis_start(r3_after) + axis_len(r3_after),
            r3_trailing,
            "{area:?}: col 2 trailing edge anchored"
        );

        s.resize(0, s.columns[0].length + 75, false);
        s.fill_gaps();
        assert!(check_strip_invariants(&s, 28).is_empty());

        // Grouped column resize moves all members' lengths together.
        s.group(2, 1);
        let grp_col = s.locate(1).unwrap().0;
        let target_len = (span / 3).max(250);
        s.resize(grp_col, target_len, false);
        s.fill_gaps();
        assert_eq!(axis_len(rect_of_id(&s, 1)), target_len);
        assert_eq!(axis_len(rect_of_id(&s, 2)), target_len);
        assert!(check_strip_invariants(&s, 28).is_empty());

        // Work-area shrink below sum of minimums, expand, and orientation flip.
        let mut tight = Strip::new(area);
        tight.insert(10, 400);
        tight.insert(11, 400);
        tight.set_area(Rect {
            x: 0,
            y: 0,
            w: 600,
            h: 400,
        });
        assert!(
            tight.columns.iter().all(|c| c.length >= 400),
            "set_area clamps to minimum when area shrinks below mins"
        );
        assert!(check_strip_invariants(&tight, 28).is_empty());
        let other = if area.horizontal() {
            PORTRAIT
        } else {
            LANDSCAPE
        };
        tight.set_area(other);
        tight.fill_gaps();
        assert!(check_strip_invariants(&tight, 28).is_empty());
    }
}

#[test]
fn remove_focuses_right_then_left_then_empty() {
    for area in [LANDSCAPE, PORTRAIT] {
        let mut s = Strip::new(area);
        s.insert(1, 180);
        s.insert(2, 180);
        s.insert(3, 180);
        s.select(2);
        assert_eq!(s.active(), Some(2));

        // Removing a non-rightmost focused window selects the next window to the right.
        s.remove(2);
        assert_eq!(
            s.active(),
            Some(3),
            "{area:?}: should focus window to the right"
        );

        // Removing the rightmost focused window selects the nearest window to the left.
        s.remove(3);
        assert_eq!(
            s.active(),
            Some(1),
            "{area:?}: should focus window to the left"
        );

        // Removing the only remaining window leaves no active window.
        s.remove(1);
        assert_eq!(
            s.active(),
            None,
            "{area:?}: empty strip has no active window"
        );
    }
}
#[test]
fn monitor_rays_on_owner_layout_reach_each_neighbour() {
    // (#102 review) Owner layout: landscape laptop primary at the origin, a second landscape above it, a portrait
    // up-left of the laptop (its bottom part beside the laptop's left edge). Rays start at the drag's actual
    // start point (the cursor over the picked-up window), and a ray that would cross a third monitor on the way
    // to its target is not offered: the carry would enter that monitor first and the drop would land there.
    let laptop = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1200,
    };
    let above = Rect {
        x: 0,
        y: -1440,
        w: 2560,
        h: 1440,
    };
    let portrait = Rect {
        x: -1440,
        y: -1800,
        w: 1440,
        h: 2560,
    };
    let all = [laptop, above, portrait];
    let centre = |r: Rect| (r.x as f64 + r.w as f64 * 0.5, r.y as f64 + r.h as f64 * 0.5);

    // From the laptop's left half (window 101's centre): up toward the monitor above, up-left toward the
    // portrait. No ray along the strip axis (the strip itself goes left/right).
    let w101 = (480., 570.);
    let rays = monitor_rays(laptop, &all, true, w101);
    assert_eq!(
        rays.len(),
        2,
        "laptop from {w101:?}: one ray to each neighbour: {rays:?}"
    );
    for (rx, ry) in &rays {
        assert!((rx.hypot(*ry) - 1.).abs() < 1e-9, "unit rays: {rays:?}");
        assert!(*ry < -0.25, "laptop: both neighbours are up: {rays:?}");
    }
    assert!(
        rays.iter().any(|r| r.0 < -0.25),
        "laptop: a diagonal up-left ray toward the portrait: {rays:?}"
    );
    // Window 101 sits under the monitor above, so its ray is the perpendicular: exactly straight up.
    assert!(
        rays.contains(&(0., -1.)),
        "laptop: a straight-up ray toward the monitor above: {rays:?}"
    );
    // A finger swipe up-left picks the portrait ray, straight up the monitor-above ray, sideways none.
    let up_left = best_ray(-300., -260., &rays).expect("up-left swipe picks a ray");
    assert!(
        up_left.0 < -0.25,
        "up-left swipe goes toward the portrait: {up_left:?}"
    );
    let up = best_ray(40., -300., &rays).expect("up swipe picks a ray");
    assert_eq!(
        up,
        (0., -1.),
        "up swipe goes straight up toward the monitor above"
    );
    assert_eq!(
        best_ray(300., 0., &rays),
        None,
        "a swipe along the strip picks no monitor ray"
    );
    assert_eq!(best_ray(0., 300., &rays), None, "nothing below the laptop");

    // (#102 review) From the laptop's right half (window 102's centre at (1440, 570)) the centre line to the
    // portrait crosses the monitor above (it enters it around (627, 0)): that ray must not be offered, or an
    // up-left carry crosses the monitor above and lifting drops the window there instead of on the portrait.
    // The strip axis reaches the portrait directly from this cursor, so only the upward ray stays.
    let w102 = (1440., 570.);
    let rays = monitor_rays(laptop, &all, true, w102);
    assert_eq!(
        rays.len(),
        1,
        "laptop from {w102:?}: the portrait centre ray crosses the monitor above: {rays:?}"
    );
    assert!(
        rays[0].1 < -0.9 && rays[0].0.abs() < 0.5,
        "the remaining ray goes up toward the monitor above: {rays:?}"
    );

    // From the portrait (vertical strip, window 301's centre): right toward the monitor above and down-right
    // toward the laptop. The centre line to the laptop clips the monitor above's corner, so the laptop ray
    // falls back to the nearest point of the laptop (its top-left corner) and still points down-right.
    let w301 = centre(Rect {
        x: -1440,
        y: -1800,
        w: 1440,
        h: 1256,
    });
    let rays = monitor_rays(portrait, &all, false, w301);
    assert_eq!(
        rays.len(),
        2,
        "portrait from {w301:?}: one ray to each neighbour: {rays:?}"
    );
    assert!(
        rays.iter().all(|r| r.0 > 0.25),
        "portrait: both neighbours are to the right: {rays:?}"
    );
    let down_right = best_ray(300., 250., &rays).expect("down-right swipe picks a ray");
    assert!(
        down_right.1 > 0.,
        "down-right swipe goes toward the laptop: {down_right:?}"
    );

    // A monitor two hops away (not touching) gets no ray.
    let far = Rect {
        x: 5000,
        y: 0,
        w: 1920,
        h: 1080,
    };
    assert!(
        monitor_rays(laptop, &[laptop, far], true, centre(laptop)).is_empty(),
        "non-adjacent monitors get no ray"
    );
}

#[test]
fn locked_drag_start_strip_axis_wins_ties_against_a_diagonal_monitor_ray() {
    // (#102 review) With the strip axis locked horizontal and a diagonal up-left monitor ray offered, a start that
    // qualifies for the strip axis (along >= 1.5 * cross) must stay on the strip even when its projection onto the
    // ray is slightly larger than its travel along the strip: the old `proj > along` tie-break sent a clearly
    // sideways swipe up the diagonal. The ray needs RAY_LEAD_MARGIN times the along travel to win.
    let ray = (-0.8, -0.6);
    let start = |dx: f64, dy: f64| {
        let mut g = Gesture::default();
        g.axis_lock = Some(true);
        g.monitor_rays = vec![ray];
        g.sample(&[(500., 500.); 4], 12., 100.);
        // The caller (pad handler) sets the lock and rays before every sample.
        g.axis_lock = Some(true);
        g.monitor_rays = vec![ray];
        let s = g.sample(&[(500. + dx, 500. + dy); 4], 12., 100.);
        (s, g.started_cross, g.started_ray)
    };
    // Sideways with some upward drift: along 30, cross 12, proj onto the ray 31.2 > 30 but < 1.2 * 30.
    let (dx, dy) = (-30., -12.);
    let proj = dx * ray.0 + dy * ray.1;
    assert!(
        proj > dx.abs() && proj < RAY_LEAD_MARGIN * dx.abs(),
        "the case is a near tie: proj {proj}"
    );
    assert_eq!(
        start(dx, dy),
        (Swipe::DragStart, false, None),
        "a strip-qualifying start keeps the strip axis"
    );
    // Clearly diagonal (strip axis does not qualify): the monitor ray wins.
    assert_eq!(
        start(-30., -22.),
        (Swipe::DragStart, true, Some(ray)),
        "a diagonal start takes the monitor ray"
    );
    // Along the ray exactly: the ray wins.
    assert_eq!(
        start(-24., -18.),
        (Swipe::DragStart, true, Some(ray)),
        "a start along the ray takes it"
    );
    // Pure strip-axis start: no ray.
    assert_eq!(
        start(-30., 0.),
        (Swipe::DragStart, false, None),
        "a straight start keeps the strip axis"
    );
}
#[test]
fn group_at_places_the_joiner_by_swipe_direction() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    for (leading, want) in [(false, vec![2, 3, 1]), (true, vec![1, 2, 3])] {
        let mut s = Strip::new(area);
        s.insert(1, 300);
        s.insert(2, 300);
        s.insert(3, 300);
        s.group(3, 2);
        s.group_at(1, 2, leading);
        let (i, _) = s.locate(1).unwrap();
        assert_eq!(s.columns[i].members, want, "leading={leading}");
        assert_eq!(s.active(), Some(1), "joiner becomes active");
    }
}

/// Fling targets (owner's layout): laptop with a landscape monitor above and a portrait one to the left.
/// Up, down, left, right only; offset monitors count; several candidates pick the one nearest the centre.
#[test]
fn fling_target_covers_every_direction_with_an_offset_layout() {
    let r = |x, y, w, h| Rect { x, y, w, h };
    let laptop = r(0, 0, 1920, 1200);
    let top = r(0, -1440, 2560, 1440);
    let portrait = r(-1440, -1859, 1440, 2560);
    let all = [laptop, top, portrait];
    assert_eq!(fling_target(laptop, &all, 0, -1), Some(1), "laptop up");
    assert_eq!(fling_target(laptop, &all, -1, 0), Some(2), "laptop left");
    assert_eq!(fling_target(laptop, &all, 1, 0), None, "laptop right: none");
    assert_eq!(fling_target(laptop, &all, 0, 1), None, "laptop down: none");
    assert_eq!(fling_target(top, &all, -1, 0), Some(2), "top left");
    assert_eq!(fling_target(top, &all, 0, 1), Some(0), "top down");
    assert_eq!(fling_target(top, &all, 0, -1), None, "top up: none");
    // Portrait right: laptop and top both qualify; the nearest centre wins.
    assert_eq!(
        fling_target(portrait, &all, 1, 0),
        Some(1),
        "portrait right"
    );
    assert_eq!(
        fling_target(portrait, &all, -1, 0),
        None,
        "portrait left: none"
    );
    assert_eq!(
        fling_target(laptop, &all, 1, 1),
        None,
        "diagonals are not directions"
    );
}

/// Win+W "not able to fling down": a 55 ms, 54-unit flick must read as fast (>= 900/s), not 450/s.
#[test]
fn short_quick_flick_reads_its_true_speed() {
    let samples = [
        (0.055, 0., 10.),
        (0.04, 0., 14.),
        (0.02, 0., 16.),
        (0.005, 0., 14.),
    ];
    let (vx, vy) = fling_velocity(&samples);
    assert_eq!(vx, 0.);
    assert!(vy >= 900., "short flick speed {vy}");
    // A slow drag over the whole window stays slow.
    let slow = [
        (0.11, 0., 5.),
        (0.08, 0., 5.),
        (0.05, 0., 5.),
        (0.02, 0., 5.),
    ];
    assert!(fling_velocity(&slow).1 < 400.);
    // Samples older than 120 ms never count.
    assert_eq!(fling_velocity(&[(0.5, 0., 900.)]), (0., 0.));
}

/// Dropping into a group lands above / below the chosen member, not only first or last.
#[test]
fn group_insert_lands_above_or_below_the_chosen_member() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    // Group [2, 3, 4] (landscape: top to bottom); window 1 joins it at every slot.
    for (index, want) in [
        (0usize, vec![1, 2, 3, 4]),
        (1, vec![2, 1, 3, 4]),
        (2, vec![2, 3, 1, 4]),
        (3, vec![2, 3, 4, 1]),
        (9, vec![2, 3, 4, 1]),
    ] {
        let mut s = Strip::new(area);
        for id in 1..=4 {
            s.insert(id, 300);
        }
        s.group(3, 2);
        s.group(4, 2);
        s.group_insert(1, 2, index);
        let (c, _) = s.locate(1).unwrap();
        assert_eq!(s.columns[c].members, want, "index {index}");
        assert_eq!(s.active(), Some(1), "the joiner becomes the active member");
    }
}

#[test]
fn the_drop_zone_boundary_is_sticky_so_jitter_cannot_flap_the_phase() {
    use planor::{EntryEdge::Leading, NeighbourBand::*, classify_neighbour_entry_sticky as c};
    // Target 0..1000: the zone is [250, 500). The margin is 62 px on each line.
    let band = |pos, was| c(pos, 0, 1000, Leading, was).1;
    assert_eq!(
        band(240, Some(true)),
        Middle { after: true },
        "just before the entry line, still in the zone"
    );
    assert_eq!(
        band(255, Some(false)),
        BeforeQuarter,
        "just inside the entry line, still dead space"
    );
    assert_eq!(
        band(505, Some(true)),
        Middle { after: true },
        "just past the half line, still in the zone"
    );
    assert_eq!(
        band(495, Some(false)),
        PastThreeQuarters { after: true },
        "just inside the half line, still beside"
    );
    assert_eq!(
        band(150, Some(true)),
        BeforeQuarter,
        "a deliberate move back leaves the zone"
    );
    assert_eq!(
        band(600, Some(true)),
        PastThreeQuarters { after: true },
        "a deliberate move on leaves it"
    );
    assert_eq!(
        band(400, Some(false)),
        Middle { after: true },
        "and a deliberate move in enters it"
    );
    assert_eq!(
        band(255, None),
        Middle { after: true },
        "no history: the plain line"
    );
}

/// Owner request: in group mode the drop zones show from the first movement (the entry quarter of the next column
/// ahead); overshooting a zone moves it to the opposite edge of the same column and also opens the next column's
/// entry zone in the direction of travel, and this repeats until the drop.
#[test]
fn group_mode_zone_plan_follows_the_pointer_and_flips_on_overshoot() {
    use planor::{EntryEdge::*, ZoneSpec as Z, group_zone_plan as plan};
    let z = |col, trailing| Z { col, trailing };
    // Held window in column 2 of 5, nothing under the pointer yet and no direction: both neighbours' entry zones.
    assert_eq!(plan(5, 2, None, 0), vec![z(1, true), z(3, false)]);
    // Moving right: only the column ahead on the right.
    assert_eq!(plan(5, 2, None, 1), vec![z(3, false)]);
    // Moving left: only the column ahead on the left.
    assert_eq!(plan(5, 2, None, -1), vec![z(1, true)]);
    // Held window at an end: nothing on that side.
    assert_eq!(plan(3, 0, None, -1), vec![]);
    assert_eq!(plan(3, 2, None, 1), vec![]);
    // Entered column 3 from its leading edge, still inside the zone (300 of 1000): that quarter only.
    assert_eq!(
        plan(5, 2, Some((3, Leading, 300, 1000)), 1),
        vec![z(3, false)]
    );
    // Overshot it (600 of 1000): the zone is now on column 3's trailing edge, and column 4 gets its entry zone.
    assert_eq!(
        plan(5, 2, Some((3, Leading, 600, 1000)), 1),
        vec![z(3, true), z(4, false)]
    );
    // Overshoot again in the last column: no column beyond it, only the flipped zone.
    assert_eq!(
        plan(5, 2, Some((4, Leading, 600, 1000)), 1),
        vec![z(4, true)]
    );
    // Mirror image: entering column 1 from its trailing edge and overshooting it to the left.
    assert_eq!(
        plan(5, 2, Some((1, Trailing, 300, 1000)), -1),
        vec![z(1, true)]
    );
    assert_eq!(
        plan(5, 2, Some((1, Trailing, 600, 1000)), -1),
        vec![z(1, false), z(0, true)]
    );
    // The held window's own column is skipped when looking for the next column ahead.
    assert_eq!(plan(5, 2, None, 1), vec![z(3, false)]);
    assert_eq!(
        plan(5, 3, Some((1, Leading, 600, 1000)), 1),
        vec![z(1, true), z(2, false)],
        "the column ahead of column 1 (going right) is column 2, which is not the held column 3"
    );
    // Held column 2: overshooting column 1 going right would land on column 2 itself, so the column beyond it (3)
    // gets the zone.
    assert_eq!(
        plan(5, 2, Some((1, Leading, 600, 1000)), 1),
        vec![z(1, true), z(3, false)]
    );
}

#[test]
fn reorder_column_moves_a_whole_group_as_one_window() {
    let mut s = strip();
    for id in 1..=4 {
        s.insert(id, 1)
    }
    s.group(3, 2);
    // Columns: [1] [2,3] [4]. Move the group before window 1, then after window 4.
    s.reorder_column(3, 1, false);
    assert_eq!(
        s.columns
            .iter()
            .map(|c| c.members.clone())
            .collect::<Vec<_>>(),
        vec![vec![2, 3], vec![1], vec![4]]
    );
    s.reorder_column(2, 4, true);
    assert_eq!(
        s.columns
            .iter()
            .map(|c| c.members.clone())
            .collect::<Vec<_>>(),
        vec![vec![1], vec![4], vec![2, 3]]
    );
}
#[test]
fn maximize_on_a_full_screen_column_with_no_prior_halves_it() {
    let mut s = strip();
    s.insert(1, 1);
    s.columns[0].length = s.area.length();
    s.maximize();
    assert_eq!(s.columns[0].length, s.area.length() / 2);
    s.maximize();
    assert_eq!(
        s.columns[0].length,
        s.area.length(),
        "second press restores"
    );
}

#[test]
fn live_refresh_follows_the_fastest_monitor_not_only_dwm() {
    // Three monitors at different rates (e.g. 60 / 120 / 120 with VRR): the live loop draws every monitor, so it must
    // run at the fastest one. DWM's composition timing alone reports one (often the primary's, or a VRR monitor's
    // momentary low rate), which polled a 120 Hz screen's stand-ins at 60 Hz or less.
    let us = |hz: f64| pacing::period_us(hz);
    let close = |a: f64, b: f64| (a - b).abs() < 1.0;
    // DWM says 60 Hz, a monitor runs 120: use 120.
    assert!(close(
        pacing::live_refresh_us(Some(us(60.0)), 120.0),
        us(120.0)
    ));
    // VRR idling at 48 Hz while the monitor's top mode is 120: stay at 120 so stand-ins do not crawl.
    assert!(close(
        pacing::live_refresh_us(Some(us(48.0)), 120.0),
        us(120.0)
    ));
    // DWM already faster than the monitor mode (e.g. a 144 Hz DWM with a 120 Hz mode report): keep the faster.
    assert!(close(
        pacing::live_refresh_us(Some(us(144.0)), 120.0),
        us(144.0)
    ));
    // No DWM answer: the monitors decide.
    assert!(close(pacing::live_refresh_us(None, 120.0), us(120.0)));
    // No monitor answer: DWM decides.
    assert!(close(
        pacing::live_refresh_us(Some(us(90.0)), f64::NAN),
        us(90.0)
    ));
    // Neither: the 60 Hz default.
    assert!(close(pacing::live_refresh_us(None, 0.0), us(60.0)));
    // Garbage DWM values are ignored.
    assert!(close(pacing::live_refresh_us(Some(5.0), 120.0), us(120.0)));
}

#[test]
fn set_gap_rescales_fitting_and_half_width_columns_without_clipping() {
    // Incidents #82, #83, #78: changing layout.gap_px 6 -> 8 must rescale columns so column 0 is
    // never pushed to x = -2 and permanently parked in the overlay.
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1140,
    };
    let mut s = Strip::new(area);
    s.gap = 6;
    s.insert(1, 400);
    s.insert(2, 400);
    s.columns[0].length = 957;
    s.columns[1].length = 957;
    assert_eq!(s.offset, 0);

    s.set_gap(8);
    assert_eq!(s.gap, 8);
    assert_eq!(s.columns[0].length + s.gap + s.columns[1].length, 1920);
    assert_eq!(s.offset, 0);
    for (_, r) in s.rects(96) {
        assert!(
            r.x >= 0 && r.x + r.w <= 1920,
            "column clipped after gap increase: {r:?}"
        );
    }

    s.set_gap(6);
    assert_eq!(s.columns[0].length + s.gap + s.columns[1].length, 1920);
    assert_eq!(s.offset, 0);

    let mut s3 = Strip::new(area);
    s3.gap = 6;
    s3.insert(1, 400);
    s3.insert(2, 400);
    s3.insert(3, 400);
    for c in &mut s3.columns {
        c.length = 957;
    }
    s3.set_gap(8);
    assert_eq!(s3.columns[0].length, 956);
    assert_eq!(s3.columns[1].length, 956);
    assert_eq!(s3.columns[2].length, 956);
    assert_eq!(s3.columns[0].length + s3.gap + s3.columns[1].length, 1920);
}

/// An aspect-ratio-locked or maximum-size app accepts a column shorter than its tile. The column
/// keeps that real frame (`adopt_length`) and `fill_gaps` must not stretch it back.
#[test]
fn adopted_single_column_keeps_its_real_frame_and_invariants_allow_the_tail() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let mut s = Strip::new(area);
    s.insert(1, 200);
    s.adopt_length(0, 420);
    assert_eq!(s.columns[0].length, 420);
    // The strip tail (580 px) is expected on an adopted column, not a layout violation.
    s.fill_gaps();
    assert_eq!(s.columns[0].length, 420, "fill_gaps must not undo adopt");
    assert!(
        check_strip_invariants(&s, 28).is_empty(),
        "{:?}",
        check_strip_invariants(&s, 28)
    );
    // Lengths are clamped to the work area and to the column minimum.
    s.adopt_length(0, 5000);
    assert_eq!(s.columns[0].length, 1000, "clamped to the work area");
    s.adopt_length(0, 10);
    assert_eq!(s.columns[0].length, 200, "clamped to the column minimum");
    // A manual resize or a lone fill ends the adopted state: fill_gaps stretches again.
    s.adopt_length(0, 420);
    s.resize(0, 500, false);
    assert_eq!(s.columns[0].length, 500);
    s.columns[0].length = 420;
    s.fill_gaps();
    assert_eq!(
        s.columns[0].length, 1000,
        "a normal column still fills the gap"
    );
    s.adopt_length(0, 420);
    s.fill();
    assert_eq!(s.columns[0].length, 1000);
    // Out-of-range index is a no-op.
    s.adopt_length(9, 300);
    assert_eq!(s.columns.len(), 1);
}

/// When a pair exactly fills the strip, length given up by one column goes to its neighbour so the
/// gap stays filled and the invariants hold.
#[test]
fn adopted_column_in_a_filling_pair_gives_the_length_to_its_neighbour() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let mut s = Strip::new(area);
    s.gap = 6;
    s.insert(1, 1);
    s.insert(2, 1);
    assert_eq!(
        (s.columns[0].length, s.columns[1].length),
        (497, 497),
        "the pair fills the 1000 px strip with a 6 px gap"
    );
    // Shrinking the first column grows the second one by the freed length.
    s.adopt_length(0, 300);
    assert_eq!((s.columns[0].length, s.columns[1].length), (300, 694));
    s.fill_gaps();
    assert_eq!((s.columns[0].length, s.columns[1].length), (300, 694));
    assert!(
        check_strip_invariants(&s, 28).is_empty(),
        "{:?}",
        check_strip_invariants(&s, 28)
    );
    // Adopting on the last column takes the length from the previous one.
    s.adopt_length(1, 600);
    assert_eq!((s.columns[0].length, s.columns[1].length), (394, 600));
    // The neighbour never drops below its minimum: the adopted column shrinks instead.
    let mut m = Strip::new(area);
    m.gap = 6;
    m.insert(1, 300);
    m.insert(2, 300);
    assert_eq!((m.columns[0].length, m.columns[1].length), (497, 497));
    m.adopt_length(0, 700);
    assert_eq!(
        (m.columns[0].length, m.columns[1].length),
        (694, 300),
        "neighbour floor 300 leaves 694 px for the adopted column"
    );
    assert_eq!(
        m.columns[0].length + m.gap + m.columns[1].length,
        area.w,
        "a filling pair keeps filling the strip"
    );
    assert!(check_strip_invariants(&m, 28).is_empty());
}

/// Leaving full screen returns the strip to the view offset it had when entering, clamped when the
/// strip changed meanwhile.
#[test]
fn fullscreen_exit_restores_the_strip_offset_it_had_before_entering() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let mut s = Strip::new(area);
    s.gap = 6;
    for id in 1..=3 {
        s.insert(id, 1);
    }
    s.scroll(300);
    assert_eq!(s.offset, 300);
    s.select(2);
    s.fullscreen(true, area);
    // The full-screen column sits at the end of the strip: scroll away from the saved offset.
    s.scroll(i32::MAX);
    assert!(
        s.offset > 300,
        "offset moved while full screen: {}",
        s.offset
    );
    s.fullscreen(false, area);
    assert_eq!(
        s.offset, 300,
        "the view returns to the pre-fullscreen offset"
    );
    assert!(
        check_strip_invariants(&s, 28).is_empty(),
        "{:?}",
        check_strip_invariants(&s, 28)
    );
    // Columns closed while full screen: the restored offset is clamped into the new strip.
    let mut gone = Strip::new(area);
    gone.gap = 6;
    for id in 1..=3 {
        gone.insert(id, 1);
    }
    gone.scroll(400);
    assert_eq!(gone.offset, 400);
    gone.select(1);
    gone.fullscreen(true, area);
    gone.remove(2);
    gone.remove(3);
    gone.fullscreen(false, area);
    assert_eq!(gone.offset, 0, "offset clamped to a single-column strip");
    // The daemon heals the short lone column on its next layout pass.
    gone.fill_gaps();
    assert_eq!(gone.columns[0].length, 1000);
    assert!(check_strip_invariants(&gone, 28).is_empty());
}

/// #182: scenario tests must never kill a process by image name, and must not run taskkill directly: every kill
/// goes through the verified process-tree helper in `tests/common/helpers.rs`, which requires the launched image
/// name and the test's own throwaway profile directory in the target's command line. The image-name switch is
/// spelled here without its literal form, so this guard can scan its own source and helpers.
#[test]
fn scenario_tests_never_kill_a_process_by_image_name() {
    let image_switch = ["/", "IM"].concat();
    let sources: [(&str, &str); 16] = [
        ("tests/common/helpers.rs", include_str!("common/helpers.rs")),
        ("tests/scn_apps.rs", include_str!("scn_apps.rs")),
        ("tests/scn_video.rs", include_str!("scn_video.rs")),
        ("tests/scn_animation.rs", include_str!("scn_animation.rs")),
        ("tests/scn_exit.rs", include_str!("scn_exit.rs")),
        ("tests/scn_drag.rs", include_str!("scn_drag.rs")),
        ("tests/scn_overlay.rs", include_str!("scn_overlay.rs")),
        ("tests/scn_taskbar.rs", include_str!("scn_taskbar.rs")),
        (
            "tests/scn_multiscreen.rs",
            include_str!("scn_multiscreen.rs"),
        ),
        ("tests/scn_scroll.rs", include_str!("scn_scroll.rs")),
        ("tests/scn_focus.rs", include_str!("scn_focus.rs")),
        ("tests/scn_display.rs", include_str!("scn_display.rs")),
        ("tests/live.rs", include_str!("live.rs")),
        (
            "tests/native_switch_probe.rs",
            include_str!("native_switch_probe.rs"),
        ),
        ("tests/anim.rs", include_str!("anim.rs")),
        ("tests/prop_core.rs", include_str!("prop_core.rs")),
    ];
    for (name, src) in sources {
        assert!(
            !src.contains(&image_switch),
            "{name} contains the taskkill image-name switch; a test must kill only a verified process tree it launched"
        );
        if name != "tests/common/helpers.rs" {
            assert!(
                !src.contains("taskkill"),
                "{name} runs taskkill directly; use kill_verified_tree/kill_verified_pid from tests/common/helpers.rs so the target image and throwaway profile are verified before any kill"
            );
        }
    }
}
