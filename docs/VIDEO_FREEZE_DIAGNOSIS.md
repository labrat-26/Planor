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

## Matrix (scripts/occlusion-matrix.ps1 -browser chrome|edge|firefox -mode ...), frames per 2 s

| mode                                                   | Chrome | Edge | Firefox |
|--------------------------------------------------------|--------|------|---------|
| parked at right + 1024 (what Planor does today)        | 0      | n/a  | 1       |
| parked + layered alpha 0                               | 13     | 0    | 121     |
| window overlapping the right edge by 1 px              | 130    | 130  | 121     |
| overlapping 1 px, window region hides every on-screen px | 117  | 130  | 121     |
| on its own monitor, empty window region (invisible)    | 130    | 130  | 121     |
| parked + empty window region                           | 0      | 0    | 1       |

Conclusion: every engine keeps painting as long as the window rectangle touches a monitor, even when a window
region makes it completely invisible and click-through. It stops only when the rectangle is off every monitor.
So the fix is not "one more pixel visible": park a window by placing it on its own monitor with an empty window
region (SetWindowRgn), never at right + 1024. Parked detection, the park y/DPI logic, hit-testing and the DWM
thumbnail / WGC sources of region-clipped windows must all be re-validated for that.
