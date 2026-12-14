# Open Win+W notes

Generated from [notes.json](notes.json) via `node scripts/planor.mts notes generate`. Live Win+W notes and 2-minute evidence windows live in `planor.db` (`notes` + `incidents` tables).

| ID | Time (UTC) | Note | State |
|---|---|---|---|
| N-039 | 13:20:52 | maximizing glitches: a maximize from outside (ShowWindow) shows the real window at full size beside the 1:1 snapshot for one captured frame at the start (Win+W 2026-12-08 #12, #15, #22) | open: OPEN. Measured: exactly 1 frame in 3/3 runs (tests/scn_animation.rs::a_windows_interior_keeps_its_pixels_through_open_maximize_and_close allows exactly 1). Needs the OS maximize pre-empted (a WM_SYSCOMMAND hook) before it can be 0; the landing itself is exact (frame == work area, the_maximize_button_resizes_the_window_smoothly_and_back); the old 1905-vs-1920 was the test's 8 px sampling grid. |
| N-040 | 13:20:52 | fullscreen enter: one wrong or blank frame at the landing (GitHub #164) | open: OPEN, flaky: tests/scn_animation.rs::entering_fullscreen_never_vanishes_on_landing fails 2-8 of 10 runs at the default 400 ms (machine-load dependent) and 1 of 10 at 30 ms; the post-landing check runs 250 ms later so it is not the cause. Needs a render-thread trace of the landing frame (sprite dropped before DWM shows the real window). |
| N-044 | 13:20:54 | scroll and focus reports (Win+W 2026-12-09 #32-#34, #38): windows move a split second after a scroll stops and it is not free scroll; focus works to the right but not to the left; a left or right swipe does nothing | open: OPEN, not reproducible here. Needs on the owner's machine: a real three-finger touchpad, Win+W pressed within seconds of the fault with continuous_traces and video_recorder_enabled on (Settings > Diagnostics), so the incident holds the 60 s before; then node scripts/planor.mts q incident --incident <id>. The saved notes (ids 32-34, 38) have no incident, so there is no trace to read. |

## Fixed (guarded by regression tests)

| ID | Time (UTC) | Note | Test / Commit |
|---|---|---|---|
| N-001 | 02:04:08.869 | the window should not appear in the next screen when dragged by trackpad since the trackpad has fling. | `src/sim_tests.rs::keep_off_other_monitors_pushes_a_carried_window_back_to_its_own_screen` |
| N-002 | 02:05:54.973 | when in the middle, the top window should go up, middle should be the dropzone and then bottom down. baiscly the dropzone moves with the other windows animating around it without changing their geometry. | `src/sim_tests.rs::a_middle_slot_opens_the_stack_symmetrically` |
| N-003 | 02:07:29.933 | when in group mode and as soon as a move is in a direction, display the dropzone of the next window | `src/sim_tests.rs::group_mode_shows_the_zone_from_the_first_movement_and_holds_the_neighbours` |
| N-004 | 02:08:29.619 | bug . not sure what happened but it jumped | `src/sim_tests.rs::no_window_is_lost_and_an_idle_strip_never_jumps_under_random_input` |
| N-005 | 02:09:50.775 | when scrolling in drop , do not squeze the drop zone because the next window is not fully visible. it should be the same , it makes it predictable. | `src/sim_tests.rs::the_group_mode_zone_keeps_its_size_when_the_next_window_is_partly_off_screen` |
| N-006 | 02:10:08.373 | does not scroll for some reason | `src/sim_tests.rs::a_three_finger_swipe_still_scrolls_after_an_external_window_had_focus` |
| N-007 | 02:10:35.676 | not sure where the window went | `src/sim_tests.rs::no_window_is_lost_and_an_idle_strip_never_jumps_under_random_input` |
| N-008 | 02:11:21.315 | no drop zone | `tests/scn_drag.rs::drop_box_is_drawn_while_hovering_the_middle_of_a_neighbour` |
| N-009 | 02:13:14.482 | when starting to move a group , animate and folde the extra members behind the primary. do not change the size d the primary | `tests/scn_drag.rs::a_carried_group_folds_behind_the_dragged_window_without_resizing_it` |
| N-010 | 02:15:15.683 | sometimes it drops by itself . not sure why | `src/sim_tests.rs::a_held_drag_never_drops_by_itself` |
| N-011 | 02:15:41.695 | it should have the 1/4 space made for the drop preview | `src/sim_tests.rs::drop_box_shows_only_in_the_middle_range_and_clears_on_drop` |
| N-012 | 03:16:19.490 | bad animation on folding . fold behind like a deck of cards. Unflold when released. Like slide the top and bottom towards the center until they are invisible. some of portrait but right and left | `tests/scn_drag.rs::a_carried_group_folds_behind_the_dragged_window_without_resizing_it` |
| N-013 | 03:17:43.293 | when moving , prevent the app underneeth from revicinf mouse and keyboard input | `src/win32.rs::a_move_swallows_plain_typing_but_not_chords_or_escape` |
| N-014 | 03:19:04.886 | may times, for different situation, the underneeth window clip between each other. check for this across the whole app | `tests/scn_animation.rs::closing_sprite_is_never_sliced_by_neighbour_focus_border` |
| N-015 | 03:20:55.779 | sometimes , the a windw flashes for some reason. this is not the only movment. | `tests/scn_animation.rs::a_window_that_only_moves_never_flashes_blank_when_a_neighbour_opens` |
| N-016 | 03:21:50.193 | animation or clipping escpailly on quick and short animations | `tests/scn_animation.rs::a_window_that_only_moves_never_flashes_blank_when_a_neighbour_closes` |
| N-017 | 03:22:22.996 | scrolling up and how on portrait window edge do not resize | `src/sim_tests.rs::scrolling_a_portrait_strip_never_resizes_edge_windows` |
| N-018 | 03:23:09.159 | not sure why the bottom window on portrait disspeared | `src/sim_tests.rs::no_portrait_window_that_overlaps_the_monitor_disappears_while_scrolling` |
| N-019 | 03:23:41.985 | not sure why the scroll switched to step and is not continous | `src/sim_tests.rs::high_refresh_and_vrr_momentum_steps_smoothly_on_both_orientations` |
| N-020 | 03:24:23.034 | not sure why a change in this screen causes the gap in the right side to display differently with a color | `tests/scn_drag.rs::a_drag_on_one_screen_leaves_the_other_screen_alone` |
| N-021 | 03:25:28.973 | if a screen aleady take the entire screen , clicking on maximize should reduce it by 50 % in space if no previous position exists | `tests/core.rs::maximize_on_a_full_screen_column_with_no_prior_halves_it` |
| N-022 | 03:27:24.881 | still wrong. when a window is in the middle of a 3 way make the space at the middle and push the others to their side | `src/sim_tests.rs::a_middle_slot_opens_the_stack_symmetrically` |
| N-023 | 05:08:58.000 | the file transfer took space and broke the layout | `src/win32.rs::settings_window_floats_and_sentinels_belong_to_their_test_daemon` |
| N-024 | 05:02:50.220 | not sure why this tiling is broken | `src/sim_tests.rs::restoring_an_orphan_from_the_taskbar_adopts_it_on_a_present_monitor` |
| N-025 | 05:03:41.733 | the left click menus is under the boarder | `src/sim_tests.rs::context_menus_and_the_copy_dialog_are_never_covered_by_the_overlay` |
| N-026 | 05:04:06.733 | also the copy modal . check modals | `src/sim_tests.rs::context_menus_and_the_copy_dialog_are_never_covered_by_the_overlay` |
| N-027 | 15:15:55.176 | no window should be behind any tiled window | `src/sim_tests.rs::an_unmanaged_window_found_behind_a_tile_is_raised_above_every_tile` |
| N-028 | 18:31:08.044 | not sure why i was scrolled at the right | `src/sim_tests.rs::a_foreground_bounce_through_an_unmanaged_window_keeps_the_scrolled_view` |
| N-029 | 18:31:22.079 | again the scrolling at the right | `src/sim_tests.rs::a_foreground_bounce_through_an_unmanaged_window_keeps_the_scrolled_view` |
| N-030 | 20:26:29.289 | everything just closed and crashed | `src/main.rs::cli_output_to_a_closed_pipe_does_not_panic` |
| N-031 | 20:46:00.006 | video stops on the scrolled window form webcam preview on google meets | `tests/scn_video.rs::edge_keeps_painting_while_parked` |
| N-032 | 20:46:33.654 | all videos freeze and have a black screen | `tests/scn_video.rs::edge_keeps_painting_while_parked` |
| N-033 | 20:47:54.397 | Also the video when scrolling in google meets goes gray | `tests/scn_video.rs::edge_keeps_painting_while_parked` |
| N-034 | 21:49:01.382 | when scrolling , the fi | `tests/scn_video.rs::fullscreen_borderless_d3d11_video_window_scroll_preserves_frame` |
| N-035 | 21:49:37.315 | when scrolling , the full screen video no longer updates and goes black when not centered | `tests/scn_video.rs::edge_keeps_painting_while_parked` |
| N-036 | 21:51:43.595 | video is also not working correctly when tiled | `tests/scn_video.rs::edge_keeps_painting_while_parked` |
| N-037 | 21:53:34.273 | you should be able to group with a cideo | `tests/scn_video.rs::a_video_window_groups_with_its_neighbour_and_keeps_presenting` |
| N-038 | 21:54:06.311 | deplay in scaling when video and some windows are moved screens | `tests/scn_video.rs::a_video_moved_to_another_screen_scales_without_a_long_delay` |
| N-041 | 13:20:52 | fullscreen video forced back to the monitor height after Chromium made it h - 1 (scn_video flake, 3 of 6 runs failed since the fullscreen snapshot wait) | `src/render.rs::the_settle_check_keeps_a_fullscreen_window_that_shrank_itself_by_a_pixel` |
| N-042 | 13:20:53 | title and icons inside a window stretch and flash while it opens, closes or resizes (Win+W 2026-12-08 #21) | `tests/scn_animation.rs::a_windows_interior_keeps_its_pixels_through_open_maximize_and_close` |
| N-043 | 13:20:53 | watchdog reported a normal planor stop (340 ms of restoring windows) and every startup scan (300 ms) as a daemon stall, each opening a 2 minute incident | `src/watchdog.rs::a_stop_that_restores_windows_is_not_a_stall_but_a_hung_stop_still_is` |
| N-045 | 17:23:57 | tearing a tab out of a browser window: the new window was tiled (180 ms slide-in, neighbour reflow) and the drag started 1 ms later and undid it, so the neighbour jumped 1277 -> 2560 -> 1277 px within 80 ms; in Win+W 2026-12-11 #6 the left button was held for 9.4 s (IN down -35641, IN up -26242 ms) and six new Chrome windows each caused this cycle (incident 11); also incident 4 (2026-12-10 #4); incident 2 (2026-12-10 #2 timeline): the button went up 12 ms before the torn window appeared (IN up -15610, FG -15598, MOVESIZESTART -15597 ms) and the layout flipped four times in 69 ms | `src/sim_tests.rs::a_window_born_under_the_held_mouse_button_is_managed_only_after_the_release` |
| N-046 | 17:37:10 | the automatic checker (auto_flagger_level full) did not flag a recorded flash: opening File Explorer turned the whole Chrome tile into the desktop colour for 2 frames (frames 94-95 of the owner recording gzLPEJ1LYd.mp4) and a black block covered the freed area for 3 frames after Explorer closed (frames 174-176). Its pixel rules only judged border colours, and it captured at 15 Hz at most when not recording video | `src/flagger.rs::a_visible_tile_that_shows_only_the_desktop_colour_is_flagged` |
| N-047 | 18:07:03 | new windows are hidden behind a dark placeholder card when the open animation is off (Windows reduced motion): every open in the 2026-12-11 session had animate_ms=0 cover=1 (Win+W 2026-12-11 #8, #9, the owner called it a flash) | `tests/core.rs::cover_waits_are_frames_with_a_two_frame_floor_and_the_old_values_as_a_cap` |
