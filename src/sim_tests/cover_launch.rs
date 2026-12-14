//! Launch under reduced motion and the shortened placeholder card, plus 30/60/120/144/240 Hz timing.
//!
//! The cover card (`engine.covering`, drawn over a newborn or a cross-monitor transfer) and the Open sprite are the
//! two ways a new window is handled: when Planor draws the Open animation itself the sprite owns the window and no
//! card is armed; when it does not (animations off, Windows reduced motion followed, per-app opt-out) the dark card
//! hides the window until it has landed on its tile. Win+W notes 2026-12-11 #8 and #9 reported the reduced-motion
//! open as a flash; the card waits are now counted in display frames.
use super::*;

// ---- card timing over simulated display frames (pure functions of planor::cover / planor::pacing) ----

/// How the simulated window lands at its tile during a card run.
#[derive(Clone, Copy, Debug)]
enum Landing {
    /// The OS frame is at its slot from `ms` on; `size_matches` says whether the captured picture already has the
    /// destination size (the source-size shortcut of `eval_cover`).
    At { ms: u64, size_matches: bool },
    /// The window never reaches its slot before the hard cap.
    Never,
}

/// One simulated display frame with the card state `eval_cover` reports for it.
#[derive(Clone, Copy, Debug)]
struct CardFrame {
    index: usize,
    ms: u64,
    active: bool,
    timed_out: bool,
    spinner_alpha: f32,
}

/// The frame on which the card ended.
#[derive(Clone, Copy, Debug)]
struct CardEnd {
    index: usize,
    ms: u64,
    timed_out: bool,
}

/// Frame times of a `hz` display in whole milliseconds (the unit `eval_cover` takes), from 0 until just past
/// `until_ms`.
fn frame_times_ms(hz: f64, until_ms: u64) -> Vec<(usize, u64)> {
    let mut out = Vec::new();
    let mut k = 0usize;
    loop {
        let ms = ((k as f64) * 1000.0 / hz).round() as u64;
        out.push((k, ms));
        if ms > until_ms {
            break;
        }
        k += 1;
    }
    out
}

/// Run the card over the frames of a `hz` display until just past the hard cap.
fn run_card(cfg: planor::cover::CoverConfig, hz: f64, landing: Landing) -> Vec<CardFrame> {
    frame_times_ms(hz, cfg.max_ms + 2)
        .into_iter()
        .map(|(index, ms)| {
            let (landed_for_ms, size_matches) = match landing {
                Landing::At {
                    ms: land,
                    size_matches,
                } if ms >= land => (Some(ms - land), size_matches),
                _ => (None, false),
            };
            let v = planor::cover::eval_cover(cfg, ms, landed_for_ms, size_matches);
            CardFrame {
                index,
                ms,
                active: v.active,
                timed_out: v.timed_out,
                spinner_alpha: v.spinner_alpha,
            }
        })
        .collect()
}

/// The first frame on which the card is gone. Also checks the card is active on every earlier frame and stays gone
/// afterwards: no gap, no second appearance.
fn card_end(frames: &[CardFrame], case: &str) -> CardEnd {
    let Some(idx) = frames.iter().position(|f| !f.active) else {
        panic!(
            "{case}: expected the card to end before the frame run stops at {} ms; observed it still active on all {} frames",
            frames.last().map(|f| f.ms).unwrap_or(0),
            frames.len()
        );
    };
    for f in &frames[..idx] {
        assert!(
            f.active,
            "{case}: expected the card active on every frame before the end frame {} ({} ms); observed inactive on frame {} ({} ms)",
            idx, frames[idx].ms, f.index, f.ms
        );
    }
    for f in &frames[idx + 1..] {
        assert!(
            !f.active,
            "{case}: expected the card to stay gone after frame {} ({} ms); observed active again on frame {} ({} ms)",
            idx, frames[idx].ms, f.index, f.ms
        );
    }
    CardEnd {
        index: idx,
        ms: frames[idx].ms,
        timed_out: frames[idx].timed_out,
    }
}

/// Run one landing case at `hz` and assert the frame the card ends on, its spinner and the two-frame floor.
fn check_landed_case(hz: f64, landing: Landing, label: &str) -> CardEnd {
    let cfg = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
    let frame_ms = 1000.0 / hz;
    let frames = run_card(cfg, hz, landing);
    let case = format!("{label} at {hz} Hz");
    let end = card_end(&frames, &case);
    let Landing::At {
        ms: land,
        size_matches,
    } = landing
    else {
        panic!("{case}: a landed case is required");
    };
    let need = cfg.min_hold_ms.max(if size_matches {
        land
    } else {
        land + cfg.settle_ms
    });
    assert!(
        !end.timed_out,
        "{case}: expected a landed window (land {land} ms, size match {size_matches}) to end the card without the timeout flag; observed timed_out on frame {} at {} ms",
        end.index, end.ms
    );
    assert!(
        end.ms >= need,
        "{case}: expected the card to stay until {need} ms (minimum hold {} ms, landing at {land} ms, settle {} ms); observed it gone at {} ms on frame {}",
        cfg.min_hold_ms,
        cfg.settle_ms,
        end.ms,
        end.index
    );
    assert!(
        (end.ms as f64) < need as f64 + frame_ms + 0.5,
        "{case}: expected the card to end on the first frame at or after {need} ms (one frame is {frame_ms:.2} ms); observed {} ms on frame {}",
        end.ms,
        end.index
    );
    assert!(
        end.index >= 2,
        "{case}: expected the card to be active on at least two frames (never a one-frame flash); observed it gone on frame {} at {} ms",
        end.index,
        end.ms
    );
    if land == 0 && size_matches {
        assert!(
            (end.ms as f64) < 40.0 + frame_ms + 0.5,
            "{case}: expected the card not to outlast the old fixed 40 ms hold; observed it gone at {} ms (one frame is {frame_ms:.2} ms)",
            end.ms
        );
    }
    if land == 0 && !size_matches {
        assert!(
            (end.ms as f64) < 48.0 + frame_ms + 0.5,
            "{case}: expected the card not to outlast the old fixed 48 ms settle; observed it gone at {} ms (one frame is {frame_ms:.2} ms)",
            end.ms
        );
    }
    for f in &frames[..end.index] {
        assert!(
            !f.timed_out,
            "{case}: expected timed_out false while the card is active; observed timed_out on frame {} at {} ms",
            f.index, f.ms
        );
        if f.ms < cfg.spinner_delay_ms {
            assert_eq!(
                f.spinner_alpha, 0.0,
                "{case}: expected no spinner before {} ms; observed alpha {} on frame {} at {} ms",
                cfg.spinner_delay_ms, f.spinner_alpha, f.index, f.ms
            );
        } else if f.ms > cfg.spinner_delay_ms + cfg.spinner_fade_ms {
            assert!(
                (f.spinner_alpha - 1.0).abs() < 1e-6,
                "{case}: expected a fully faded-in spinner after {} ms; observed alpha {} on frame {} at {} ms",
                cfg.spinner_delay_ms + cfg.spinner_fade_ms,
                f.spinner_alpha,
                f.index,
                f.ms
            );
        } else if f.ms > cfg.spinner_delay_ms {
            assert!(
                f.spinner_alpha > 0.0,
                "{case}: expected the spinner to start fading in after {} ms; observed alpha {} on frame {} at {} ms",
                cfg.spinner_delay_ms,
                f.spinner_alpha,
                f.index,
                f.ms
            );
        }
    }
    end
}

fn assert_us_close(actual: f64, expected: f64, case: &str) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{case}: expected {expected} us; observed {actual} us"
    );
}

// ---- sim layout helpers ----

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Window animations on with the native replacement, and the Windows reduced-motion switch as given.
fn motion_cfg(follow_reduced_motion: bool) -> toml::Value {
    let mut cfg = anim_cfg();
    cfg["animation"]["follow_reduced_motion"] = toml::Value::Boolean(follow_reduced_motion);
    cfg
}

/// Every live eligible window is in a strip, an orphan or pinned: no window is lost.
fn assert_no_window_lost(h: &SimHarness, case: &str) {
    let ids: Vec<isize> = h
        .desktop
        .0
        .lock()
        .unwrap()
        .windows
        .keys()
        .copied()
        .collect();
    let live: Vec<isize> = ids
        .into_iter()
        .filter(|&id| h.engine.backend.eligible(id, &h.engine.cfg))
        .collect();
    for id in live {
        let in_strip = h.engine.strips.values().any(|s| s.locate(id).is_some());
        let orphan = h.engine.orphans.contains(&id);
        let pinned = h.engine.pinned.contains(&id);
        assert!(
            in_strip || orphan || pinned,
            "{case}: expected live window {id} to be in a strip, an orphan or pinned; observed in_strip={in_strip} orphan={orphan} pinned={pinned}"
        );
    }
}

/// No two visible tiles overlap, every visible tile lies inside its monitor's work area, and the active strip holds
/// focus on a managed window that is not minimized.
fn assert_layout_sound(h: &SimHarness, case: &str) {
    let desk = h.engine.desktop;
    for ((d, mon), s) in &h.engine.strips {
        if Some(*d) != desk {
            continue;
        }
        let vis: Vec<(isize, Rect)> = s
            .rects(96)
            .into_iter()
            .filter_map(|(id, r)| crate::daemon::clip(r, s.area).map(|c| (id, c)))
            .collect();
        for (id, c) in &vis {
            assert!(
                c.x >= s.area.x
                    && c.y >= s.area.y
                    && c.x + c.w <= s.area.x + s.area.w
                    && c.y + c.h <= s.area.y + s.area.h,
                "{case}: expected tile {id} on {mon} to lie inside the work area {:?}; observed visible rect {c:?}",
                s.area
            );
        }
        for i in 0..vis.len() {
            for j in (i + 1)..vis.len() {
                assert!(
                    !overlaps(vis[i].1, vis[j].1),
                    "{case}: expected no overlap on {mon}; observed tile {} at {:?} overlaps tile {} at {:?}",
                    vis[i].0,
                    vis[i].1,
                    vis[j].0,
                    vis[j].1
                );
            }
        }
    }
    let key = (desk.unwrap_or(1), h.engine.active.clone());
    let s = h
        .engine
        .strips
        .get(&key)
        .unwrap_or_else(|| panic!("{case}: expected an active strip for {key:?}"));
    let act = s.active().unwrap_or_else(|| {
        panic!("{case}: expected the active strip {key:?} to hold focus on a window")
    });
    assert!(
        s.locate(act).is_some(),
        "{case}: expected the focused window {act} to be managed in {key:?}"
    );
    assert!(
        !h.desktop.is_iconic(act),
        "{case}: expected the focused window {act} not to be minimized"
    );
}

fn covered_ids(h: &SimHarness) -> Vec<isize> {
    h.desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .expect("at least one scene")
        .covered
        .clone()
}

// ---- Win+W 2026-12-11 notes 8 and 9: reduced-motion launch ----

/// Win+W 2026-12-11 note 8: in a session with Windows reduced motion on, every new window (Store app, Explorer) was
/// reported as a flash on open, with `animate_ms=0` and a cover card. With `follow_reduced_motion = true` and
/// Windows animations off, a new window on either orientation gets the cover card and no Open sprite request, the
/// card carries its start time, and the window's tile is its final slot (it is placed there, not slid in).
#[test]
fn win_w_2026_12_11_note_8_reduced_motion_open_is_covered_not_animated() {
    for (orient, mon, cursor, rect) in [
        (
            "landscape",
            "MON0",
            (400, 400),
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 400,
            },
        ),
        (
            "portrait",
            "MON2",
            (-700, 800),
            Rect {
                x: -1200,
                y: 500,
                w: 700,
                h: 500,
            },
        ),
    ] {
        let case = format!("newborn {orient} open at reduced motion on {mon}");
        let mut h = SimHarness::with_setup(three_monitor_rig(), motion_cfg(true), |sim| {
            sim.os_animations = false;
            three_per_monitor(sim);
        });
        h.desktop.0.lock().unwrap().cursor = cursor;
        let before = scene_count(&h);
        let id = h
            .desktop
            .0
            .lock()
            .unwrap()
            .add_window(SimWindow::new(0, rect));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));

        let armed = h.engine.covering.get(&id).copied();
        assert!(
            armed.is_some(),
            "{case}: expected the new window {id} to get a cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            armed.unwrap() <= Instant::now(),
            "{case}: expected the cover entry of {id} to carry the time it started"
        );
        assert!(
            h.engine.anim.pending().iter().all(|r| r.id != id),
            "{case}: expected no Open animation request for {id}; observed pending {:?}",
            h.engine.anim.pending()
        );
        assert!(
            !h.desktop
                .0
                .lock()
                .unwrap()
                .transitions_disabled
                .contains(&id),
            "{case}: reduced motion must leave the native animation of {id} alone"
        );

        h.settle();
        let key = (1, mon.to_string());
        assert!(
            h.engine.strips[&key].locate(id).is_some(),
            "{case}: expected the new window {id} to be tiled on {mon}"
        );
        let target = h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .find(|(w, _)| *w == id)
            .unwrap()
            .1;
        let last = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
        let placed = last
            .tiles
            .iter()
            .find(|t| t.0 == id)
            .unwrap_or_else(|| panic!("{case}: expected a tile for {id} in the scene"))
            .1;
        assert_eq!(
            placed, target,
            "{case}: expected the covered window {id} to have its final slot as the tile target; observed tile {placed:?} against slot {target:?}"
        );
        assert_eq!(
            last.covered,
            vec![id],
            "{case}: expected only the new window {id} to be covered; observed covered {:?}",
            last.covered
        );
        let sprites = sprites_since(&h, before);
        assert!(
            sprites.iter().all(|s| s.id != id),
            "{case}: expected no Open sprite for {id} at reduced motion; observed {sprites:?}"
        );
        if h.engine.strips[&key].in_view(id) {
            assert_eq!(
                h.rect(id),
                target,
                "{case}: expected the real window {id} to be placed at its final slot {target:?}, not parked; observed {:?}",
                h.rect(id)
            );
        }
        assert_no_window_lost(&h, &case);
        assert_layout_sound(&h, &case);
        h.stop_clean();
    }
}

/// Win+W 2026-12-11 note 9: the dark card on a reduced-motion open was reported as a flash too long to ignore. The
/// card waits are now counted in display frames: at 60 Hz the minimum hold is 34 ms and the settle after landing is
/// 48 ms (never longer than the old 40 and 48 ms), the card ends on the frame the window has landed and settled, a
/// slow window keeps it with the spinner, and the spinner rotates with elapsed time.
#[test]
fn win_w_2026_12_11_note_9_reduced_motion_open_card_is_short_and_ends_at_landing() {
    let cfg = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / 60.0);
    assert_eq!(
        (cfg.min_hold_ms, cfg.settle_ms),
        (34, 48),
        "expected the 60 Hz card waits to be two frames of hold (34 ms) and the old 48 ms settle; observed hold {} ms settle {} ms for 60 Hz",
        cfg.min_hold_ms,
        cfg.settle_ms
    );
    assert_eq!(
        (cfg.spinner_delay_ms, cfg.spinner_fade_ms, cfg.max_ms),
        (120, 100, 320),
        "expected the spinner delay, fade and the hard cap to stay at 120/100/320 ms; observed {}/{}/{} ms",
        cfg.spinner_delay_ms,
        cfg.spinner_fade_ms,
        cfg.max_ms
    );
    // 60 Hz frames are at 0, 17, 33, 50, 67 ms ...
    let frames: Vec<u64> = frame_times_ms(60.0, 90).into_iter().map(|f| f.1).collect();
    assert_eq!(
        &frames[..5],
        &[0, 17, 33, 50, 67],
        "expected the 60 Hz frame grid to be 0, 17, 33, 50, 67 ms; observed {frames:?}"
    );

    // (a) landed at once with a matching picture size: the card still shows for the minimum hold and is gone on the
    // first frame at or after 34 ms (50 ms), not at the old 40 ms hold plus a frame.
    let end = check_landed_case(
        60.0,
        Landing::At {
            ms: 0,
            size_matches: true,
        },
        "landed at 0 ms with size match",
    );
    assert_eq!(
        (end.index, end.ms),
        (3, 50),
        "expected the 60 Hz card for a window landed at once with size match to end on frame 3 at 50 ms (frames 0, 17 and 33 active); observed frame {} at {} ms",
        end.index,
        end.ms
    );
    // (b) landed at once without a size match: the settle of 48 ms is what holds it.
    let end = check_landed_case(
        60.0,
        Landing::At {
            ms: 0,
            size_matches: false,
        },
        "landed at 0 ms without size match",
    );
    assert_eq!(
        (end.index, end.ms),
        (3, 50),
        "expected the 60 Hz card for a window landed at once without size match to wait the 48 ms settle and end at 50 ms; observed frame {} at {} ms",
        end.index,
        end.ms
    );
    // (c) a slow window that lands at 250 ms: the card keeps it with the spinner at 250 ms and ends at 300 ms.
    let slow = run_card(
        cfg,
        60.0,
        Landing::At {
            ms: 250,
            size_matches: false,
        },
    );
    let at_250 = slow.iter().find(|f| f.ms == 250).unwrap_or_else(|| {
        panic!(
            "expected a 60 Hz frame at 250 ms; observed {:?}",
            slow.iter().map(|f| f.ms).collect::<Vec<_>>()
        )
    });
    assert!(
        at_250.active && at_250.spinner_alpha > 0.9,
        "slow window landing at 250 ms on 60 Hz: expected the card active with the spinner faded in (alpha > 0.9) at 250 ms; observed active={} alpha={}",
        at_250.active,
        at_250.spinner_alpha
    );
    let slow_end = card_end(&slow, "slow window landing at 250 ms on 60 Hz");
    assert_eq!(
        (slow_end.index, slow_end.ms, slow_end.timed_out),
        (18, 300, false),
        "expected the slow 60 Hz card to end on frame 18 at 300 ms (250 + 48 ms settle) without timeout; observed frame {} at {} ms timed_out={}",
        slow_end.index,
        slow_end.ms,
        slow_end.timed_out
    );
    // (d) a window that never lands keeps the card with the spinner until the 320 ms cap.
    let never = run_card(cfg, 60.0, Landing::Never);
    let never_end = card_end(&never, "never landing on 60 Hz");
    assert!(
        never_end.timed_out && never_end.ms >= 320 && never_end.ms < 320 + 1000 / 60 + 1,
        "never landing on 60 Hz: expected the card to end with timed_out at the first frame at or after the 320 ms cap (333 ms); observed timed_out={} at {} ms",
        never_end.timed_out,
        never_end.ms
    );
    // The spinner angle follows elapsed time, so 30 to 240 Hz all rotate at the same speed.
    let angle = planor::cover::eval_cover(cfg, 250, None, false).spinner_angle_rad;
    let want = ((250.0 / 1000.0) * std::f64::consts::TAU * cfg.rev_per_sec) as f32;
    assert!(
        (angle - want).abs() < 1e-5,
        "expected the spinner angle at 250 ms to depend on elapsed time only ({want} rad); observed {angle} rad"
    );
}

/// With `follow_reduced_motion = false` the Windows setting is ignored: an open with Windows animations off still
/// must not arm a cover.
#[test]
fn reduced_motion_ignored_forces_the_open_sprite_and_never_arms_the_cover() {
    // (follow_reduced_motion, os_animations, expect_cover): the card is used only when the Open animation is not
    // wanted.
    for (follow, os_on, expect_cover) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
        (false, true, false),
    ] {
        for orient in ["landscape", "portrait"] {
            let case = format!(
                "new window 102 on {orient}: follow_reduced_motion={follow} Windows animations={os_on}"
            );
            let (mon, cursor, rect) = if orient == "landscape" {
                (
                    "MON0",
                    (400, 400),
                    Rect {
                        x: 200,
                        y: 200,
                        w: 600,
                        h: 400,
                    },
                )
            } else {
                (
                    "MON2",
                    (-700, 800),
                    Rect {
                        x: -1200,
                        y: 500,
                        w: 700,
                        h: 500,
                    },
                )
            };
            let mut h = SimHarness::with_setup(three_monitor_rig(), motion_cfg(follow), |sim| {
                sim.os_animations = os_on;
                three_per_monitor(sim);
            });
            h.desktop.0.lock().unwrap().cursor = cursor;
            let before = scene_count(&h);
            let id = h
                .desktop
                .0
                .lock()
                .unwrap()
                .add_window(SimWindow::new(0, rect));
            h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));

            let has_cover = h.engine.covering.contains_key(&id);
            assert_eq!(
                has_cover, expect_cover,
                "{case}: expected cover armed = {expect_cover} for window {id}; observed {has_cover}"
            );
            let pending_open = h
                .engine
                .anim
                .pending()
                .iter()
                .any(|r| r.id == id && r.effect == planor::anim::Effect::Open);
            assert_eq!(
                pending_open,
                !expect_cover,
                "{case}: expected an Open sprite request = {} for window {id}; observed {pending_open} (pending {:?})",
                !expect_cover,
                h.engine.anim.pending()
            );

            h.settle();
            let key = (1, mon.to_string());
            assert!(
                h.engine.strips[&key].locate(id).is_some(),
                "{case}: expected window {id} tiled on {mon}"
            );
            let sprites = sprites_since(&h, before);
            let has_open_sprite = sprites
                .iter()
                .any(|s| s.id == id && s.effect == planor::anim::Effect::Open);
            assert_eq!(
                has_open_sprite, !expect_cover,
                "{case}: expected an Open sprite in the scene = {} for window {id}; observed sprites {sprites:?}",
                !expect_cover
            );
            let covered = covered_ids(&h);
            assert_eq!(
                covered.contains(&id),
                expect_cover,
                "{case}: expected the scene to draw the card over window {id} = {expect_cover}; observed covered {covered:?}"
            );
            assert_no_window_lost(&h, &case);
            assert_layout_sound(&h, &case);
            h.stop_clean();
        }
    }
}

/// A program on `animation.exclude_apps` keeps its own native animation, so Planor draws no Open sprite for it and
/// arms the cover card instead; another program still opens with a sprite and no card. The excluded program's native
/// transition is left alone.
#[test]
fn per_app_opt_out_gets_the_cover_and_no_open_sprite() {
    let mut cfg = anim_cfg();
    cfg["animation"]["exclude_apps"] = toml::Value::String("Slack.exe; code.exe".into());
    let mut h = anim_rig(cfg);
    let before = scene_count(&h);
    let w = anim_new_window(&mut h, 102);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .process = "C:\\Apps\\CODE.EXE".into();
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    assert!(
        h.engine.covering.contains_key(&102),
        "opted-out app code.exe (window 102): expected the cover card to be armed; observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    assert!(
        h.engine.anim.pending().iter().all(|r| r.id != 102),
        "opted-out app code.exe (window 102): expected no Open sprite request; observed pending {:?}",
        h.engine.anim.pending()
    );
    h.settle();
    assert!(
        sprites_since(&h, before).is_empty(),
        "opted-out app code.exe (window 102): expected no sprite at all; observed {:?}",
        sprites_since(&h, before)
    );
    assert_eq!(
        covered_ids(&h),
        vec![102],
        "opted-out app code.exe (window 102): expected the card over 102 only; observed {:?}",
        covered_ids(&h)
    );
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .transitions_disabled
            .contains(&102),
        "opted-out app code.exe (window 102): expected its native transition to stay on; observed it was disabled"
    );

    // A program not on the list still opens with the sprite and no card.
    let before = scene_count(&h);
    open_window(&mut h, 103);
    assert!(
        !h.engine.covering.contains_key(&103),
        "notepad.exe (window 103, not on the opt-out list): expected no cover card; observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    let sprites = sprites_since(&h, before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == 103 && s.effect == planor::anim::Effect::Open),
        "notepad.exe (window 103, not on the opt-out list): expected one Open sprite; observed {sprites:?}"
    );
    assert!(
        !covered_ids(&h).contains(&103),
        "notepad.exe (window 103): expected the scene not to draw the card over 103; observed {:?}",
        covered_ids(&h)
    );
    h.stop_clean();
}

/// Windows already present are tiled by `scan()` (startup and the periodic scan), never launched: a scan must not arm
/// a cover card for them on either orientation, and the adopted window must be tiled like its neighbours.
#[test]
fn scan_adopted_windows_never_get_a_cover() {
    for (orient, mon, cursor, rect) in [
        (
            "landscape",
            "MON0",
            (400, 400),
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 400,
            },
        ),
        (
            "portrait",
            "MON2",
            (-700, 800),
            Rect {
                x: -1200,
                y: 500,
                w: 700,
                h: 500,
            },
        ),
    ] {
        let case = format!("scan-adopted window on {mon} ({orient}) at reduced motion");
        let mut h = SimHarness::with_setup(three_monitor_rig(), motion_cfg(true), |sim| {
            sim.os_animations = false;
            three_per_monitor(sim);
        });
        assert!(
            h.engine.covering.is_empty(),
            "{case}: expected the startup scan to arm no cover; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            h.desktop
                .0
                .lock()
                .unwrap()
                .scenes
                .iter()
                .all(|s| s.covered.is_empty()),
            "{case}: expected no startup scene to cover a scanned window; observed {:?}",
            h.desktop
                .0
                .lock()
                .unwrap()
                .scenes
                .iter()
                .map(|s| s.covered.clone())
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>()
        );

        // The window appears without a SHOW event reaching Planor; the periodic scan adopts it.
        h.desktop.0.lock().unwrap().cursor = cursor;
        let before = scene_count(&h);
        let id = h
            .desktop
            .0
            .lock()
            .unwrap()
            .add_window(SimWindow::new(0, rect));
        h.engine.scan();
        assert!(
            !h.engine.covering.contains_key(&id),
            "{case}: expected the scan NOT to arm a cover for {id}; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            h.engine.strips.values().any(|s| s.locate(id).is_some()),
            "{case}: expected the scan to tile {id}"
        );
        h.settle();
        assert!(
            h.engine.strips[&(1, mon.to_string())].locate(id).is_some(),
            "{case}: expected {id} to be tiled on {mon}"
        );
        let covered_after: Vec<Vec<isize>> = h.desktop.0.lock().unwrap().scenes[before..]
            .iter()
            .map(|s| s.covered.clone())
            .filter(|c| !c.is_empty())
            .collect();
        assert!(
            covered_after.is_empty(),
            "{case}: expected no scene after the scan to cover {id}; observed covered lists {covered_after:?}"
        );
        assert_no_window_lost(&h, &case);
        assert_layout_sound(&h, &case);
        h.stop_clean();
    }
}

/// A window dropped on another monitor is transferred, not launched, and the destination still needs hiding until
/// it has resized there: the card is armed for the transferred window on both orientations and not for the
/// neighbour already on the destination.
#[test]
fn cross_monitor_transfer_gets_the_cover_on_both_orientations() {
    for (case, from_id, from_rect_src, to_mon, dest_neighbour) in [
        (
            "101 MON0 landscape -> MON2 portrait",
            101isize,
            301isize,
            "MON2",
            301isize,
        ),
        (
            "301 MON2 portrait -> MON0 landscape",
            301isize,
            101isize,
            "MON0",
            101isize,
        ),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, "MON2");
        to_start(&mut h, "MON0");
        assert!(
            h.engine.strips[&(1, to_mon.to_string())].in_view(dest_neighbour),
            "{case}: precondition: destination neighbour {dest_neighbour} is in view on {to_mon}"
        );
        let r = h.rect(from_rect_src);
        mouse_drag(&mut h, from_id, (r.x + r.w * 3 / 8, r.y + r.h * 3 / 8));
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, from_id));
        assert!(
            h.engine.covering.contains_key(&from_id),
            "{case}: expected the transfer to arm the cover card for {from_id}; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            !h.engine.covering.contains_key(&dest_neighbour),
            "{case}: expected the destination neighbour {dest_neighbour} not to be covered; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        h.settle();
        assert!(
            h.engine.strips[&(1, to_mon.to_string())]
                .locate(from_id)
                .is_some(),
            "{case}: expected {from_id} to be in the {to_mon} strip; observed strips {:?}",
            h.engine
                .strips
                .iter()
                .filter(|(_, s)| s.locate(from_id).is_some())
                .map(|(k, _)| k.clone())
                .collect::<Vec<_>>()
        );
        let covered = covered_ids(&h);
        assert!(
            covered.contains(&from_id),
            "{case}: expected the scene to draw the card over {from_id}; observed covered {covered:?}"
        );
        assert!(
            !covered.contains(&dest_neighbour),
            "{case}: expected the card not to be drawn over {dest_neighbour}; observed covered {covered:?}"
        );
        assert_no_window_lost(&h, &case);
        assert_layout_sound(&h, &case);
        h.stop_clean();
    }
}

/// `animation.placeholder = false` removes the card completely: at reduced motion a new window on either
/// orientation gets neither a cover entry nor a sprite, and it is still tiled in its slot with a sound layout.
#[test]
fn placeholder_false_disables_the_cover_under_reduced_motion() {
    for (orient, mon, cursor, rect) in [
        (
            "landscape",
            "MON0",
            (400, 400),
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 400,
            },
        ),
        (
            "portrait",
            "MON2",
            (-700, 800),
            Rect {
                x: -1200,
                y: 500,
                w: 700,
                h: 500,
            },
        ),
    ] {
        let case = format!("placeholder=false newborn on {mon} ({orient}) at reduced motion");
        let mut cfg = motion_cfg(true);
        cfg["animation"]["placeholder"] = toml::Value::Boolean(false);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, |sim| {
            sim.os_animations = false;
            three_per_monitor(sim);
        });
        h.desktop.0.lock().unwrap().cursor = cursor;
        let before = scene_count(&h);
        let id = h
            .desktop
            .0
            .lock()
            .unwrap()
            .add_window(SimWindow::new(0, rect));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        assert!(
            h.engine.covering.is_empty(),
            "{case}: expected placeholder=false to arm no cover for {id}; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        h.settle();
        assert!(
            h.engine.strips[&(1, mon.to_string())].locate(id).is_some(),
            "{case}: expected {id} to be tiled on {mon} anyway"
        );
        assert!(
            sprites_since(&h, before).iter().all(|s| s.id != id),
            "{case}: expected no sprite for {id}; observed {:?}",
            sprites_since(&h, before)
        );
        let covered = covered_ids(&h);
        assert!(
            !covered.contains(&id),
            "{case}: expected no card over {id} in the scene; observed covered {covered:?}"
        );
        assert_no_window_lost(&h, &case);
        assert_layout_sound(&h, &case);
        h.stop_clean();
    }
}

/// Five windows opened back to back under reduced motion (SHOW events with no settle between them) each get their
/// own cover entry with its own start time; one settle later every one of them is tiled, drawn under its card, no
/// two overlap, and no sprite was emitted for any of them.
#[test]
fn five_windows_opened_back_to_back_each_get_their_own_cover() {
    let case = "five newborns 102..106 back to back at reduced motion";
    let mut h = anim_rig_with_motion(motion_cfg(true), false);
    let before = scene_count(&h);
    let ids = [102isize, 103, 104, 105, 106];
    for id in ids {
        let w = anim_new_window(&mut h, id);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    }
    for id in ids {
        assert!(
            h.engine.covering.contains_key(&id),
            "{case}: expected window {id} to have its own cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
    }
    h.settle();
    for id in ids {
        assert!(
            h.engine.covering.contains_key(&id),
            "{case}: expected window {id} to keep its cover entry after the first settle; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            h.engine.strips.values().any(|s| s.locate(id).is_some()),
            "{case}: expected window {id} to be tiled"
        );
    }
    let sprites = sprites_since(&h, before);
    assert!(
        sprites.is_empty(),
        "{case}: expected no sprites under reduced motion; observed {sprites:?}"
    );
    let covered = covered_ids(&h);
    let mut want = ids.to_vec();
    want.sort_unstable();
    let mut got = covered.clone();
    got.sort_unstable();
    assert_eq!(
        got, want,
        "{case}: expected the scene to draw a card over each of {want:?}; observed covered {covered:?}"
    );
    assert_no_window_lost(&h, case);
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// A newborn destroyed before its card has ended loses its cover entry at once: the destroyed window is not drawn
/// covered and the other four newborns keep their cards.
#[test]
fn destroying_a_newborn_before_its_cover_ends_removes_the_cover_entry() {
    let case = "destroy 104 before its card ends";
    let mut h = anim_rig_with_motion(motion_cfg(true), false);
    let ids = [102isize, 103, 104, 105, 106];
    for id in ids {
        let w = anim_new_window(&mut h, id);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    }
    h.settle();
    assert!(
        h.engine.covering.contains_key(&104),
        "{case}: precondition: 104 has a cover entry before the destroy"
    );
    h.desktop.0.lock().unwrap().windows.remove(&104);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 104));
    assert!(
        !h.engine.covering.contains_key(&104),
        "{case}: expected the destroy to remove the cover entry of 104; observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    h.settle();
    let covered = covered_ids(&h);
    assert!(
        !covered.contains(&104),
        "{case}: expected the destroyed window 104 not to be drawn covered; observed covered {covered:?}"
    );
    for id in [102isize, 103, 105, 106] {
        assert!(
            h.engine.covering.contains_key(&id),
            "{case}: expected newborn {id} to keep its cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            covered.contains(&id),
            "{case}: expected newborn {id} still to be drawn covered; observed covered {covered:?}"
        );
        assert!(
            h.engine.strips.values().any(|s| s.locate(id).is_some()),
            "{case}: expected live window {id} to stay tiled"
        );
    }
    assert_no_window_lost(&h, case);
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// A newborn minimized before its card has ended loses its cover entry at once and leaves the strip; the remaining
/// newborns keep their cards, focus stays on a managed, non-minimized window, and the layout holds no overlap.
#[test]
fn minimizing_a_newborn_before_its_cover_ends_removes_the_cover_entry() {
    let case = "minimize 103 and 105 before their cards end";
    let mut h = anim_rig_with_motion(motion_cfg(true), false);
    let ids = [102isize, 103, 104, 105, 106];
    for id in ids {
        let w = anim_new_window(&mut h, id);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    }
    h.settle();
    for id in [103isize, 105] {
        assert!(
            h.engine.covering.contains_key(&id),
            "{case}: precondition: {id} has a cover entry before the minimize"
        );
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&id).unwrap();
            w.iconic = true;
            w.visible = false;
        }
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, id));
        assert!(
            !h.engine.covering.contains_key(&id),
            "{case}: expected the minimize of {id} to remove its cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        h.settle();
        let covered = covered_ids(&h);
        assert!(
            !covered.contains(&id),
            "{case}: expected the minimized window {id} not to be drawn covered; observed covered {covered:?}"
        );
        assert!(
            !h.engine.strips.values().any(|s| s.locate(id).is_some()),
            "{case}: expected the minimized window {id} to leave the strip"
        );
    }
    let covered = covered_ids(&h);
    for id in [102isize, 104, 106] {
        assert!(
            h.engine.covering.contains_key(&id),
            "{case}: expected newborn {id} to keep its cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            covered.contains(&id),
            "{case}: expected newborn {id} still to be drawn covered; observed covered {covered:?}"
        );
    }
    assert!(
        !h.desktop.is_iconic(
            h.engine.strips[&(h.engine.desktop.unwrap(), h.engine.active.clone())]
                .active()
                .unwrap()
        ),
        "{case}: expected focus to rest on a window that is not minimized"
    );
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// The cover-and-sprite rule at every combination of the Windows reduced-motion setting and
/// `follow_reduced_motion`: an animated open owns the window (sprite, no card) and a reduced-motion open is covered
/// with no sprite. A card is armed for the same window id, never for a neighbour.
#[test]
fn animated_open_never_creates_a_cover_entry() {
    let case = "animated opens 102 and 103 with Windows animations on";
    let mut h = anim_rig(anim_cfg());
    let before = scene_count(&h);
    for id in [102isize, 103] {
        let w = anim_new_window(&mut h, id);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
        assert!(
            !h.engine.covering.contains_key(&id),
            "{case}: expected the animated open of {id} not to arm a cover entry; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            h.engine
                .anim
                .pending()
                .iter()
                .any(|r| r.id == id && r.effect == planor::anim::Effect::Open),
            "{case}: expected an Open animation request for {id}; observed pending {:?}",
            h.engine.anim.pending()
        );
        h.settle();
        assert!(
            !h.engine.covering.contains_key(&id),
            "{case}: expected no cover entry for {id} after the settle; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        let covered = covered_ids(&h);
        assert!(
            !covered.contains(&id),
            "{case}: expected the scene not to draw a card over {id}; observed covered {covered:?}"
        );
    }
    let opens: Vec<isize> = sprites_since(&h, before)
        .into_iter()
        .filter(|s| s.effect == planor::anim::Effect::Open)
        .map(|s| s.id)
        .collect();
    assert_eq!(
        opens,
        vec![102, 103],
        "{case}: expected one Open sprite per new window; observed {opens:?}"
    );
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// A window restored from the taskbar is not a launch: with animations on the restore plays its own Restore sprite
/// and arms no card. (At reduced motion see the next-but-one test.)
#[test]
fn restoring_a_window_from_the_taskbar_is_not_covered_like_a_launch() {
    // Case 1: animations on, Windows animations on. Open -> sprite, minimize -> sprite, restore -> Restore sprite.
    {
        let case = "animated open/minimize/restore of 102 with Windows animations on";
        let mut h = anim_rig(anim_cfg());
        let before = scene_count(&h);
        open_window(&mut h, 102);
        let sprites = sprites_since(&h, before);
        assert!(
            sprites
                .iter()
                .any(|s| s.id == 102 && s.effect == planor::anim::Effect::Open),
            "{case}: expected an Open sprite for 102; observed {sprites:?}"
        );
        assert!(
            !h.engine.covering.contains_key(&102),
            "{case}: expected no cover entry for the animated open of 102; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        let before = scene_count(&h);
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&102).unwrap();
            w.iconic = true;
            w.visible = false;
        }
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
        h.settle();
        assert!(
            !h.engine.covering.contains_key(&102),
            "{case}: expected the minimize to leave no cover entry for 102; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&102).unwrap();
            w.iconic = false;
            w.visible = true;
        }
        h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 102));
        h.settle();
        let sprites = sprites_since(&h, before);
        assert!(
            sprites
                .iter()
                .any(|s| s.id == 102 && s.effect == planor::anim::Effect::Restore),
            "{case}: expected a Restore sprite for 102; observed {sprites:?}"
        );
        assert!(
            !h.engine.covering.contains_key(&102),
            "{case}: expected the animated restore not to arm a cover entry for 102; observed covering keys {:?}",
            h.engine.covering.keys().collect::<Vec<_>>()
        );
        assert!(
            !covered_ids(&h).contains(&102),
            "{case}: expected no card over the restored 102 in the scene; observed covered {:?}",
            covered_ids(&h)
        );
        assert_no_window_lost(&h, case);
        assert_layout_sound(&h, case);
        h.stop_clean();
    }
}

/// OPEN OWNER QUESTION, characterised as it behaves today: at reduced motion no Restore sprite plays, and the
/// restored window gets the same dark card as a launch while Planor moves it into its slot (it hides the move). The
/// independent audit asked whether a restore should be covered at all; until the owner decides, this test pins the
/// current behaviour so a change is deliberate. (Win+W 2026-12-11 #7, a Chrome restore in a reduced-motion session,
/// had cover=1 in its trace; the note is not proven to be this card.)
#[test]
fn at_reduced_motion_a_restored_window_is_covered_while_it_moves_into_its_slot_today() {
    let case = "reduced-motion open/minimize/restore of 102";
    let mut h = anim_rig_with_motion(motion_cfg(true), false);
    open_window(&mut h, 102);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.iconic = true;
        w.visible = false;
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    assert!(
        !h.engine.covering.contains_key(&102),
        "{case}: the minimize must remove the cover entry of 102; observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    let before_restore = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.iconic = false;
        w.visible = true;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 102));
    assert!(
        h.engine.covering.contains_key(&102),
        "{case}: today a reduced-motion restore arms the card (see the doc comment); observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    h.settle();
    assert!(
        sprites_since(&h, before_restore).is_empty(),
        "{case}: no sprite under reduced motion"
    );
    assert!(
        h.engine.strips.values().any(|s| s.locate(102).is_some()),
        "{case}: the restored window 102 must be tiled again"
    );
    assert_no_window_lost(&h, case);
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// An animated taskbar restore owns the window and drops any cover entry still armed for it (white-box: the entry
/// is placed directly, as the launch would have left it within the 500 ms retain).
#[test]
fn animated_taskbar_restore_removes_an_armed_cover_entry() {
    let case = "animated restore of 102 with a cover entry still armed";
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.iconic = true;
        w.visible = false;
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    // White-box: the cover entry a launch had armed and that has not ended yet.
    h.engine.covering.insert(102, Instant::now());
    let before = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.iconic = false;
        w.visible = true;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 102));
    assert!(
        h.engine
            .anim
            .pending()
            .iter()
            .any(|r| r.id == 102 && r.effect == planor::anim::Effect::Restore),
        "{case}: expected the restore to be an animated Restore request; observed pending {:?}",
        h.engine.anim.pending()
    );
    assert!(
        !h.engine.covering.contains_key(&102),
        "{case}: expected the animated restore to remove the cover entry of 102; observed covering keys {:?}",
        h.engine.covering.keys().collect::<Vec<_>>()
    );
    h.settle();
    let sprites = sprites_since(&h, before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == 102 && s.effect == planor::anim::Effect::Restore),
        "{case}: expected a Restore sprite for 102; observed {sprites:?}"
    );
    assert!(
        !covered_ids(&h).contains(&102),
        "{case}: expected no card over the restored 102 in the scene; observed covered {:?}",
        covered_ids(&h)
    );
    assert_layout_sound(&h, case);
    h.stop_clean();
}

/// Pause and Stop both give the user's Windows animation setting back (the global fallback is applied once and
/// undone), a repeated Pause leaves it restored, and the next open after a Resume applies the fallback again.
#[test]
fn stop_and_pause_restore_the_windows_animation_settings_and_the_next_open_reapplies_them() {
    // An empty monitor, so nothing has applied the fallback before the first open.
    let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), |sim| {
        sim.os_animations = true;
    });
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.os_animations,
            "precondition: expected Windows animations on before the first open; observed os_animations=false"
        );
        assert!(
            !g.global_animations_disabled,
            "precondition: expected no global fallback applied before the first open; observed global_animations_disabled=true"
        );
    }
    assert!(
        !h.engine.anim_global_applied,
        "precondition: expected anim_global_applied=false before the first open"
    );
    open_window(&mut h, 102);
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.global_animations_disabled,
            "first open 102: expected the global fallback to disable the native animations; observed global_animations_disabled=false"
        );
        assert!(
            !g.os_animations,
            "first open 102: expected the fallback to read as Windows animations off; observed os_animations=true"
        );
        assert!(
            g.transitions_disabled.contains(&102),
            "first open 102: expected the per-window switch on 102; observed {:?}",
            g.transitions_disabled
        );
    }
    assert!(
        h.engine.anim_global_applied,
        "first open 102: expected anim_global_applied=true after the fallback ran"
    );

    // Pause gives the user's settings back.
    h.cmd(Command::Pause);
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            !g.global_animations_disabled,
            "pause: expected restore_native_animations_globally to clear global_animations_disabled; observed true"
        );
        assert!(
            g.os_animations,
            "pause: expected Windows animations to be restored to on; observed false"
        );
    }
    assert!(
        !h.engine.anim_global_applied,
        "pause: expected anim_global_applied=false once the settings were given back"
    );
    // A second pause with nothing applied must not switch anything again.
    h.cmd(Command::Pause);
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            !g.global_animations_disabled && g.os_animations,
            "second pause: expected the restored state to stay (global_animations_disabled=false, os_animations=true); observed {}/{}",
            g.global_animations_disabled,
            g.os_animations
        );
    }
    assert!(
        !h.engine.anim_global_applied,
        "second pause: expected anim_global_applied to stay false"
    );

    // Resume: the next open applies the fallback again.
    h.cmd(Command::Resume);
    h.settle();
    open_window(&mut h, 103);
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.global_animations_disabled && !g.os_animations,
            "open 103 after resume: expected the global fallback to be applied again; observed global_animations_disabled={} os_animations={}",
            g.global_animations_disabled,
            g.os_animations
        );
        assert!(
            g.transitions_disabled.contains(&103),
            "open 103 after resume: expected the per-window switch on 103; observed {:?}",
            g.transitions_disabled
        );
    }
    assert!(
        h.engine.anim_global_applied,
        "open 103 after resume: expected anim_global_applied=true again"
    );

    // Stop (not only Pause) gives the user's settings back.
    h.stop_clean();
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            !g.global_animations_disabled,
            "stop: expected Command::Stop to call restore_native_animations and clear global_animations_disabled; observed true"
        );
        assert!(
            g.os_animations,
            "stop: expected Windows animations to be on again after the stop; observed false"
        );
    }
    assert!(
        !h.engine.anim_global_applied,
        "stop: expected anim_global_applied=false after the stop"
    );
}

// ---- 30 / 60 / 90 / 120 / 144 / 240 Hz card timing ----

/// The card waits at every refresh rate: two frames of minimum hold and three of settle, clamped to 16..40 ms and
/// 24..48 ms (so never longer than the old fixed 40 and 48 ms and never shorter than one 60 Hz frame), spinner delay,
/// fade and hard cap unchanged, and a refresh period that is not a number in 1..100 ms counting as 60 Hz.
#[test]
fn cover_config_waits_are_two_and_three_frames_within_the_old_caps_at_every_refresh_rate() {
    let old = planor::cover::CoverConfig::default();
    assert_eq!(
        (
            old.min_hold_ms,
            old.settle_ms,
            old.spinner_delay_ms,
            old.spinner_fade_ms,
            old.max_ms
        ),
        (40, 48, 120, 100, 320),
        "expected the default (old fixed) card waits 40/48 ms, spinner 120/100 ms and cap 320 ms; observed {:?}",
        old
    );
    for (hz, hold, settle) in [
        (30.0, 40u64, 48u64),
        (60.0, 34, 48),
        (90.0, 23, 34),
        (120.0, 17, 25),
        (144.0, 16, 24),
        (240.0, 16, 24),
    ] {
        let c = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
        assert_eq!(
            (c.min_hold_ms, c.settle_ms),
            (hold, settle),
            "{hz} Hz: expected the minimum hold and settle to be two and three frames clamped to 16..40 and 24..48 ms (hold {} ms, settle {} ms); observed hold {} ms settle {} ms",
            hold,
            settle,
            c.min_hold_ms,
            c.settle_ms
        );
        assert_eq!(
            (c.spinner_delay_ms, c.spinner_fade_ms, c.max_ms),
            (old.spinner_delay_ms, old.spinner_fade_ms, old.max_ms),
            "{hz} Hz: expected the spinner delay, fade and hard cap to stay {}/{}/{} ms; observed {}/{}/{} ms",
            old.spinner_delay_ms,
            old.spinner_fade_ms,
            old.max_ms,
            c.spinner_delay_ms,
            c.spinner_fade_ms,
            c.max_ms
        );
        assert!(
            c.min_hold_ms <= old.min_hold_ms && c.settle_ms <= old.settle_ms,
            "{hz} Hz: expected the waits never to exceed the old 40 and 48 ms; observed {} and {} ms",
            c.min_hold_ms,
            c.settle_ms
        );
        assert!(
            c.min_hold_ms >= 16 && c.settle_ms >= 24,
            "{hz} Hz: expected the waits never below one 60 Hz frame (16 ms) and 24 ms settle; observed {} and {} ms",
            c.min_hold_ms,
            c.settle_ms
        );
        let frame_ms = 1000.0 / hz;
        let two = 2.0 * frame_ms;
        if two <= 40.0 {
            assert!(
                c.min_hold_ms as f64 >= two,
                "{hz} Hz: expected the minimum hold to cover two frames ({two:.2} ms); observed {} ms",
                c.min_hold_ms
            );
        } else {
            assert_eq!(
                c.min_hold_ms, 40,
                "{hz} Hz: two frames ({two:.2} ms) exceed the old 40 ms hold, expected the cap; observed {} ms",
                c.min_hold_ms
            );
        }
        let three = 3.0 * frame_ms;
        if three <= 48.0 {
            assert!(
                c.settle_ms as f64 >= three,
                "{hz} Hz: expected the settle to cover three frames ({three:.2} ms); observed {} ms",
                c.settle_ms
            );
        } else {
            assert_eq!(
                c.settle_ms, 48,
                "{hz} Hz: three frames ({three:.2} ms) exceed the old 48 ms settle, expected the cap; observed {} ms",
                c.settle_ms
            );
        }
    }
    // Garbage refresh periods count as 60 Hz.
    let c60 = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / 60.0);
    for (label, us) in [
        ("zero", 0.0),
        ("negative", -16_667.0),
        ("NaN", f64::NAN),
        ("infinity", f64::INFINITY),
        ("1 us", 1.0),
        ("999 us", 999.0),
        ("100001 us", 100_001.0),
        ("1 s", 1_000_000.0),
    ] {
        let c = planor::cover::CoverConfig::for_refresh_us(us);
        assert_eq!(
            (c.min_hold_ms, c.settle_ms),
            (c60.min_hold_ms, c60.settle_ms),
            "refresh period {label} ({us} us) is outside 1..100 ms and must count as 60 Hz (hold {} ms, settle {} ms); observed hold {} ms settle {} ms",
            c60.min_hold_ms,
            c60.settle_ms,
            c.min_hold_ms,
            c.settle_ms
        );
    }
    // Both accepted ends of the range: 1000 us (1000 Hz) hits the floor, 100000 us (10 Hz) hits the old caps.
    let fast = planor::cover::CoverConfig::for_refresh_us(1_000.0);
    assert_eq!(
        (fast.min_hold_ms, fast.settle_ms),
        (16, 24),
        "1000 us refresh: expected the 16/24 ms floor; observed {}/{} ms",
        fast.min_hold_ms,
        fast.settle_ms
    );
    let slow = planor::cover::CoverConfig::for_refresh_us(100_000.0);
    assert_eq!(
        (slow.min_hold_ms, slow.settle_ms),
        (40, 48),
        "100000 us refresh: expected the 40/48 ms cap; observed {}/{} ms",
        slow.min_hold_ms,
        slow.settle_ms
    );
}

/// Simulated frame loops at 30, 60, 90, 120, 144 and 240 Hz: the card stays until the window has landed with a
/// matching picture size (or the settle time after landing), never ends before the minimum hold, ends on the first
/// frame at or after that moment, is active on at least two frames (never a one-frame flash) and never outlasts the
/// old 40 ms hold or 48 ms settle on a window that landed at once.
#[test]
fn cover_card_ends_on_the_frame_the_window_has_landed_at_30_60_90_120_144_240_hz() {
    for hz in [30.0, 60.0, 90.0, 120.0, 144.0, 240.0] {
        for (label, landing) in [
            (
                "landed at 0 ms with size match",
                Landing::At {
                    ms: 0,
                    size_matches: true,
                },
            ),
            (
                "landed at 0 ms without size match",
                Landing::At {
                    ms: 0,
                    size_matches: false,
                },
            ),
            (
                "landed at 30 ms",
                Landing::At {
                    ms: 30,
                    size_matches: false,
                },
            ),
            (
                "landed at 100 ms",
                Landing::At {
                    ms: 100,
                    size_matches: false,
                },
            ),
        ] {
            let end = check_landed_case(hz, landing, label);
            let cfg = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
            assert!(
                end.ms >= cfg.min_hold_ms,
                "{label} at {hz} Hz: expected the card to last at least the minimum hold {} ms; observed it gone at {} ms on frame {}",
                cfg.min_hold_ms,
                end.ms,
                end.index
            );
        }
    }
}

/// The frame on which the card ends never moves earlier as the window lands later: landed at once with a matching
/// size, landed at once without, 30 ms, 100 ms, 250 ms and never landing are non-decreasing end times at every
/// refresh rate, and only the never-landing case reaches the 320 ms cap.
#[test]
fn cover_card_end_time_is_monotone_in_the_landing_time_at_every_refresh_rate() {
    let landings = [
        (
            "landed at 0 ms with size match",
            Landing::At {
                ms: 0,
                size_matches: true,
            },
        ),
        (
            "landed at 0 ms without size match",
            Landing::At {
                ms: 0,
                size_matches: false,
            },
        ),
        (
            "landed at 30 ms",
            Landing::At {
                ms: 30,
                size_matches: false,
            },
        ),
        (
            "landed at 100 ms",
            Landing::At {
                ms: 100,
                size_matches: false,
            },
        ),
        (
            "landed at 250 ms",
            Landing::At {
                ms: 250,
                size_matches: false,
            },
        ),
        ("never landed", Landing::Never),
    ];
    for hz in [30.0, 60.0, 90.0, 120.0, 144.0, 240.0] {
        let cfg = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
        let ends: Vec<CardEnd> = landings
            .iter()
            .map(|(label, landing)| {
                let frames = run_card(cfg, hz, *landing);
                card_end(&frames, &format!("{label} at {hz} Hz"))
            })
            .collect();
        for i in 1..ends.len() {
            let (prev_label, cur_label) = (landings[i - 1].0, landings[i].0);
            assert!(
                ends[i].ms >= ends[i - 1].ms,
                "{hz} Hz: expected the card end time to be non-decreasing in the landing time; observed {prev_label} ended at {} ms (frame {}) but {cur_label} ended earlier at {} ms (frame {})",
                ends[i - 1].ms,
                ends[i - 1].index,
                ends[i].ms,
                ends[i].index
            );
        }
        for (i, (label, landing)) in landings.iter().enumerate() {
            let is_never = matches!(landing, Landing::Never);
            assert_eq!(
                ends[i].timed_out, is_never,
                "{hz} Hz: expected timed_out = {is_never} for the case '{label}'; observed {} at {} ms (frame {})",
                ends[i].timed_out, ends[i].ms, ends[i].index
            );
            if is_never {
                assert!(
                    ends[i].ms >= cfg.max_ms,
                    "{hz} Hz: expected the never-landing case to reach the {} ms cap; observed it ended at {} ms (frame {})",
                    cfg.max_ms,
                    ends[i].ms,
                    ends[i].index
                );
            } else {
                assert!(
                    ends[i].ms < cfg.max_ms,
                    "{hz} Hz: expected the case '{label}' to end before the {} ms cap; observed {} ms (frame {})",
                    cfg.max_ms,
                    ends[i].ms,
                    ends[i].index
                );
            }
        }
    }
}

/// A window that never lands keeps the card, with the spinner fading in after 120 ms and fully drawn by 220 ms, on
/// every frame until the 320 ms cap, where the card ends with `timed_out` set; `timed_out` is false before the cap.
#[test]
fn cover_card_for_a_window_that_never_lands_keeps_the_spinner_until_the_320_ms_cap() {
    for hz in [30.0, 60.0, 90.0, 120.0, 144.0, 240.0] {
        let cfg = planor::cover::CoverConfig::for_refresh_us(1_000_000.0 / hz);
        let frame_ms = 1000.0 / hz;
        let case = format!("never-landing window at {hz} Hz");
        let frames = run_card(cfg, hz, Landing::Never);
        let end = card_end(&frames, &case);
        assert!(
            end.timed_out,
            "{case}: expected the card to report timed_out when it ends at the cap; observed timed_out=false on frame {} at {} ms",
            end.index, end.ms
        );
        assert!(
            end.ms >= cfg.max_ms,
            "{case}: expected the card to stay until the {} ms cap; observed it gone at {} ms (frame {})",
            cfg.max_ms,
            end.ms,
            end.index
        );
        assert!(
            (end.ms as f64) < cfg.max_ms as f64 + frame_ms + 0.5,
            "{case}: expected the card to end on the first frame at or after the {} ms cap (one frame is {frame_ms:.2} ms); observed {} ms (frame {})",
            cfg.max_ms,
            end.ms,
            end.index
        );
        for f in &frames[..end.index] {
            assert!(
                f.active && !f.timed_out,
                "{case}: expected the card active and not timed out on every frame before the cap; observed active={} timed_out={} on frame {} at {} ms",
                f.active,
                f.timed_out,
                f.index,
                f.ms
            );
            if f.ms < cfg.spinner_delay_ms {
                assert_eq!(
                    f.spinner_alpha, 0.0,
                    "{case}: expected no spinner before {} ms; observed alpha {} on frame {} at {} ms",
                    cfg.spinner_delay_ms, f.spinner_alpha, f.index, f.ms
                );
            } else if f.ms >= cfg.spinner_delay_ms + cfg.spinner_fade_ms {
                assert!(
                    (f.spinner_alpha - 1.0).abs() < 1e-6,
                    "{case}: expected a fully faded-in spinner from {} ms on; observed alpha {} on frame {} at {} ms",
                    cfg.spinner_delay_ms + cfg.spinner_fade_ms,
                    f.spinner_alpha,
                    f.index,
                    f.ms
                );
            }
        }
        for f in &frames[end.index..] {
            assert!(
                f.timed_out,
                "{case}: expected timed_out to stay set once the cap has ended the card; observed false on frame {} at {} ms",
                f.index, f.ms
            );
        }
        let at = |ms: u64| planor::cover::eval_cover(cfg, ms, None, false).spinner_alpha;
        assert_eq!(
            at(120),
            0.0,
            "{case}: expected the spinner alpha at 120 ms to be 0; observed {}",
            at(120)
        );
        assert!(
            (at(170) - 0.5).abs() < 1e-6,
            "{case}: expected the spinner alpha at 170 ms (half of the 100 ms fade) to be 0.5; observed {}",
            at(170)
        );
        assert!(
            (at(250) - 1.0).abs() < 1e-6,
            "{case}: expected the spinner alpha at 250 ms to be 1; observed {}",
            at(250)
        );
        // The card renderer sees timed_out only from the cap: at 319 ms the card is still active.
        let just_before = planor::cover::eval_cover(cfg, cfg.max_ms - 1, None, false);
        assert!(
            just_before.active && !just_before.timed_out,
            "{case}: expected the card still active at {} ms (one ms before the cap); observed active={} timed_out={}",
            cfg.max_ms - 1,
            just_before.active,
            just_before.timed_out
        );
    }
}

// ---- pacing at 30 / 60 / 120 / 240 Hz and with garbage input ----

/// `clamp_hz` accepts 10..=1000 Hz and rejects garbage; `effective_refresh_us` prefers DWM's period when it is in
/// 1..100 ms, else the monitor's mode, else 60 Hz, at 30/60/120/240 Hz and with garbage in either input.
#[test]
fn pacing_clamp_hz_and_effective_refresh_us_at_30_60_120_240_hz_and_garbage() {
    use planor::pacing;
    for hz in [30.0, 60.0, 120.0, 240.0] {
        assert_eq!(
            pacing::clamp_hz(hz),
            Some(hz),
            "{hz} Hz must be accepted by clamp_hz; observed None"
        );
        assert_us_close(
            pacing::period_us(hz),
            1_000_000.0 / hz,
            &format!("period_us({hz} Hz)"),
        );
    }
    assert_eq!(
        pacing::clamp_hz(10.0),
        Some(10.0),
        "10 Hz is the lowest accepted rate; observed {:?}",
        pacing::clamp_hz(10.0)
    );
    assert_eq!(
        pacing::clamp_hz(1000.0),
        Some(1000.0),
        "1000 Hz is the highest accepted rate; observed {:?}",
        pacing::clamp_hz(1000.0)
    );
    for (label, hz) in [
        ("zero", 0.0),
        ("negative", -60.0),
        ("below range", 9.99),
        ("above range", 1000.5),
        ("NaN", f64::NAN),
        ("infinity", f64::INFINITY),
        ("negative infinity", f64::NEG_INFINITY),
    ] {
        assert_eq!(
            pacing::clamp_hz(hz),
            None,
            "clamp_hz({label} = {hz}) must be rejected; observed {:?}",
            pacing::clamp_hz(hz)
        );
    }
    for hz in [30.0, 60.0, 120.0, 240.0] {
        assert_us_close(
            pacing::effective_refresh_us(None, Some(hz)),
            1_000_000.0 / hz,
            &format!("effective_refresh_us(dwm=None, monitor={hz} Hz)"),
        );
        assert_eq!(
            pacing::effective_refresh_us(Some(8_333.0), Some(hz)),
            8_333.0,
            "effective_refresh_us(dwm=8333 us, monitor={hz} Hz): expected the DWM period in range to win; observed {}",
            pacing::effective_refresh_us(Some(8_333.0), Some(hz))
        );
        assert_us_close(
            pacing::effective_refresh_us(Some(60_000.0), Some(hz)),
            60_000.0,
            &format!("effective_refresh_us(dwm=60000 us, monitor={hz} Hz)"),
        );
    }
    assert_us_close(
        pacing::effective_refresh_us(None, None),
        1_000_000.0 / 60.0,
        "effective_refresh_us(None, None)",
    );
    assert_us_close(
        pacing::effective_refresh_us(None, Some(60.0)),
        1_000_000.0 / 60.0,
        "effective_refresh_us(None, 60 Hz)",
    );
    for (label, dwm) in [
        ("zero", Some(0.0)),
        ("negative", Some(-8_333.0)),
        ("NaN", Some(f64::NAN)),
        ("infinity", Some(f64::INFINITY)),
        ("999 us", Some(999.0)),
        ("100001 us", Some(100_001.0)),
    ] {
        assert_us_close(
            pacing::effective_refresh_us(dwm, Some(120.0)),
            1_000_000.0 / 120.0,
            &format!("effective_refresh_us(garbage DWM {label}, 120 Hz monitor)"),
        );
        assert_us_close(
            pacing::effective_refresh_us(dwm, None),
            1_000_000.0 / 60.0,
            &format!("effective_refresh_us(garbage DWM {label}, no monitor)"),
        );
    }
    for (label, hz) in [
        ("zero", 0.0),
        ("below range", 5.0),
        ("above range", 5000.0),
        ("NaN", f64::NAN),
    ] {
        assert_us_close(
            pacing::effective_refresh_us(Some(16_667.0), Some(hz)),
            16_667.0,
            &format!("effective_refresh_us(DWM 16667 us, garbage monitor {label})"),
        );
        assert_us_close(
            pacing::effective_refresh_us(None, Some(hz)),
            1_000_000.0 / 60.0,
            &format!("effective_refresh_us(no DWM, garbage monitor {label})"),
        );
    }
}

/// `live_refresh_us` paces to the faster of DWM's composition rate and the fastest monitor's mode, falls back to the
/// other input when one is garbage, then to 60 Hz, and the 60 Hz rig's period gives the 34/48 ms cover card waits.
#[test]
fn pacing_live_refresh_us_is_the_faster_of_dwm_and_the_monitor_at_every_rate_and_garbage() {
    use planor::pacing;
    let p = |hz: f64| 1_000_000.0 / hz;
    let table: [(Option<f64>, f64, f64, &str); 16] = [
        (
            Some(16_667.0),
            120.0,
            p(120.0),
            "DWM 60 Hz vs 120 Hz monitor paces at 120 Hz",
        ),
        (
            Some(16_667.0),
            240.0,
            p(240.0),
            "DWM 60 Hz vs 240 Hz monitor paces at 240 Hz",
        ),
        (
            Some(8_333.0),
            60.0,
            8_333.0,
            "DWM 120 Hz vs 60 Hz monitor paces at the DWM rate",
        ),
        (
            Some(16_667.0),
            60.0,
            p(60.0),
            "DWM 16667 us vs 60 Hz monitor: the shorter period wins",
        ),
        (Some(8_333.0), 120.0, 8_333.0, "both at 120 Hz"),
        (
            None,
            240.0,
            p(240.0),
            "no DWM reading uses the monitor mode",
        ),
        (
            None,
            30.0,
            p(30.0),
            "a panel idling at 30 Hz paces at 30 Hz",
        ),
        (None, 60.0, p(60.0), "no DWM reading on a 60 Hz rig"),
        (
            Some(16_667.0),
            0.0,
            16_667.0,
            "monitor 0 Hz is garbage: uses the DWM period",
        ),
        (
            Some(16_667.0),
            f64::NAN,
            16_667.0,
            "monitor NaN is garbage: uses the DWM period",
        ),
        (
            Some(16_667.0),
            5000.0,
            16_667.0,
            "monitor 5000 Hz is out of range: uses the DWM period",
        ),
        (
            Some(0.0),
            120.0,
            p(120.0),
            "DWM 0 us is garbage: uses the 120 Hz monitor",
        ),
        (
            Some(f64::NAN),
            144.0,
            p(144.0),
            "DWM NaN is garbage: uses the 144 Hz monitor",
        ),
        (
            Some(f64::NAN),
            f64::NAN,
            p(60.0),
            "garbage in both falls back to 60 Hz",
        ),
        (
            Some(99_999_999.0),
            240.0,
            p(240.0),
            "DWM out of range (100 s) uses the 240 Hz monitor",
        ),
        (
            None,
            5.0,
            p(60.0),
            "a rejected 5 Hz monitor falls back to 60 Hz",
        ),
    ];
    for (dwm, hz, want, label) in table {
        let got = pacing::live_refresh_us(dwm, hz);
        assert_us_close(
            got,
            want,
            &format!("live_refresh_us(dwm={dwm:?}, monitor={hz} Hz) [{label}]"),
        );
    }
    // The card config is built from this very period in the renderer.
    for (dwm, hz, want) in [
        (Some(16_667.0), 60.0, (34u64, 48u64)),
        (None, 120.0, (17, 25)),
        (None, 144.0, (16, 24)),
        (None, 240.0, (16, 24)),
        (None, 30.0, (40, 48)),
        (None, f64::NAN, (34, 48)),
    ] {
        let us = pacing::live_refresh_us(dwm, hz);
        let c = planor::cover::CoverConfig::for_refresh_us(us);
        assert_eq!(
            (c.min_hold_ms, c.settle_ms),
            want,
            "live_refresh_us(dwm={dwm:?}, monitor={hz} Hz) = {us} us: expected the card waits {want:?} ms; observed ({}, {}) ms",
            c.min_hold_ms,
            c.settle_ms
        );
    }
}

/// `fast_tick_ms`, `pad_move_min_interval_us` and `settled_capture_delay_100ns` at 30/60/120/240 Hz and with garbage
/// rates: the fast tick never slower than 120 Hz steps and clamped to 3..6 ms, the pad move interval between 2 and
/// 4 ms, and the settled capture delay two refresh periods clamped to 33..120 ms (in 100 ns units).
#[test]
fn pacing_fast_tick_pad_move_and_settled_capture_delay_at_30_60_120_240_hz_and_garbage() {
    use planor::pacing;
    for (hz, want) in [
        (30.0, 5u64),
        (60.0, 5),
        (90.0, 5),
        (120.0, 5),
        (144.0, 5),
        (240.0, 3),
        (1000.0, 3),
    ] {
        assert_eq!(
            pacing::fast_tick_ms(hz),
            want,
            "{hz} Hz: expected fast_tick_ms to be 650/hz rounded and clamped to 3..=6 ms with a 120 Hz floor step ({want} ms); observed {} ms",
            pacing::fast_tick_ms(hz)
        );
    }
    for (label, hz) in [
        ("zero", 0.0),
        ("negative", -60.0),
        ("NaN", f64::NAN),
        ("infinity", f64::INFINITY),
        ("5000 Hz", 5000.0),
    ] {
        assert_eq!(
            pacing::fast_tick_ms(hz),
            pacing::fast_tick_ms(60.0),
            "fast_tick_ms(garbage {label} = {hz}) must equal the 60 Hz value; observed {} vs {} ms",
            pacing::fast_tick_ms(hz),
            pacing::fast_tick_ms(60.0)
        );
        assert_eq!(
            pacing::pad_move_min_interval_us(hz),
            pacing::pad_move_min_interval_us(60.0),
            "pad_move_min_interval_us(garbage {label} = {hz}) must equal the 60 Hz value; observed {} vs {} us",
            pacing::pad_move_min_interval_us(hz),
            pacing::pad_move_min_interval_us(60.0)
        );
    }
    for (hz, want) in [
        (30.0, 4_000u64),
        (60.0, 4_000),
        (90.0, 4_000),
        (120.0, 4_000),
        (144.0, 3_472),
        (240.0, 2_083),
        (1000.0, 2_000),
    ] {
        assert_eq!(
            pacing::pad_move_min_interval_us(hz),
            want,
            "{hz} Hz: expected half a frame clamped to 2000..=4000 us ({want} us); observed {} us",
            pacing::pad_move_min_interval_us(hz)
        );
    }
    for (label, refresh_us, want) in [
        ("30 Hz", 1_000_000.0 / 30.0, 666_667i64),
        ("60 Hz", 1_000_000.0 / 60.0, 333_333),
        ("90 Hz", 1_000_000.0 / 90.0, 330_000),
        ("120 Hz", 1_000_000.0 / 120.0, 330_000),
        ("144 Hz", 1_000_000.0 / 144.0, 330_000),
        ("240 Hz", 1_000_000.0 / 240.0, 330_000),
        ("zero", 0.0, 330_000),
        ("negative", -16_667.0, 330_000),
        ("1 s", 1_000_000.0, 1_200_000),
        ("60 ms", 60_000.0, 1_200_000),
        ("59.999 ms", 59_999.0, 1_199_980),
    ] {
        let got = pacing::settled_capture_delay_100ns(refresh_us);
        assert_eq!(
            got, want,
            "settled_capture_delay_100ns({label} = {refresh_us} us): expected two refresh periods clamped to 33..=120 ms in 100 ns units ({want}); observed {got}"
        );
    }
}
