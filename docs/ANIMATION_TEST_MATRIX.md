# Animation regression test matrix

This inventory maps every animation surface and trigger pathway to the tests that guard it. It is a
systematic map of the reachable code paths, **not** a claim of literal exhaustive coverage: real input
devices, DWM composition timing, display topologies and OS native animations need hardware or live
desktop runs (see [Hardware and environment limits](#hardware-and-environment-limits)).

Pure model: `src/anim.rs` (`Effect`, `Planner`, `resolve`, `sample`, `snap`), tested in `tests/anim.rs`.
Daemon scene planning and sprites: `src/daemon.rs`, simulated in `src/sim_tests.rs`, `src/sim_tests/speed_ops.rs`,
`src/sim_tests/cover_launch.rs`, `src/sim_tests/owner_decisions.rs` and `src/sim_tests/animation_matrix.rs`.
GPU/render handoff and frame checks: `src/render.rs` unit tests and live `tests/scn_animation.rs`.

## Surfaces, triggers and tests

| Surface / action | Effect | Trigger pathways (input or event) | Pure / sim tests | Live tests |
|---|---|---|---|---|
| Open | `Open` | `EVENT_OBJECT_SHOW`, `EVENT_SYSTEM_FOREGROUND` for an untracked window, startup/topology scan, held-birth release after the mouse button is up, monitor under cursor vs focused origin, portrait entry side, empty monitor edge vs underneath neighbour, reduced motion / opt-out / per-effect switch | `tests/anim.rs::a_landscape_window_slides_in_from_above_the_monitor_at_full_size`, `portrait_non_empty_open_and_close_slide_underneath_vertically`, `open_next_to_sliding_full_width_anchor_slides_from_right_edge_not_left`; `sim_tests::anim_open_sends_one_open_sprite_growing_into_the_slot`, `anim_bulk_open_is_capped`, `anim_exclude_apps_keeps_that_programs_native_animation`, `anim_hold_newborn_*`, `cover_launch::*`, `speed_ops::anim_duration_table_open_and_close`, `animation_matrix::open_close_switch_does_not_disable_minimize_restore_or_fullscreen`, `reduced_motion_scope_*`, `animations_on_the_right_monitor_never_move_other_monitors` | `scn_animation::a_new_window_slides_in_from_above_at_full_size`, `open_and_close_never_blank_*`, `a_fast_open_and_close_burst_*` |
| Close | `Close` | `EVENT_OBJECT_HIDE` (real close hides then destroys), `EVENT_OBJECT_DESTROY`, last window on a monitor, grouped member, close during open/minimize/fullscreen, closing a dragged preview | `tests/anim.rs::a_closing_window_slides_back_out_the_way_it_came_in`, `non_empty_close_slides_underneath_neighbour_and_last_close_keeps_edge_slide`; `sim_tests::anim_close_sends_a_close_sprite_from_the_last_rect`, `anim_close_that_hides_before_it_is_destroyed_still_animates`, `anim_close_mid_fullscreen_clears_ghost_tiles_and_reflows_neighbour`, `speed_ops::anim_interrupted_close_during_the_open_animation`, `anim_interrupted_close_during_the_minimize_animation`, `animation_matrix::*` | `scn_animation::a_closing_window_slides_sideways_back_under_its_neighbour`, `closing_two_windows_at_once_never_leaves_a_blank_frame` |
| Minimize / Restore | `Minimize`, `Restore` | `EVENT_SYSTEM_MINIMIZESTART` / `EVENT_SYSTEM_MINIMIZEEND` (+ foreground), taskbar restore, restore during minimize, minimize during restore, restored window placement right of the focused window | `tests/anim.rs::minimize_slides_straight_down_past_the_monitor_without_resizing`, `minimize_goes_down_and_restore_comes_back_up_from_below`; `sim_tests::anim_minimize_then_restore_send_their_own_effects`, `speed_ops::anim_duration_table_minimize_and_restore`, `anim_interrupted_restore_during_the_minimize_animation`, `anim_interrupted_minimize_during_the_restore_animation`; `owner_decisions::a_restored_window_*`; `animation_matrix::minimize_switch_disables_only_minimize_and_restore`, `open_close_switch_does_not_disable_minimize_restore_or_fullscreen`, `a_restored_window_ignores_a_recently_moved_mouse_and_lands_right_of_the_focus` | `scn_animation::minimize_slides_down_past_the_taskbar_and_unminimize_slides_back_up`, `minimize_and_restore_slide_without_blanking_the_neighbour_*` |
| Maximize (column fills the strip) | `FullscreenEnter`, `FullscreenExit` | Pre-empted user triggers (`Event::Maximize`: maximize button, title-bar double-click, Win+Up), programmatic maximize followed by `LOCATIONCHANGE` while zoomed, second trigger restores column and scroll offset, maximize during open animation, toggle before the first scene settles | `win32::maximize_intercept_tests::managed_click_action_maximizes_on_the_button_or_a_caption_double_click`; `sim_tests::a_preempted_maximize_toggles_the_tile_with_its_animation`, `anim_the_maximize_button_resizes_smoothly_and_unmaximize_shrinks_back`, `anim_rapid_maximize_unmaximize_mid_flight_preserves_fullscreen_handoff_and_layout`, `anim_maximize_toggled_before_the_first_scene_settles_restores_the_exact_layout`, `anim_maximize_after_close_and_reopen_expands_on_first_click`, `speed_ops::anim_duration_table_maximize_and_fullscreen_toggle`, `anim_interrupted_maximize_during_the_open_animation`; `animation_matrix::fullscreen_switch_disables_fullscreen_and_preempted_maximize`, `fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly` | `scn_animation::the_maximize_button_resizes_the_window_smoothly_and_back`, `maximize_and_back_at_180_ms`, `maximize_lands_on_the_work_area_and_comes_back_at_1000_ms` |
| Fullscreen (monitor bounds) | `FullscreenEnter`, `FullscreenExit` | App switches to a borderless monitor-sized window with no caption (`LOCATIONCHANGE`), exit back to a captioned window, topmost sync, maximize column first and undo, close/focus/topology during fullscreen, every monitor geometry | `tests/anim.rs::fullscreen_runs_between_the_last_rect_and_the_new_slot`; `sim_tests::anim_fullscreen_enter_and_exit_send_sprites_between_the_tile_and_the_screen`, `anim_fullscreen_stays_instant_when_the_replacement_is_off`, `anim_multi_monitor_negative_x_fullscreen_and_open_close_never_bleed_across_monitors`, `anim_close_mid_fullscreen_clears_ghost_tiles_and_reflows_neighbour`, `sim_tests::sim_focus_stack_move_pin_fullscreen_rejection_holes_desktop_and_panic_exit`, `sim_fullscreen_drops_topmost_on_focus_switch_and_restores_on_return`, `speed_ops::anim_duration_table_maximize_and_fullscreen_toggle`, `anim_interrupted_monitor_change_during_the_fullscreen_animation`; `animation_matrix::fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly`, `fullscreen_switch_disables_fullscreen_and_preempted_maximize` | `scn_animation::fullscreen_grows_the_snapshot_to_the_monitor_and_back`, `entering_fullscreen_never_vanishes_on_landing`, `leaving_fullscreen_returns_the_window_to_its_original_tile`, `accelerated_fullscreen_handoffs_stay_visible_across_repeated_transitions`; `scn_taskbar::fullscreen_covers_taskbar_and_is_scrollable_out`; `scn_video` fullscreen scroll tests |
| Scroll / focus reveal / reflow | scene `scroll` (sprites none unless an open/close overlap) | Keyboard focus keys (`Alt+Left/Right/Up/Down`), wheel over taskbar or border (3-finger wheel modes), touchpad 3-finger scroll (landscape/portrait, momentum/fling), foreground focus on an off-screen tile, click on peek (`Event::Peek`), window insert/close reflow, gap reload | `tests/core.rs::touchpad_scroll_can_reach_the_first_and_last_window`, `focusing_a_visible_window_never_slides_the_strip`, group roll/settle tests; `sim_tests::sim_free_scroll_keeps_exact_offset_and_preserves_border_on_two_column_strip`, `a_three_finger_swipe_still_scrolls_after_an_external_window_had_focus`, `touchpad_three_finger_scroll_flick_and_mid_inertia_cancel_across_four_windows`, `round2_blocking_regressions_half_roll_settle_group_flings`, `recorded_gestures_replay_on_landscape_and_portrait`, `n014_portrait_scrolls_with_vertical_fingers_like_landscape_with_sideways`, `n023_taskbar_wheel_scrolls_the_strip_of_that_monitor_on_both_orientations`, `high_refresh_and_vrr_momentum_steps_smoothly_on_both_orientations`; `animation_matrix::free_scroll_does_not_move_tiles_after_the_fingers_lift_in_either_direction`, `three_finger_vertical_swipe_rolls_a_group_both_ways`, `keyboard_and_wheel_focus_walk_both_directions_on_both_orientations`, `scroll_resize_drag_reflow_and_stack_switch_switches_gate_their_actions`, `reduced_motion_scope_*` | `scn_scroll::scroll_boxes_constant_size`, `scroll_monotonic_and_gapped`, `settled_layout_geometry`, `peek_visible`, `scn_focus::focus_walk_right_then_left_n3`, `focus_walk_right_then_left_n4`, `focus_walk_right_then_left_n5`, `focus_walk_right_then_left_n6`, `click_focus_offscreen` |
| Group / stack switch | scene `stack_switch`, `drag_reflow`; `Open`/`Close` underneath clipped siblings | `Alt+S` group/ungroup, `Alt+Up/Down` member cycle, peek click, four-finger double tap / three wheel clicks group mode, touchpad perpendicular stack commit, drag-and-drop into a group, detach past a quarter, group roll | `tests/core.rs::rolling_a_group_is_continuous_and_settles_on_the_nearest_member`, `group_shrinks_the_column_by_one_fixed_peek_in_landscape`; `tests/anim.rs::tuck_behind_landscape_portrait_and_grouped_fallback`; `sim_tests::grouping_three_windows_into_stack_cycle_peek_maximize_close_and_ungroup`, `grouping_three_windows_via_drag_and_detaching_on_landscape_and_portrait`, `stack_trigger_requests_the_drag_reflow_animation_at_once`, `pad_perpendicular_swipe_commits_group_mode_and_reverse_reverts`, `mouse_group_across_monitors_transfers_and_stacks_only_with_the_modifier`, `animation_matrix::scroll_resize_drag_reflow_and_stack_switch_switches_gate_their_actions` | `scn_focus::stack_cycle`, `scn_drag::a_carried_group_folds_behind_the_dragged_window_without_resizing_it`, `drop_on_center_stacks` |
| Drag / drop reflow | scene `drag_reflow`; sprites on carried window? (drag stays live) | Mouse `MOVESIZESTART`/`MOVESIZEEND`, four-finger pad drag, edge scroll, dwell preview, stack-entry modifier/perpendicular swipe, release before quarter, cross-monitor drop, cancel/Escape, torn-off tab held until button release | `sim_tests::same_monitor_drop_animates_and_release_near_edge_does_not_scroll`, `n012_mouse_drop_tiles_beside_past_three_quarters_and_stacks_only_with_the_modifier`, `drag_box_*`, `group_mode_*`, `a_held_drag_never_drops_by_itself`, `tearoff::*`, `drag_one_big_move_and_ten_small_ticks_reach_the_same_layout`, `speed_ops::drag_reorder_slow_normal_fast_reach_the_same_layout`, `anim_interrupted_new_window_and_minimize_during_a_drag`; `animation_matrix::scroll_resize_drag_reflow_and_stack_switch_switches_gate_their_actions`, `reduced_motion_scope_*` | `scn_drag::reorder_before_after`, `drop_box_is_drawn_while_hovering_the_middle_of_a_neighbour`, `drag_out_of_stack`, `drag_cancel_escape`, `a_drag_on_one_screen_leaves_the_other_screen_alone` |
| Resize | scene `resize` (edge drag; wheel border resize is instant by design) | Mouse edge drag (`MOVESIZEEND` with edge-resize detection), wheel over a border (live edge follow), app-initiated resize/rejected frame, snapshot cache in `scn_video` | `sim_tests::sim_disallowed_resizes_snap_back_on_both_orientations`, `sim_varied_allowed_and_corner_resizes_on_both_orientations`, `sim_app_rejected_resize_enforces_minimum_on_landscape_and_portrait`, `a_rejected_frame_wider_than_the_work_area_never_grows_the_column_past_it`, `wheel_over_an_active_border_resizes_it_and_elsewhere_still_scrolls`, `a_border_wheel_keeps_resizing_until_the_mouse_moves`, `resize_three_windows_leading_trailing_min_max_and_portrait_stay_disjoint`, `speed_ops::resize_slow_normal_fast_reach_the_same_layout`, `resize_while_a_scroll_settle_is_pending`; `animation_matrix::scroll_resize_drag_reflow_and_stack_switch_switches_gate_their_actions`, `reduced_motion_scope_*` | `scn_drag::resize_by_edge_drag` |
| Cover placeholder card | cover / no sprite | New window launch under reduced motion, per-app opt-out, slow window landing, restore/scan/never covered, destroy/minimize before cover ends | `sim_tests/cover_launch.rs::*` (cover waits at 30/60/90/120/144/240 Hz, card end, reduced motion, opt-out, restore, stop/pause fallback) | Visual cover path exercised by `scn_animation` open/close tests |
| Reduced motion | all surfaces | Windows "Animation effects" off with `follow_reduced_motion`, `reduced_motion_scope = "all"` vs `"effects"`, unknown value, config reload, pause/stop restoring OS settings, per-app opt-out | `sim_tests::anim_follows_windows_reduced_motion_unless_told_not_to`, `anim_still_follows_a_real_reduced_motion_setting_made_before_the_fallback`, `anim_own_global_fallback_is_not_mistaken_for_the_users_reduced_motion`, `anim_pause_puts_the_users_animation_settings_back_and_a_resume_reapplies_the_fallback`; `owner_decisions::reduced_motion_scope_all_is_the_default_and_stops_reflow_and_scroll_too`, `reduced_motion_scope_effects_keeps_reflow_and_scroll_animated_but_draws_no_sprite`, `reduced_motion_scope_is_ignored_when_windows_animates_or_when_not_following`, `an_unknown_reduced_motion_scope_means_all`; `cover_launch::win_w_2026_12_11_note_8/9`, `reduced_motion_ignored_forces_the_open_sprite_and_never_arms_the_cover`, `at_reduced_motion_a_restored_window_is_not_covered_but_appears_directly`; `animation_matrix::reduced_motion_scope_all_places_every_surface_at_once`, `reduced_motion_scope_effects_draws_no_sprite_and_keeps_reflow_animated` | Live tests configure `follow_reduced_motion = false` (deterministic animation); OS reduced-motion live run was not automated on the current machine |
| Interruptions | any effect / scene | Pause/stop with pending sprite, rapid double triggers, mid-flight maximize/unmaximize/fullscreen exit, close/restore/minimize while another effect is animating, drag/new window/minimize during animation, topology change during fullscreen, cross-monitor drag fling | `sim_tests/speed_ops.rs::anim_interrupted_*`, `anim_pause_while_a_sprite_is_pending_plays_no_stale_sprite_on_resume`, `anim_stop_while_a_sprite_is_pending_restores_windows_and_leaves_no_request`, `rapid_open_six_windows_back_to_back_on_both_rigs`, `rapid_close_three_focused_windows_back_to_back`, `minimize_and_restore_the_same_window_five_times_before_any_settle`, `close_arriving_while_the_open_of_the_same_window_is_unsettled`, `restore_arriving_before_the_minimize_is_settled`, `maximize_while_a_drag_is_in_progress`, `second_drag_starting_before_the_first_drop_is_settled`; `sim_tests::anim_rapid_maximize_unmaximize_mid_flight_preserves_fullscreen_handoff_and_layout`, `anim_maximize_toggled_before_the_first_scene_settles_restores_the_exact_layout`, `anim_close_mid_fullscreen_clears_ghost_tiles_and_reflows_neighbour`; `animation_matrix::fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly`; `tearoff::*` | `scn_animation::closing_two_windows_at_once_never_leaves_a_blank_frame`, `a_fast_open_and_close_burst_at_180_ms_ends_placed_and_never_blanks_the_first_window` |
| Multi-monitor / portrait | all geometry | Open origin/entry side on landscape vs portrait, negative-X monitors, cross-monitor drag/fling/drop, fullscreen/maximize on every monitor, focus monitor hotkeys, topology change, restore to original monitor | `tests/anim.rs::the_entry_side_is_top_on_landscape_and_the_free_side_on_portrait`, `portrait_monitor_flanked_and_negative_coords_slides_cleanly`, `a_portrait_window_slides_across_from_the_side_without_another_monitor`; `sim_tests::anim_portrait_open_slides_across_from_the_side_without_a_monitor`, `anim_landscape_open_slides_in_from_above_the_monitor_at_full_size`, `anim_multi_monitor_negative_x_fullscreen_and_open_close_never_bleed_across_monitors`, `anim_open_and_close_on_the_negative_x_portrait_monitor_stay_inside_it`, `n011_cross_axis_swipe_hops_monitors_both_ways_once_per_gesture`, `work_on_one_screen_never_changes_another_screen`, `scn_display_*`, `speed_ops::restoring_a_window_that_was_parked_when_minimized_returns_it_to_its_own_monitor`; `animation_matrix::fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly`, `animations_on_the_right_monitor_never_move_other_monitors` | `scn_display::*` (skipped on single-monitor setup; owner machine in this run has one 1920x1200 60 Hz monitor); `scn_video::a_video_moved_to_another_screen_scales_without_a_long_delay` requires second display |

## Notes and fixes from the 2026-12-14 matrix pass

- **Per-effect switches:** a minimize or restore now asks for the `minimize` effect (scene action
  `minimize`) instead of piggybacking on `Open`/`open_close`; `open_close = false` no longer suppresses
  minimize/restore/fullscreen, `minimize = false` leaves the native restore animation alone, and a
  pre-empted maximize with `fullscreen = false` is placed at once with action `fullscreen` instead of a
  stale animated action. Guarded by
  `animation_matrix::open_close_switch_does_not_disable_minimize_restore_or_fullscreen`,
  `minimize_switch_disables_only_minimize_and_restore`,
  `fullscreen_switch_disables_fullscreen_and_preempted_maximize`.
- **Restore placement (N-048):** a restored window always lands right of the focused window, even when
  the mouse moved recently over another tile. Guarded by
  `animation_matrix::a_restored_window_ignores_a_recently_moved_mouse_and_lands_right_of_the_focus`.
- **Fullscreen geometry (N-040 related):** a fullscreen tile is now exactly the monitor bounds on
  portrait monitors too (a taskbar-height offset previously shifted it above the monitor), and exiting
  fullscreen restores the strip offset from before entering (the reveal of the fullscreen column had
  scrolled the strip to the end, so the exit landing sprite landed at the wrong column). Guarded by
  `animation_matrix::fullscreen_and_preempted_maximize_stay_inside_each_monitor_and_restore_exactly`.
- **N-044 testable protections:** free scroll keeps the exact offset and tile rects after the lift and
  through the 220 ms settle in both swipe directions; focus keys and taskbar wheel walk both left and
  right (up/down on portrait); a three-finger vertical swipe rolls a group both ways. Guarded by
  `animation_matrix::free_scroll_does_not_move_tiles_after_the_fingers_lift_in_either_direction`,
  `three_finger_vertical_swipe_rolls_a_group_both_ways`,
  `keyboard_and_wheel_focus_walk_both_directions_on_both_orientations`. N-044 stays open because real
  three-finger touchpad hardware is not available to the automated runs.

- **Android emulator aspect lock (live 3-screen pass, 2026-12-14):** the emulator's phone window
  accepted the requested tile width for about 300 ms and then snapped back to its aspect-ratio
  width (asked for 957x1140 on the 1920x1200 primary, it kept 497x1139), so the tile stayed 957 wide
  and half the monitor was empty. The renderer's post-settle verify now watches the settled scene
  over five polls (250/400/700/1000/1300 ms), does not re-place a frame with the one-axis-smaller
  shape, and reports a frame that stays identical across two polls; the daemon then adopts that
  frame as the column length (`Event::Rejected` shrink branch, trace `ADOPT`). The freed length goes
  to the neighbour when the columns fill the monitor. Guarded by
  `animation_matrix::aspect_locked_window_shrinks_its_column_to_the_real_frame_and_the_neighbour_fills_the_strip`,
  `render::tests::verify_shrink_accepts_one_axis_pinned_with_the_other_axis_matching` and the live
  `scn_apps::android_emulator_window_matches_its_tile_and_survives_hotplug`. Limit (as first found):
  on a portrait monitor the strip axis is the height, so a phone-aspect window pinned narrower than
  the full work-area width left space beside its tile; part 2 below clamps the tile to the real frame.
- **Aspect lock, part 2 (2026-12-14 second pass):** three follow-ups found live and fixed in
  `src/core.rs` / `src/daemon.rs`: (a) `fill_gaps` stretched an adopted single/last column back to the
  strip length, which re-asked the emulator for the refused size in an endless ADOPT loop; columns
  now carry a `fit` flag and are not stretched. (b) On a portrait monitor the phone window is pinned
  narrower than the work area (cross axis); the daemon now clamps the tile rect's cross extent to
  the accepted frame (`fit_cross`), so the expected rect, border frame and settled check describe
  the real window instead of empty desktop beside it. (c) The emulator's owned side toolbar
  (`Qt653QWindowToolSaveBits`, owner = the phone window) sticks out ~53 px past the phone frame and
  was covered by the neighbour tile; the column now reserves that trailing owned-window extent
  (`fit_axis` + `WindowBackend::owned_extent`), while the tile rect stays the real frame width.
  Guarded by `animation_matrix::aspect_locked_window_alone_keeps_its_real_frame_on_landscape_and_frames_the_real_width_on_portrait`,
  `animation_matrix::a_tool_palette_sticking_out_past_an_aspect_locked_window_is_reserved_before_its_neighbour`
  and the live `scn_apps::android_emulator_window_matches_its_tile_and_survives_hotplug` (neighbour
  tile must not intersect the owned toolbar; portrait tile width equals the real frame width).
- **Restore from minimize on another monitor (live 3-screen pass):** when `MINIMIZEEND` arrived while
  Windows still reported the off-screen iconic rectangle, the window was matched to no monitor and
  followed the active monitor instead of returning to the one it was minimized on. `Engine::min_home`
  remembers the minimize monitor. Guarded by
  `animation_matrix::a_window_restored_from_minimize_returns_to_the_monitor_it_was_minimized_on` and
  `scn_multiscreen::every_monitor_tiles_and_animates_its_own_windows`.
- **Real app windows (live 3-screen pass, `scn_apps`):** disposable Chrome profile tab tear-out dragged
  to the second monitor (tab reparented into a new tiled window; the torn window is held until the
  mouse button is up; the primary browser and sentinel neighbour tiles never move; 30+ captured DXGI
  frames with the neighbour colour visible in every frame, no blank frame), Edge disposable windows
  (open, tile, hotplug round trip, close), a native Explorer folder window, VS Code (Electron, isolated
  temp profile/extensions/scratch project) and IntelliJ IDEA (isolated copied config, system, log and
  plugins dirs, scratch project): tiled on the second monitor, minimize/restore, hotplug removal and
  return to the same monitor, then re-tiled on the portrait monitor. Constraint: synthetic caption
  drags do not move Electron/JBR custom-title-bar windows in this automated desktop (the Chrome tab
  strip and sentinel captions do drag), so cross-monitor placement for VS Code and IntelliJ is
  exercised by pre-positioning the window before the daemon scan and by the hotplug return, not by a
  live caption drag; live window dragging for them remains a manual/visual check.
- **Live three-screen pass (2026-12-14, Windows desktop with three physical displays: primary
  1920x1200 at 125% DPI, 2560x1440 landscape above it, 1440x2560 portrait at negative X):**
  `scn_display` (5 tests: offline 15 s, 3 s blip, stop while offline, kill + recover, topology
  change while dragging), `scn_multiscreen` (every monitor tiles and animates its own window with
  exact fullscreen bounds on all orientations; hotplug removal + re-add restores layout and
  windows while an open animation is in flight), `scn_animation` fullscreen enter/exit, accelerated
  20/35/50 ms handoffs, open, close, minimize/restore and maximize tests, `scn_drag` cross-monitor
  drags (portrait, second landscape, group transfer, other screen untouched), `scn_focus` monitor
  hotkeys / focus walk / stack cycle / system focus reveal, and the `scn_video` cross-screen move
  test all passed. The display topology was restored to three extended screens after every
  `DisplayGuard` round trip.

## Hardware and environment limits

- This worktree ran on a **single 1920x1200 60 Hz 125% landscape monitor**. Portrait and multi-monitor
  cases (MON1 landscape right, MON2 portrait negative-X) are simulated in `src/sim_tests*` with the
  same pure strip/geometry code; live pixel tests for those topologies (`scn_display`) need the owner's
  multi-monitor setup and are skipped here.
- **No precision touchpad hardware** is present in the automated environment. Touchpad contacts are
  driven through `Event::Contacts` in sim tests and through recorded owner gestures; raw HID contact
  parsing and real three-finger swipe recognition can still only be verified on the owner's machine.
- 120 Hz / VRR/DWM pacing is tested with pure pacing/momentum functions and sim frame stepping; the
  live frame-budget test ran at 60 Hz only. High-refresh live measurement is not covered here.
- Win32 hook interception (maximize button, title-bar double-click, Win+Up, taskbar wheel, peek click)
  is unit-tested where pure (`win32::managed_click_action`) and exercised live by `scn_animation` /
  `scn_scroll` / `scn_taskbar`; injected synthetic keys are intentionally ignored by the keyboard hook
  (#71), so real hardware key presses for Win+Up and Win+W cannot be synthesized in unit tests.
- DWM composition of the landing frame (the intermittent blank/wrong frame of N-040) needs a real live
  capture: live tests `entering_fullscreen_never_vanishes_on_landing` and
  `accelerated_fullscreen_handoffs_stay_visible_across_repeated_transitions` sample actual frames and
  DB render traces; if N-040 returns, the note asks for `FULLSCREEN_LAND` + `obs render_frames` from the
  owner's machine.
- Native Windows animations are suppressed per window / globally on real runs; `SimDesktop` models
  the switches (`transitions_disabled`, `global_animations_disabled`, `os_animations`) but cannot prove
  DWM behavior for elevated or self-drawing apps (Chrome, VS Code, system menu, Aero Snap; N-039).

## 2026-12-15 visual notes regression tests

| Note | Test / evidence |
|---|---|
| #190 dragged-window opacity | `tests/anim.rs::moving_windows_use_the_configured_translucent_opacity_and_rest_opaque`, `src/render.rs::only_the_dragged_window_uses_drag_opacity_for_every_drag_kind`, `src/sim_tests.rs::{mouse_click_drag_keeps_moving_neighbours_opaque,group_drag_carried_members_stay_opaque,touchpad_drag_keeps_other_windows_opaque,tab_tearoff_open_sprite_stays_opaque_while_the_source_is_dragged,scroll_stand_ins_stay_opaque}`, live `scn_animation::animations_stay_inside_the_gpu_and_frame_budgets` |
| Dragged real window alpha | `src/alpha.rs::alpha_target_and_opt_out_rules`, `src/sim_tests.rs::{mouse_drag_alpha_targets_only_the_dragged_window_and_restores,touchpad_drag_alpha_targets_only_the_dragged_window_and_restores,group_drag_alpha_targets_only_the_primary_window,tab_tearoff_alpha_targets_only_the_dragged_source,crash_mid_drag_restores_drag_alpha_on_next_start,stop_restores_drag_alpha_exactly,closing_dragged_window_mid_drag_clears_alpha_record,topology_change_during_drag_restores_alpha,repair_journal_drag_alpha_reports_and_restores,drag_alpha_skips_unsafe_windows,drag_alpha_skips_fullscreen_window}`, `src/daemon.rs::journal_drag_alpha_field_is_additively_migrated`, `src/win32.rs::drag_alpha_win32_tests::*` |
| #197 settings hot-apply | `src/sim_tests.rs::visual_settings_validate_and_hot_apply_on_reload`, `rules_reload_releases_and_retiles_windows_without_a_restart`, `src/settings_ui.rs::restart_exceptions_are_explained_and_everything_else_is_live` |
| #202 animated menu | `src/settings_ui.rs::menu_motion_honours_reduced_motion_and_stays_static`; live review frames `build/visual-review` (layout, borders, animation pages) |
| #204 outer-edge resize | `src/sim_tests.rs::outer_edge_of_the_last_column_does_not_resize_but_inner_borders_do`, `the_outermost_edge_flush_with_the_monitor_has_no_wheel_zone` |
| #206 hold shadow preview | `src/sim_tests.rs::a_two_second_hold_shows_the_live_stack_shadow_preview_with_dragged_transparency`; live `scn_drag::capture_visual_notes_for_review` (all three displays, hold-preview frames) |
| #208 white slot bar | `src/sim_tests.rs::the_white_slot_bar_follows_the_target_edge_in_drag_and_group_modes`, `cue::slot_bar_*` helpers; live review frames |
| #209 centered OSD + fling arrows | `src/group_badge.rs::tests`, `src/sim_tests.rs::fling_between_screens_shows_directional_arrows_on_the_destination_monitor_then_hides`, `cross_axis_swipe_hop_shows_fling_arrows_on_the_entered_monitor`; live review frames show the centered OSD on all three displays (fling arrows simulated: no touchpad hardware) |

## 2026-12-15 independent probe regression tests

| Area | Test / evidence |
|---|---|
| Win+W hotkey hot-apply | `src/win32.rs::win_w_note_hotkey_follows_both_diagnostics_enabled_and_win_w_enabled` |
| Native transition hot-off restore | `src/sim_tests.rs::native_replacement_hot_off_restores_per_window_transitions` |
| Rules paused / hung / mid-drag | `src/sim_tests.rs::rules_reload_while_paused_applies_on_resume`, `rules_reload_releases_a_hung_window_but_keeps_its_recovery_entry`, `rules_reload_mid_drag_and_repeated_reloads_stay_stable` |
| Hold preview opacity floor / portrait / concurrent close + hotplug | `src/sim_tests.rs::hold_preview_shadows_stay_opaque_at_the_minimum_drag_opacity`, `hold_preview_and_slot_bar_follow_a_negative_x_portrait_monitor`, `hold_preview_handles_a_neighbour_close_and_a_hotplug_mid_hold` |
| Border false positive on adjacent monitors | `src/flagger.rs::a_tile_border_inside_its_monitor_does_not_bleed_onto_an_adjacent_offset_monitor` |
| OSD per-monitor DPI, negative-X portrait and label arrows | `src/group_badge.rs::the_osd_scales_per_monitor_dpi_and_stays_centred_on_negative_coordinates`, `labels_name_every_mode_and_fling_direction` |
| Settings reduced motion live re-sync | `src/settings_ui.rs::menu_motion_honours_reduced_motion_and_stays_static` (diagnostics bars frozen) |
| Live neighbour focus flake | `tests/scn_animation.rs::focus_sentinel_1` (deterministic focus before the open/close neighbour tests) |

## 2026-12-15 follow-up probe tests

| Area | Test / evidence |
|---|---|
| Placement coalescing (slow/fast app, interrupted drag, portrait DPI) | `src/render.rs::slow_app_identical_retry_is_coalesced_while_new_targets_and_interrupted_drags_are_immediate`, `fast_apps_dpi_scaled_portrait_targets_and_distinct_windows_are_never_dropped`, `a_landing_already_in_flight_skips_duplicate_sync_placements_for_that_epoch_only` |
| Newborn synchronous park vs hung async | `src/sim_tests.rs::a_newborn_window_is_parked_synchronously_unless_the_app_is_hung`; live `tests/scn_animation.rs::a_full_monitor_new_window_never_shows_its_native_frame_before_tiling` |
| Live captures | `build/probe-capture/explorer-close/frames` (close matte, #194); `build/probe-capture/firefox-open/frames` (#185); `build/probe-capture/explorer-tearoff/frames` (tear-off not produced on 1 display) |
