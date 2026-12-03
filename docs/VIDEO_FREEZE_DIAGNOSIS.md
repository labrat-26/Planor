# Video freezes / goes black / gray when scrolled (notes from frames.0, 20:46 - 21:51)

Measured with `scripts/occlusion-repro.ps1` (a Chrome app window running a requestAnimationFrame counter):

| window position                          | frames in 2 s |
|------------------------------------------|---------------|
| on screen                                | 117           |
| overlapping a monitor edge by 1 / 3 / 6 px | 130 / 117 / 117 |
| fully off screen (park_x = right + 1024) | **0**         |

Chrome (native window occlusion) stops painting a window with no pixel on any monitor. Planor parks every
non-visible-column window at `right + 1024`, so a stand-in drawn from a parked Chrome window (Meet, YouTube,
full-screen video) gets no new frames: the picture freezes, then goes gray/black. The sentinel windows used by
`tests/scn_video.rs` are not occlusion-aware, which is why the live video test passes.

Not fixed yet. Options: (1) park windows that have a visible stand-in with a few px (the invisible resize border)
still on the rightmost monitor, which needs the "is parked" test (`x >= park_x - 2`, used in daemon.rs, core.rs and
render.rs) to stop being x-only; (2) a per-process hint when the window is Chromium. Either changes the parking
invariant and needs its own sprint.
