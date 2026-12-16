//! Pure window-animation model (no Win32, no GPU): which effect plays, where a snapshot sprite starts and
//! ends, how opaque it is at a given progress, which request is admitted, and when to give up and snap.
//!
//! The renderer (`render.rs`) owns the GPU side: the snapshot stays a GPU texture from capture to draw, and
//! the per-frame scale, move and opacity are applied by Direct2D on the GPU. This module only produces the
//! few floats per sprite per frame that the renderer hands to it. Decisions are recorded in
//! `docs/ANIMATION_DECISIONS.md`.

use crate::Rect;

/// An animated window transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// A new window appears next to the origin tile.
    Open,
    /// A window closes: the mirror of `Open`.
    Close,
    /// A window minimizes towards the taskbar.
    Minimize,
    /// A minimized window comes back (taskbar peek click, Alt+Tab, taskbar button).
    Restore,
    /// A tile grows to fill its monitor.
    FullscreenEnter,
    /// A fullscreen window returns to its tile.
    FullscreenExit,
}

impl Effect {
    /// The `[animation]` key that switches this effect on or off.
    pub fn config_key(self) -> &'static str {
        match self {
            Effect::Open | Effect::Close => "open_close",
            Effect::Minimize | Effect::Restore => "minimize",
            Effect::FullscreenEnter | Effect::FullscreenExit => "fullscreen",
        }
    }
    /// The effect starts from nothing and ends on the real window (`Open`, `Restore`).
    pub fn appears(self) -> bool {
        matches!(self, Effect::Open | Effect::Restore)
    }
    /// The effect ends with the window gone (`Close`, `Minimize`).
    pub fn vanishes(self) -> bool {
        matches!(self, Effect::Close | Effect::Minimize)
    }
    pub fn name(self) -> &'static str {
        match self {
            Effect::Open => "open",
            Effect::Close => "close",
            Effect::Minimize => "minimize",
            Effect::Restore => "restore",
            Effect::FullscreenEnter => "fullscreen_enter",
            Effect::FullscreenExit => "fullscreen_exit",
        }
    }
}

/// A rectangle in fractional pixels: sprites are scaled on the GPU, so they are not snapped to whole pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl From<Rect> for RectF {
    fn from(r: Rect) -> Self {
        RectF {
            x: r.x as f32,
            y: r.y as f32,
            w: r.w as f32,
            h: r.h as f32,
        }
    }
}

impl RectF {
    pub fn lerp(self, o: RectF, t: f32) -> RectF {
        let f = |a: f32, b: f32| a + (b - a) * t;
        RectF {
            x: f(self.x, o.x),
            y: f(self.y, o.y),
            w: f(self.w, o.w),
            h: f(self.h, o.h),
        }
    }
}

/// One sampled frame of a sprite: where to draw the snapshot and how opaque.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub rect: RectF,
    pub opacity: f32,
}

/// A request to animate one window, produced by the daemon for the scene it is about to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub id: isize,
    pub effect: Effect,
    /// Where the sprite starts and ends (desktop coordinates). For `Open`/`Restore`, `to` is the window's
    /// slot; for `Close`/`Minimize`, `from` is the window's last rectangle.
    pub from: Rect,
    pub to: Rect,
}

/// Where a window comes from when it opens (and goes when it closes): the edge of its monitor it slides across.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// From above the monitor, sliding down (landscape).
    Top,
    /// From beyond the left edge (portrait with the other monitor on the right, or none).
    Left,
    /// From beyond the right edge (portrait with the other monitor on the left).
    Right,
}

/// Sample a sprite at eased progress `p` (0 = start, 1 = end). The scene loop already applies the easing
/// curve (`crate::motion`); this function is linear in `p`. The default keeps full opacity (used by the
/// pure geometry tests); the renderer calls `sample_with_opacity` with `animation.drag_opacity`.
pub fn sample(effect: Effect, from: Rect, to: Rect, p: f64) -> Frame {
    sample_with_opacity(effect, from, to, p, 1.0)
}
/// Sample a sprite with the configured moving opacity: while it moves (`p < 1`) a sliding/resizing sprite is
/// drawn at `moving_opacity` (restrained 85% by default); at rest it is fully opaque. A fullscreen switch
/// never fades (the same content grows or shrinks; fading would blank the screen mid-switch).
pub fn sample_with_opacity(
    effect: Effect,
    from: Rect,
    to: Rect,
    p: f64,
    moving_opacity: f32,
) -> Frame {
    let p = p.clamp(0., 1.) as f32;
    let moving = matches!(effect, Effect::FullscreenEnter | Effect::FullscreenExit);
    let opacity = if p >= 1.0 || moving {
        1.0
    } else {
        moving_opacity.clamp(0.2, 1.0)
    };
    Frame {
        rect: RectF::from(from).lerp(RectF::from(to), p),
        opacity,
    }
}

/// Put a sampled rectangle on whole pixels. A fractional offset makes Direct2D resample the picture, which smears a
/// window's title bar and text. A slide (same size at both ends) keeps its exact size and only its position is
/// rounded; a resize rounds every edge, so the picture grows pixel by pixel without a shimmering border.
pub fn snap(from: Rect, to: Rect, r: RectF) -> RectF {
    if from.w == to.w && from.h == to.h {
        return RectF {
            x: r.x.round(),
            y: r.y.round(),
            w: from.w as f32,
            h: from.h as f32,
        };
    }
    let (x0, y0) = (r.x.round(), r.y.round());
    let (x1, y1) = ((r.x + r.w).round(), (r.y + r.h).round());
    RectF {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    }
}

/// Eased progress of an animation `elapsed_ms` into a `duration_ms` timeline (1 when it has no duration).
pub fn progress(elapsed_ms: u64, duration_ms: u64, spring: bool) -> f64 {
    if duration_ms == 0 {
        return 1.;
    }
    crate::motion(elapsed_ms as f64 / duration_ms as f64, spring)
}

/// The tile a new window grows out of: the one under the mouse if the mouse moved within the last
/// `ORIGIN_MOUSE_WINDOW_MS`, else the focused one.
pub const ORIGIN_MOUSE_WINDOW_MS: u64 = 2000;

pub fn pick_origin<T: Copy>(
    mouse_moved_ago_ms: Option<u64>,
    under_mouse: Option<T>,
    focused: Option<T>,
) -> Option<T> {
    match (mouse_moved_ago_ms, under_mouse) {
        (Some(ago), Some(t)) if ago <= ORIGIN_MOUSE_WINDOW_MS => Some(t),
        _ => focused,
    }
}

/// The edge a window slides in from on `monitor`. Landscape monitors use the top. A portrait monitor uses the side
/// that has no other monitor next to it, so the window never appears to come from a screen that is there: another
/// monitor on the right means the left; one on the left means the right; none (or both sides taken) means the left.
pub fn entry_for(monitor: Rect, others: &[Rect], horizontal: bool) -> Entry {
    if horizontal {
        return Entry::Top;
    }
    let touches = |o: &Rect, right: bool| {
        let beside = if right {
            o.x == monitor.x + monitor.w
        } else {
            o.x + o.w == monitor.x
        };
        beside && o.y < monitor.y + monitor.h && o.y + o.h > monitor.y
    };
    let (right, left) = (
        others.iter().any(|o| touches(o, true)),
        others.iter().any(|o| touches(o, false)),
    );
    match (left, right) {
        (true, false) => Entry::Right,
        _ => Entry::Left,
    }
}

/// Where an opening window starts: the same size and the same place along the strip as its slot, just outside the
/// monitor on its entry side, so it slides in at full size. Closing runs the same rectangle in reverse.
pub fn open_from(slot: Rect, monitor: Rect, entry: Entry) -> Rect {
    match entry {
        Entry::Top => Rect {
            y: monitor.y - slot.h,
            ..slot
        },
        Entry::Left => Rect {
            x: monitor.x - slot.w,
            ..slot
        },
        Entry::Right => Rect {
            x: monitor.x + monitor.w,
            ..slot
        },
    }
}

/// Where a new window enters when its anchor's previous rectangle overlapped (part of) the new
/// window's slot and the anchor's edge on that side receded: from beyond the monitor edge the slot
/// touches on its own side, at full size, so the moving window stays flush with that edge while
/// the anchor recedes and no desktop strip opens beside it. `None` when the slot does not lie
/// beyond a receding anchor edge along the strip or cross axis (the caller keeps the tuck-behind
/// or edge slide from `entry`).
fn edge_slide_from_vacated_slot(
    slot: Rect,
    anchor: Rect,
    prev_anchor: Rect,
    monitor: Rect,
) -> Option<Rect> {
    let anchor_right = anchor.x + anchor.w;
    let anchor_bottom = anchor.y + anchor.h;
    let prev_right = prev_anchor.x + prev_anchor.w;
    let prev_bottom = prev_anchor.y + prev_anchor.h;
    // Horizontal strip: the slot to the right of an anchor whose right edge receded enters from the
    // monitor's right edge; the slot to the left of an anchor whose left edge receded enters from
    // the monitor's left edge.
    if anchor_right < prev_right && slot.x >= anchor_right - 1 {
        return Some(Rect {
            x: monitor.x + monitor.w,
            ..slot
        });
    }
    if anchor.x > prev_anchor.x && slot.x + slot.w <= anchor.x + 1 {
        return Some(Rect {
            x: monitor.x - slot.w,
            ..slot
        });
    }
    // Vertical strip or grouped column: the slot below/above a receding anchor edge enters from
    // the monitor's bottom/top edge.
    if anchor_bottom < prev_bottom && slot.y >= anchor_bottom - 1 {
        return Some(Rect {
            y: monitor.y + monitor.h,
            ..slot
        });
    }
    if anchor.y > prev_anchor.y && slot.y + slot.h <= anchor.y + 1 {
        return Some(Rect {
            y: monitor.y - slot.h,
            ..slot
        });
    }
    None
}

/// Which side of its neighbour an underneath sprite lives on (where it emerges on `Open` and tucks
/// back from on `Close`). The renderer clips the sprite to this half-plane relative to the neighbour's
/// live visual edge so it never pokes out the neighbour's far side or through gaps behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipSide {
    /// Visible only to the right of the anchor's right edge (`x >= anchor.x + anchor.w`).
    RightOf,
    /// Visible only to the left of the anchor's left edge (`x <= anchor.x`).
    LeftOf,
    /// Visible only below the anchor's bottom edge (`y >= anchor.y + anchor.h`).
    Below,
    /// Visible only above the anchor's top edge (`y <= anchor.y`).
    Above,
}

/// Anchoring for an `Open`/`Close` sprite that slides out from / back underneath a neighbouring tile
/// (non-empty monitor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Underneath {
    /// Window id of the neighbour tile this sprite slides from underneath / back under.
    pub anchor: isize,
    /// Fallback rectangle of the anchor if its live visual rect is unavailable in a frame.
    pub anchor_rect: Rect,
    /// Which side of the anchor the sprite is visible on.
    pub clip: ClipSide,
}

/// Where `window` sits when tucked just behind `neighbour` along the strip axis at full size,
/// together with the side of `neighbour` on which `window` is visible.
/// When both share the same strip-axis span/centre (e.g. grouped siblings in a single column),
/// falls back to the cross axis so the slide still tucks behind the sibling cleanly.
pub fn tuck_behind(window: Rect, neighbour: Rect, horizontal: bool) -> (Rect, ClipSide) {
    let same_h =
        (window.x + window.w / 2) == (neighbour.x + neighbour.w / 2) && window.w == neighbour.w;
    let same_v =
        (window.y + window.h / 2) == (neighbour.y + neighbour.h / 2) && window.h == neighbour.h;
    let use_horizontal = if horizontal {
        !same_h || same_v
    } else {
        same_v && !same_h
    };
    if use_horizontal {
        if window.x + window.w / 2 >= neighbour.x + neighbour.w / 2 {
            (
                Rect {
                    x: neighbour.x + neighbour.w - window.w,
                    ..window
                },
                ClipSide::RightOf,
            )
        } else {
            (
                Rect {
                    x: neighbour.x,
                    ..window
                },
                ClipSide::LeftOf,
            )
        }
    } else if window.y + window.h / 2 >= neighbour.y + neighbour.h / 2 {
        (
            Rect {
                y: neighbour.y + neighbour.h - window.h,
                ..window
            },
            ClipSide::Below,
        )
    } else {
        (
            Rect {
                y: neighbour.y,
                ..window
            },
            ClipSide::Above,
        )
    }
}

/// Clip `bound` (monitor work area) to the half-plane on `side` of `anchor`, returning `None` when
/// the sprite is completely hidden behind `anchor` within `bound`.
pub fn clip_rect_for_underneath(bound: Rect, anchor: Rect, side: ClipSide) -> Option<Rect> {
    let (x0, y0, x1, y1) = match side {
        ClipSide::RightOf => (
            (anchor.x + anchor.w).max(bound.x),
            bound.y,
            bound.x + bound.w,
            bound.y + bound.h,
        ),
        ClipSide::LeftOf => (
            bound.x,
            bound.y,
            anchor.x.min(bound.x + bound.w),
            bound.y + bound.h,
        ),
        ClipSide::Below => (
            bound.x,
            (anchor.y + anchor.h).max(bound.y),
            bound.x + bound.w,
            bound.y + bound.h,
        ),
        ClipSide::Above => (
            bound.x,
            bound.y,
            bound.x + bound.w,
            anchor.y.min(bound.y + bound.h),
        ),
    };
    (x1 > x0 && y1 > y0).then_some(Rect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    })
}
/// Where a minimizing window ends (and an unminimizing one starts): straight below the monitor, same size and same
/// column, so it slides down towards and past the taskbar without being resized. Landscape and portrait alike.
pub fn minimize_target(window: Rect, monitor: Rect) -> Rect {
    Rect {
        y: monitor.y + monitor.h,
        ..window
    }
}

/// How many animations may play at once; extra ones snap (bounds snapshot memory and GPU work).
pub const MAX_CONCURRENT: usize = 3;

/// Keep at most `limit` requests, one per window (a later request for the same window replaces the earlier one).
pub fn plan(requests: Vec<Spec>, limit: usize) -> Vec<Spec> {
    let mut out: Vec<Spec> = Vec::new();
    for r in requests {
        if let Some(slot) = out.iter_mut().find(|o| o.id == r.id) {
            *slot = r;
        } else {
            out.push(r);
        }
    }
    out.truncate(limit);
    out
}

/// Whether an effect plays: the master switch, its own switch, the OS reduced-motion setting (when followed),
/// and the per-app opt-out all have to allow it.
pub fn effect_enabled(
    master: bool,
    per_effect: bool,
    os_animations_on: bool,
    follow_reduced_motion: bool,
    opted_out: bool,
) -> bool {
    master && per_effect && (os_animations_on || !follow_reduced_motion) && !opted_out
}

/// `list` is a comma- or semicolon-separated list of executable names (`code.exe, slack.exe`); `process` may be a
/// full path. Matching ignores case.
pub fn opted_out(process: &str, list: &str) -> bool {
    let name = process
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(process)
        .trim()
        .to_ascii_lowercase();
    !name.is_empty()
        && list
            .split([',', ';'])
            .map(|s| s.trim().to_ascii_lowercase())
            .any(|s| !s.is_empty() && s == name)
}

/// Bytes of a GPU snapshot (BGRA, 4 bytes per pixel).
pub fn snapshot_bytes(w: i32, h: i32) -> u64 {
    w.max(0) as u64 * h.max(0) as u64 * 4
}

/// Default budget for all live snapshot textures together.
pub const SNAPSHOT_CAP_BYTES: u64 = 256 * 1024 * 1024;

/// Which snapshots to drop to fit `cap`: the oldest first. Entries are `(id, bytes, age_ms)`.
pub fn evict_over_cap(entries: &[(isize, u64, u64)], cap: u64) -> Vec<isize> {
    let mut total: u64 = entries.iter().map(|e| e.1).sum();
    let mut by_age: Vec<&(isize, u64, u64)> = entries.iter().collect();
    by_age.sort_by_key(|e| std::cmp::Reverse(e.2));
    let mut out = Vec::new();
    for e in by_age {
        if total <= cap {
            break;
        }
        total -= e.1;
        out.push(e.0);
    }
    out
}

/// Frames lost between two presented frames `interval_us` apart on a display refreshing every `refresh_us`.
pub fn missed_frames(interval_us: f64, refresh_us: f64) -> u32 {
    if refresh_us <= 0. {
        return 0;
    }
    ((interval_us / refresh_us).round() as i64 - 1).max(0) as u32
}

/// Frames a render stall may lose before the animation gives up and snaps to its end state.
pub const STALL_LIMIT_FRAMES: u32 = 2;

pub fn should_snap(missed: u32) -> bool {
    missed >= STALL_LIMIT_FRAMES
}

/// How many minimized windows keep their snapshot (a texture each, so this bounds GPU memory next to the byte budget).
pub const MAX_KEPT_SNAPSHOTS: usize = 6;

/// The windows whose capture picture is kept while they are not in the scene: a minimized window is gone from the
/// tiles, but its unminimize slide needs a picture from its first frame (a parked window gets no new capture frame
/// until something repaints it, so asking for one at restore time left the slide empty on about one run in four).
/// Pure bookkeeping, fed once per scene.
#[derive(Default, Debug)]
pub struct KeptSnapshots {
    /// Oldest first.
    ids: Vec<isize>,
}

impl KeptSnapshots {
    /// `sprites` are this scene's animations, `tiles` the windows currently tiled.
    pub fn observe(&mut self, sprites: &[Sprite], tiles: &[isize]) {
        for sp in sprites {
            match sp.effect {
                Effect::Minimize => {
                    self.ids.retain(|&i| i != sp.id);
                    self.ids.push(sp.id);
                }
                // Restored (the live tile keeps its own picture from here) or closed (nothing left to restore).
                Effect::Restore | Effect::Close => self.ids.retain(|&i| i != sp.id),
                _ => {}
            }
        }
        // Back among the tiles without a sprite (an animation that was skipped): no longer "away".
        self.ids.retain(|i| !tiles.contains(i));
        while self.ids.len() > MAX_KEPT_SNAPSHOTS {
            self.ids.remove(0);
        }
    }
    pub fn contains(&self, id: isize) -> bool {
        self.ids.contains(&id)
    }
    pub fn len(&self) -> usize {
        self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// What the daemon remembers between scenes to plan animations. Pure bookkeeping: the clock is passed in
/// (milliseconds on any monotonic scale), so it runs the same in tests and in the daemon.
#[derive(Clone, Debug, Default)]
pub struct Planner {
    /// Last rectangle every managed window was laid out at: a closing window is already gone when its scene is
    /// built, and its sprite starts from here.
    last_rect: std::collections::HashMap<isize, Rect>,
    /// Where the mouse was and when it last moved (`None` for the time: seen, but never seen to move).
    mouse: Option<((i32, i32), Option<u64>)>,
    /// Requests queued by window events, waiting for the scene that carries them.
    pending: Vec<Request>,
}

/// A window event that wants an animation; the geometry is filled in when the scene is built.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Request {
    pub id: isize,
    pub effect: Effect,
    /// Neighbour tile it slides out from (`Open`) or back underneath (`Close`); `None` when the monitor is empty.
    pub origin: Option<isize>,
}

impl Planner {
    /// Feed the cursor position; remembers when it last moved.
    pub fn observe_mouse(&mut self, pos: (i32, i32), now_ms: u64) {
        match self.mouse {
            Some((p, _)) if p == pos => {}
            // The first sample is a position, not a movement.
            None => self.mouse = Some((pos, None)),
            Some(_) => self.mouse = Some((pos, Some(now_ms))),
        }
    }
    /// Milliseconds since the mouse last moved, `None` if it was never seen to move.
    pub fn mouse_moved_ago(&self, now_ms: u64) -> Option<u64> {
        self.mouse
            .and_then(|(_, at)| at)
            .map(|at| now_ms.saturating_sub(at))
    }
    pub fn mouse_pos(&self) -> Option<(i32, i32)> {
        self.mouse.map(|m| m.0)
    }
    /// Queue a request. A later request for the same window replaces the earlier one.
    pub fn request(&mut self, r: Request) {
        self.pending.retain(|p| p.id != r.id);
        self.pending.push(r);
    }
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn pending(&self) -> &[Request] {
        &self.pending
    }
    /// Drop requests when a scene will not animate (animations off, an instant scene, a blocked desktop).
    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }
    /// Take the queued requests.
    pub fn take_pending(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.pending)
    }
    /// Record where windows were laid out (call after every scene) and forget windows that left.
    pub fn remember(&mut self, rects: &[(isize, Rect)]) {
        self.last_rect
            .retain(|id, _| rects.iter().any(|r| r.0 == *id));
        for &(id, r) in rects {
            self.last_rect.insert(id, r);
        }
    }
    pub fn last_rect(&self, id: isize) -> Option<Rect> {
        self.last_rect.get(&id).copied()
    }
    /// Remember a rectangle for a window that is about to leave, so its sprite has a start.
    pub fn keep(&mut self, id: isize, r: Rect) {
        self.last_rect.insert(id, r);
    }
    pub fn forget(&mut self, id: isize) {
        self.last_rect.remove(&id);
    }
}

/// One window's animation in a scene: the sprite geometry is fixed for the whole scene (the renderer only samples
/// it), so the pure model and the GPU draw agree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite {
    pub id: isize,
    pub effect: Effect,
    pub from: Rect,
    pub to: Rect,
    /// `Some` when this `Open`/`Close` slides from underneath a neighbouring tile (non-empty monitor);
    /// `None` for empty-monitor edge slides, minimize/restore, and fullscreen transitions.
    pub underneath: Option<Underneath>,
}

/// True when a tile's final slot fills (nearly) the whole monitor. On Windows the work area leaves
/// out the taskbar, so a 90% threshold on both axes accepts a full-monitor tile in either
/// orientation while rejecting half-width/height tiles and grouped columns.
pub fn fills_monitor(slot: Rect, mon: Rect) -> bool {
    mon.w > 0
        && mon.h > 0
        && i64::from(slot.w) * 10 >= i64::from(mon.w) * 9
        && i64::from(slot.h) * 10 >= i64::from(mon.h) * 9
}
/// Resolve queued requests into sprites. `slot_of` gives a window's final rectangle (Open, Restore, Fullscreen,
/// and Open's origin neighbour); `last_rect` gives a window's pre-scene rectangle (Close, Minimize, Fullscreen,
/// and Close's neighbour); `monitor_of` gives the monitor and empty-screen entry side for a rectangle.
/// Requests without usable geometry are dropped (the window just snaps).
pub fn resolve(
    requests: &[Request],
    last_rect: impl Fn(isize) -> Option<Rect>,
    slot_of: impl Fn(isize) -> Option<Rect>,
    monitor_of: impl Fn(Rect) -> Option<(Rect, Entry)>,
    limit: usize,
) -> Vec<Sprite> {
    let mut out = Vec::new();
    // Two windows closing in the same scene must not tuck under each other or under a neighbour
    // that is still sliding in: keep them on the top-layer edge slide so a closing window never
    // disappears and no frame loses its last moving tile.
    let multiple_closes = requests
        .iter()
        .filter(|r| r.effect == Effect::Close)
        .count()
        > 1;
    for r in requests {
        let sprite = match r.effect {
            Effect::Open => {
                let Some(slot) = slot_of(r.id) else { continue };
                let Some((mon, entry)) = monitor_of(slot) else {
                    continue;
                };
                // A torn-off tab or otherwise dropped window keeps its carried rect in `last_rect` at release: start
                // the open slide from where the user dropped it, straight to its slot (Win+W 2026-12-14 #177/#188).
                let (from, underneath) = if let Some(start) = last_rect(r.id) {
                    (start, None)
                } else if let Some(anchor) = r.origin.filter(|&a| a != r.id)
                    && let Some(anchor_rect) = slot_of(anchor)
                {
                    // The anchor's previous rectangle overlapped `slot` before this scene, so the
                    // anchor vacated (part of) the new window's slot. Slide the new window in from
                    // the monitor edge on the slot's own side: the moving window then stays flush
                    // with that edge while the anchor recedes. Tucking it behind the anchor sweeps
                    // its outer edge from the anchor's new edge outward and exposes the desktop in
                    // the new tile for the whole animation (full-width anchor shrunk 1920 -> 957
                    // with a new right tile: up to ~480 px of wallpaper for ~170 ms). #76 saw the
                    // same void when a full-width anchor slid off the slot without resizing.
                    let vacated = last_rect(anchor).filter(|prev| {
                        *prev != anchor_rect
                            && prev.x < slot.x + slot.w
                            && prev.x + prev.w > slot.x
                            && prev.y < slot.y + slot.h
                            && prev.y + prev.h > slot.y
                    });
                    if let Some(from) = vacated
                        .and_then(|prev| edge_slide_from_vacated_slot(slot, anchor_rect, prev, mon))
                    {
                        (from, None)
                    } else {
                        let anchor_slid_off_slot = vacated
                            .is_some_and(|prev| prev.w == anchor_rect.w && prev.h == anchor_rect.h);
                        let (tucked, clip) = tuck_behind(slot, anchor_rect, mon.horizontal());
                        if !anchor_slid_off_slot && tucked != slot {
                            (
                                tucked,
                                Some(Underneath {
                                    anchor,
                                    anchor_rect,
                                    clip,
                                }),
                            )
                        } else {
                            (open_from(slot, mon, entry), None)
                        }
                    }
                } else {
                    (open_from(slot, mon, entry), None)
                };
                Sprite {
                    id: r.id,
                    effect: Effect::Open,
                    from,
                    to: slot,
                    underneath,
                }
            }
            Effect::Restore => {
                let Some(slot) = slot_of(r.id) else { continue };
                let Some((mon, _)) = monitor_of(slot) else {
                    continue;
                };
                Sprite {
                    id: r.id,
                    effect: Effect::Restore,
                    from: minimize_target(slot, mon),
                    to: slot,
                    underneath: None,
                }
            }
            Effect::Close => {
                let Some(from) = last_rect(r.id) else {
                    continue;
                };
                let Some((mon, entry)) = monitor_of(from) else {
                    continue;
                };
                // A live anchor is a remaining tile whose final slot does not fill the monitor,
                // and only for a single close in this scene. A second close, a missing anchor
                // (also closing / already removed), and a remaining neighbour that grows to fill
                // the monitor all use the top-layer edge slide (Win+W 2026-12-16 #5).
                let live_anchor = if multiple_closes {
                    None
                } else {
                    match r.origin.filter(|&a| a != r.id) {
                        Some(anchor) => slot_of(anchor)
                            .filter(|slot| !fills_monitor(*slot, mon))
                            .map(|slot| (anchor, last_rect(anchor).unwrap_or(slot))),
                        None => None,
                    }
                };
                let (to, underneath) = if let Some((anchor, anchor_rect)) = live_anchor {
                    let (tucked, clip) = tuck_behind(from, anchor_rect, mon.horizontal());
                    if tucked != from {
                        (
                            tucked,
                            Some(Underneath {
                                anchor,
                                anchor_rect,
                                clip,
                            }),
                        )
                    } else {
                        (open_from(from, mon, entry), None)
                    }
                } else {
                    // Closing the last window, closing beside a growing/moving neighbour, or
                    // coalesced with another close: slide out the monitor edge on top.
                    (open_from(from, mon, entry), None)
                };
                Sprite {
                    id: r.id,
                    effect: Effect::Close,
                    from,
                    to,
                    underneath,
                }
            }
            Effect::Minimize => {
                let Some(from) = last_rect(r.id) else {
                    continue;
                };
                let Some((mon, _)) = monitor_of(from) else {
                    continue;
                };
                Sprite {
                    id: r.id,
                    effect: Effect::Minimize,
                    from,
                    to: minimize_target(from, mon),
                    underneath: None,
                }
            }
            Effect::FullscreenEnter | Effect::FullscreenExit => {
                let (Some(from), Some(to)) = (last_rect(r.id), slot_of(r.id)) else {
                    continue;
                };
                if from == to {
                    continue;
                }
                Sprite {
                    id: r.id,
                    effect: r.effect,
                    from,
                    to,
                    underneath: None,
                }
            }
        };
        if sprite.from != sprite.to {
            out.push(sprite);
        }
    }
    out.truncate(limit);
    out
}
