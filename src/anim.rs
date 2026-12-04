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

/// The fade runs over this share of the motion, so the window is solid before it stops moving.
const FADE_SHARE: f32 = 0.6;
/// Share of the slot length an opening window starts at.
const OPEN_START_SHARE: f64 = 0.25;
/// Share of the monitor width a minimizing window shrinks to.
const MINIMIZE_END_SHARE: i32 = 8;

/// Sample a sprite at eased progress `p` (0 = start, 1 = end). The scene loop already applies the easing
/// curve (`crate::motion`); this function is linear in `p`.
pub fn sample(effect: Effect, from: Rect, to: Rect, p: f64) -> Frame {
    let p = p.clamp(0., 1.) as f32;
    let rect = RectF::from(from).lerp(RectF::from(to), p);
    let opacity = match effect {
        Effect::Open | Effect::Restore => (p / FADE_SHARE).clamp(0., 1.),
        Effect::Close | Effect::Minimize => ((1. - p) / FADE_SHARE).clamp(0., 1.),
        // The same content getting bigger or smaller: never faded, or the screen blanks mid-switch.
        Effect::FullscreenEnter | Effect::FullscreenExit => 1.,
    };
    Frame { rect, opacity }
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

/// Where an opening window starts: a quarter of its slot along the strip axis, on the side that faces the
/// origin tile, full width across. `horizontal` is the strip axis (false on a portrait monitor, which turns the
/// motion by 90 degrees). Without an origin the window grows from its own centre.
pub fn open_from(origin: Option<Rect>, slot: Rect, horizontal: bool) -> Rect {
    let Some(o) = origin else {
        return centred(slot, 0.9);
    };
    let (o_mid, s_mid) = if horizontal {
        (
            o.x as i64 * 2 + o.w as i64,
            slot.x as i64 * 2 + slot.w as i64,
        )
    } else {
        (
            o.y as i64 * 2 + o.h as i64,
            slot.y as i64 * 2 + slot.h as i64,
        )
    };
    let origin_before = o_mid <= s_mid;
    let len = |l: i32| ((l as f64 * OPEN_START_SHARE).round() as i32).max(1);
    if horizontal {
        let w = len(slot.w);
        Rect {
            x: if origin_before {
                slot.x
            } else {
                slot.x + slot.w - w
            },
            w,
            ..slot
        }
    } else {
        let h = len(slot.h);
        Rect {
            y: if origin_before {
                slot.y
            } else {
                slot.y + slot.h - h
            },
            h,
            ..slot
        }
    }
}

fn centred(r: Rect, scale: f64) -> Rect {
    let (w, h) = (
        ((r.w as f64 * scale).round() as i32).max(1),
        ((r.h as f64 * scale).round() as i32).max(1),
    );
    Rect {
        x: r.x + (r.w - w) / 2,
        y: r.y + (r.h - h) / 2,
        w,
        h,
    }
}

/// Where a minimizing window shrinks to: a small rectangle at the bottom centre of its monitor, above the
/// taskbar edge. (The real taskbar button position is not known to the daemon.)
pub fn minimize_target(window: Rect, monitor: Rect) -> Rect {
    let w = (window.w / MINIMIZE_END_SHARE).max(1);
    let h = (window.h / MINIMIZE_END_SHARE).max(1);
    Rect {
        x: monitor.x + (monitor.w - w) / 2,
        y: monitor.y + monitor.h - h,
        w,
        h,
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

/// What the daemon remembers between scenes to plan animations. Pure bookkeeping: the clock is passed in
/// (milliseconds on any monotonic scale), so it runs the same in tests and in the daemon.
#[derive(Clone, Debug, Default)]
pub struct Planner {
    /// Last rectangle every managed window was laid out at: a closing window is already gone when its scene is
    /// built, and its sprite starts from here.
    last_rect: std::collections::HashMap<isize, Rect>,
    /// Where the mouse was and when it last moved.
    mouse: Option<((i32, i32), u64)>,
    /// Requests queued by window events, waiting for the scene that carries them.
    pending: Vec<Request>,
}

/// A window event that wants an animation; the geometry is filled in when the scene is built.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Request {
    pub id: isize,
    pub effect: Effect,
    /// The tile it grows out of (`Open`/`Restore`).
    pub origin: Option<isize>,
}

impl Planner {
    /// Feed the cursor position; remembers when it last moved.
    pub fn observe_mouse(&mut self, pos: (i32, i32), now_ms: u64) {
        match self.mouse {
            Some((p, _)) if p == pos => {}
            _ => self.mouse = Some((pos, now_ms)),
        }
    }
    /// Milliseconds since the mouse last moved, `None` if it was never seen to move.
    pub fn mouse_moved_ago(&self, now_ms: u64) -> Option<u64> {
        self.mouse.map(|(_, at)| now_ms.saturating_sub(at))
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
}

/// Resolve queued requests into sprites. `slot_of` gives a window's final rectangle (Open, Restore, Fullscreen);
/// `origin_rect` the rectangle of an origin tile; `monitor_of` the monitor a rectangle is on; `horizontal` the
/// strip axis of that monitor. Requests without usable geometry are dropped (the window just snaps).
pub fn resolve(
    requests: &[Request],
    last_rect: impl Fn(isize) -> Option<Rect>,
    slot_of: impl Fn(isize) -> Option<Rect>,
    monitor_of: impl Fn(Rect) -> Option<(Rect, bool)>,
    limit: usize,
) -> Vec<Sprite> {
    let mut out = Vec::new();
    for r in requests {
        let sprite = match r.effect {
            Effect::Open | Effect::Restore => {
                let Some(slot) = slot_of(r.id) else { continue };
                let Some((mon, horizontal)) = monitor_of(slot) else {
                    continue;
                };
                let from = if r.effect == Effect::Restore {
                    minimize_target(slot, mon)
                } else {
                    open_from(r.origin.and_then(&last_rect), slot, horizontal)
                };
                Sprite {
                    id: r.id,
                    effect: r.effect,
                    from,
                    to: slot,
                }
            }
            Effect::Close | Effect::Minimize => {
                let Some(from) = last_rect(r.id) else {
                    continue;
                };
                let Some((mon, horizontal)) = monitor_of(from) else {
                    continue;
                };
                let to = if r.effect == Effect::Minimize {
                    minimize_target(from, mon)
                } else {
                    // Close mirrors Open: the window retreats towards the side it would have opened from.
                    open_from(r.origin.and_then(&last_rect), from, horizontal)
                };
                Sprite {
                    id: r.id,
                    effect: r.effect,
                    from,
                    to,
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
