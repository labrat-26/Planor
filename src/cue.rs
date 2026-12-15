#![allow(dead_code, clippy::enum_variant_names)] // the cue card is retired (no producer); kept until the render-thread plumbing is removed
//! Non-interactive, orientation-aware animated SVG cues for Milestone 4.8 (#112, #113, #115).
//!
//! One single source of truth (`SvgScene` + `SvgElem`) generates both valid SVG XML markup and
//! Direct2D vector primitives, so tests verify the exact geometry, orientation, animation phase,
//! modifier key label, theme/accent colors, DPI scaling, and PiP/target non-occlusion drawn on
//! screen. Cues never drive layout; gesture state is authoritative.

use planor::Rect;
use std::fmt::Write as _;
use std::time::Instant;

/// Animation cycle length in milliseconds for preview oscillation.
pub const CUE_CYCLE_MS: u64 = 1200;
/// One full loop of the drop-box window animation (slow: start, edge, back through the middle, other edge).
pub const DROP_BOX_CYCLE_MS: u64 = 4000;

/// Which input method owns the active gesture cue (#112, #113).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CueInput {
    /// Mouse drag: displays the setting-selected group modifier (`"Shift"`, `"Ctrl"`, `"Alt"`).
    /// Planor never synthesizes a keypress.
    Mouse { modifier: &'static str },
    /// Four-finger trackpad drag: displays directional swipe guidance; never instructs a modifier press.
    Trackpad,
}

/// Authoritative gesture cue state produced by the daemon (#112, #113, #115).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CueKind {
    /// Middle-range stationary dwell preview (1/4..3/4).
    /// `after` is the midpoint-selected side if released without activating group mode.
    StackEntryPreview { after: bool },
    /// Active / committed group mode (mouse modifier pressed or trackpad perpendicular swipe).
    /// `direction`: `-1` (up in landscape / left in portrait), `+1` (down / right), `0` (mouse modifier).
    StackEntryCommitted { direction: i8 },
    /// Quarter-span directional stack exit (#115).
    /// `trailing`: `false` (left in landscape / up in portrait), `true` (right / down).
    StackExit { trailing: bool },
    /// A small filled box in the target while the pointer is in its middle range (1/4..3/4): where a drop would land.
    DropBox { rgb: u32 },
}

/// Non-interactive animated SVG guidance cue placed on one monitor's overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestureCue {
    /// Drop strip only, once the pointer has rested on it: the gap opened for the incoming window (desktop coords).
    pub slot: Option<Rect>,
    /// Drop strip: the window comes from the trailing side (right / bottom), so the zone is the target's trailing quarter.
    pub zone_trailing: bool,
    /// Outline colour of the incoming window's cell: the focus border colour.
    pub incoming_rgb: u32,
    pub monitor: String,
    pub monitor_area: Rect,
    pub held_rect: Rect,
    pub target_rect: Option<Rect>,
    /// Group mode: every drop zone to draw (desktop coordinates), the primary one first.
    pub zones: Vec<Rect>,
    pub horizontal: bool,
    /// Drop box only: the first leg of the sliding-window loop heads toward the far (right/bottom) end.
    pub first_toward_end: bool,
    pub input: CueInput,
    pub kind: CueKind,
    pub started_at: Instant,
}

/// Theme + accent palette used to build the SVG cue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CuePalette {
    pub dark: bool,
    pub card_bg: u32,
    pub card_border: u32,
    pub frame_stroke: u32,
    pub frame_fill: u32,
    pub ink: u32,
    pub accent: u32,
    pub key_bg: u32,
    pub key_border: u32,
}

impl CuePalette {
    pub fn from_system(dark: bool, accent_colorref: u32) -> Self {
        // `theme::accent_color()` returns Win32 COLORREF (0x00BBGGRR); convert to 0xRRGGBB for D2D/SVG.
        let r = accent_colorref & 0xFF;
        let g = (accent_colorref >> 8) & 0xFF;
        let b = (accent_colorref >> 16) & 0xFF;
        let rgb_accent = (r << 16) | (g << 8) | b;
        let accent = if rgb_accent == 0 {
            if dark { 0x60A5FA } else { 0x2563EB }
        } else {
            rgb_accent
        };
        if dark {
            Self {
                dark: true,
                card_bg: 0x1C2230,
                card_border: 0x3B475C,
                frame_stroke: 0xCBD5E1,
                frame_fill: 0x293347,
                ink: 0xF8FAFC,
                accent,
                key_bg: 0x273246,
                key_border: 0x64748B,
            }
        } else {
            Self {
                dark: false,
                card_bg: 0xF8FAFC,
                card_border: 0xCBD5E1,
                frame_stroke: 0x334155,
                frame_fill: 0xE2E8F0,
                ink: 0x0F172A,
                accent,
                key_bg: 0xFFFFFF,
                key_border: 0x94A3B8,
            }
        }
    }
}

/// A single SVG vector primitive shared between SVG XML generation and Direct2D rendering.
#[derive(Clone, Debug, PartialEq)]
pub enum SvgElem {
    RoundedRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rx: f32,
        fill: Option<(u32, f32)>,
        stroke: Option<(u32, f32, f32)>,
    },
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        color: u32,
        alpha: f32,
        width: f32,
    },
    Polyline {
        points: Vec<(f32, f32)>,
        color: u32,
        alpha: f32,
        width: f32,
    },
}

/// Evaluated SVG cue frame in screen coordinates (local coordinates relative to `rect` top-left).
#[derive(Clone, Debug, PartialEq)]
pub struct SvgScene {
    pub rect: Rect,
    pub dpi: f32,
    pub horizontal: bool,
    pub input: CueInput,
    pub kind: CueKind,
    /// Animated sliding window displacement `(dx, dy)` in pixels for deterministic verification.
    pub slide_offset: (f32, f32),
    /// Primary arrow vector `(dx, dy)` indicating required or committed push/pull direction.
    pub arrow_vector: (f32, f32),
    /// Modifier press-key label shown on mouse cues (`None` for trackpad and stack exit).
    pub key_label: Option<&'static str>,
    /// True when the cue represents committed/active group mode or exit rather than preview.
    pub committed: bool,
    pub elements: Vec<SvgElem>,
}

fn overlap_area(a: Rect, b: Rect) -> i64 {
    let w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    if w > 0 && h > 0 {
        w as i64 * h as i64
    } else {
        0
    }
}

fn clamp_rect(r: Rect, bounds: Rect) -> Rect {
    // A transient zero-sized work area (topology change) must not make clamp() panic (min > max).
    let w = r.w.min(bounds.w.max(1)).max(1);
    let h = r.h.min(bounds.h.max(1)).max(1);
    let x = r.x.clamp(bounds.x, (bounds.x + bounds.w - w).max(bounds.x));
    let y = r.y.clamp(bounds.y, (bounds.y + bounds.h - h).max(bounds.y));
    Rect { x, y, w, h }
}

/// Compute the cue badge size in physical pixels scaled by `dpi`.
pub fn cue_size(cue: &GestureCue, dpi: f32) -> (i32, i32) {
    let dpi = dpi.clamp(0.5, 4.0);
    let has_keycap = matches!(
        (cue.input, cue.kind),
        (
            CueInput::Mouse { .. },
            CueKind::StackEntryPreview { .. } | CueKind::StackEntryCommitted { .. }
        )
    );
    let (lw, lh) = match (cue.horizontal, has_keycap) {
        (true, true) => (136.0, 112.0),
        (true, false) => (116.0, 96.0),
        (false, true) => (120.0, 132.0),
        (false, false) => (96.0, 116.0),
    };
    (
        (lw * dpi).round().max(32.0) as i32,
        (lh * dpi).round().max(32.0) as i32,
    )
}

/// Place the cue tracking `cue.held_rect` inside `cue.monitor_area` without obscuring
/// `cue.target_rect`'s centre or any unmanaged occluder / PiP rect in `holes` (#112).
pub fn place_cue_rect(cue: &GestureCue, holes: &[Rect], dpi: f32) -> Rect {
    let (w, h) = cue_size(cue, dpi);
    let area = cue.monitor_area;
    let margin = (14.0 * dpi.clamp(0.5, 4.0)).round() as i32;
    let held = cue.held_rect;
    let hcx = held.x + held.w / 2;
    let hcy = held.y + held.h / 2;

    let target_core = cue.target_rect.map(|t| {
        let inset_x = (t.w / 6).min(48);
        let inset_y = (t.h / 6).min(48);
        Rect {
            x: t.x + inset_x,
            y: t.y + inset_y,
            w: (t.w - 2 * inset_x).max(1),
            h: (t.h - 2 * inset_y).max(1),
        }
    });

    let raw_candidates = [
        Rect {
            x: hcx - w / 2,
            y: held.y - h - margin,
            w,
            h,
        },
        Rect {
            x: hcx - w / 2,
            y: held.y + margin,
            w,
            h,
        },
        Rect {
            x: hcx - w / 2,
            y: held.y + held.h + margin,
            w,
            h,
        },
        Rect {
            x: hcx - w / 2,
            y: held.y + held.h - h - margin,
            w,
            h,
        },
        Rect {
            x: held.x - w - margin,
            y: hcy - h / 2,
            w,
            h,
        },
        Rect {
            x: held.x + held.w + margin,
            y: hcy - h / 2,
            w,
            h,
        },
        Rect {
            x: held.x + margin,
            y: held.y + margin,
            w,
            h,
        },
        Rect {
            x: held.x + held.w - w - margin,
            y: held.y + margin,
            w,
            h,
        },
        Rect {
            x: held.x + margin,
            y: held.y + held.h - h - margin,
            w,
            h,
        },
        Rect {
            x: held.x + held.w - w - margin,
            y: held.y + held.h - h - margin,
            w,
            h,
        },
        Rect {
            x: area.x + margin,
            y: area.y + margin,
            w,
            h,
        },
        Rect {
            x: area.x + area.w - w - margin,
            y: area.y + margin,
            w,
            h,
        },
        Rect {
            x: area.x + margin,
            y: area.y + area.h - h - margin,
            w,
            h,
        },
        Rect {
            x: area.x + area.w - w - margin,
            y: area.y + area.h - h - margin,
            w,
            h,
        },
    ];

    let mut best = clamp_rect(raw_candidates[0], area);
    let mut best_score = i64::MAX;
    for raw in raw_candidates {
        let cand = clamp_rect(raw, area);
        let hole_ov: i64 = holes.iter().map(|&hl| overlap_area(cand, hl)).sum();
        let target_ov: i64 = target_core.map_or(0, |tc| overlap_area(cand, tc));
        let ccx = cand.x + cand.w / 2;
        let ccy = cand.y + cand.h / 2;
        let dist = ((ccx - hcx).abs() + (ccy - hcy).abs()) as i64;
        let score = hole_ov.saturating_mul(100_000) + target_ov.saturating_mul(10) + dist;
        if score < best_score {
            best_score = score;
            best = cand;
        }
    }
    best
}

/// #208: the white insertion bar between the edges of the windows a drag will occupy, or the edge of the
/// screen. `rect` is thin along the insertion axis and spans the target's cross extent; `horizontal` says
/// whether the bar itself runs horizontally (portrait strip / stacked gap) or vertically (landscape strip).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotBar {
    pub rect: Rect,
    pub horizontal: bool,
}

/// Bar thickness in desktop pixels (scaled by the renderer's DPI).
pub const SLOT_BAR_PX: i32 = 4;

/// Bar at the leading/trailing edge of `target`, clamped to the monitor work area `area`.
pub fn slot_bar_between(
    target: Rect,
    area: Rect,
    strip_horizontal: bool,
    trailing: bool,
) -> Option<SlotBar> {
    let bar = clip(target, area)?;
    let half = SLOT_BAR_PX / 2;
    if strip_horizontal {
        // A degenerate or transient work area narrower than the bar has no room for it.
        if area.w < SLOT_BAR_PX {
            return None;
        }
        let edge = if trailing {
            target.x + target.w
        } else {
            target.x
        };
        let x = (edge - half).clamp(area.x, area.x + area.w - SLOT_BAR_PX);
        Some(SlotBar {
            rect: Rect {
                x,
                y: bar.y,
                w: SLOT_BAR_PX,
                h: bar.h,
            },
            horizontal: false,
        })
    } else {
        if area.h < SLOT_BAR_PX {
            return None;
        }
        let edge = if trailing {
            target.y + target.h
        } else {
            target.y
        };
        let y = (edge - half).clamp(area.y, area.y + area.h - SLOT_BAR_PX);
        Some(SlotBar {
            rect: Rect {
                x: bar.x,
                y,
                w: bar.w,
                h: SLOT_BAR_PX,
            },
            horizontal: true,
        })
    }
}

/// Bar across the insertion gap `gap` of a stack column: between two members, or between the stack and
/// the screen edge. Landscape strips insert along y (a horizontal bar across the column), portrait along x.
pub fn slot_bar_in_gap(gap: Rect, strip_horizontal: bool, area: Rect) -> Option<SlotBar> {
    let g = clip(gap, area)?;
    if strip_horizontal {
        if area.h < SLOT_BAR_PX {
            return None;
        }
        let y = (g.y + g.h / 2 - SLOT_BAR_PX / 2).clamp(area.y, area.y + area.h - SLOT_BAR_PX);
        Some(SlotBar {
            rect: Rect {
                x: g.x,
                y,
                w: g.w,
                h: SLOT_BAR_PX,
            },
            horizontal: true,
        })
    } else {
        if area.w < SLOT_BAR_PX {
            return None;
        }
        let x = (g.x + g.w / 2 - SLOT_BAR_PX / 2).clamp(area.x, area.x + area.w - SLOT_BAR_PX);
        Some(SlotBar {
            rect: Rect {
                x,
                y: g.y,
                w: SLOT_BAR_PX,
                h: g.h,
            },
            horizontal: false,
        })
    }
}

fn clip(r: Rect, area: Rect) -> Option<Rect> {
    let x = r.x.max(area.x);
    let y = r.y.max(area.y);
    let right = (r.x + r.w).min(area.x + area.w);
    let bottom = (r.y + r.h).min(area.y + area.h);
    (right > x && bottom > y).then_some(Rect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    })
}

/// Evaluate the animated SVG cue at `phase_ms` into concrete vector primitives.
/// The drop strip's rectangle (desktop coordinates): the middle half of the target.
pub fn drop_box_rect(cue: &GestureCue, dpi: f32) -> Rect {
    let dpi = dpi.clamp(0.5, 4.0);
    let t = cue.target_rect.unwrap_or(cue.monitor_area);
    let inset = (4.0 * dpi).round() as i32;
    let landscape = cue.monitor_area.w >= cue.monitor_area.h;
    let (w, h) = if landscape {
        ((t.w / 4 - 2 * inset).max(1), (t.h - 2 * inset).max(1))
    } else {
        ((t.w - 2 * inset).max(1), (t.h / 4 - 2 * inset).max(1))
    };
    // The half of the target on the side the window comes from.
    let (x, y) = if landscape {
        let x = if cue.zone_trailing {
            t.x + t.w - t.w / 2 + inset
        } else {
            t.x + t.w / 4 + inset
        };
        (x, t.y + (t.h - h) / 2)
    } else {
        let y = if cue.zone_trailing {
            t.y + t.h - t.h / 2 + inset
        } else {
            t.y + t.h / 4 + inset
        };
        (t.x + (t.w - w) / 2, y)
    };
    Rect { x, y, w, h }
}

pub fn evaluate_cue(
    cue: &GestureCue,
    phase_ms: u64,
    palette: CuePalette,
    holes: &[Rect],
    dpi: f32,
) -> SvgScene {
    let dpi = dpi.clamp(0.5, 4.0);
    if let CueKind::DropBox { rgb } = cue.kind {
        // A small filled box centred in the target (owner request: "way smaller", always filled, on the
        // monitor the window is over). No card, no animation.
        let t = cue.target_rect.unwrap_or(cue.monitor_area);
        // Owner request: the box is 2/4 of the target, the middle range. Landscape monitor: a vertical strip
        // (half the width, full height); portrait: a lateral strip (full width, half the height).
        let inset = (4.0 * dpi).round() as i32;
        let landscape = cue.monitor_area.w >= cue.monitor_area.h;
        let (w, h) = if landscape {
            ((t.w / 4 - 2 * inset).max(1), (t.h - 2 * inset).max(1))
        } else {
            ((t.w - 2 * inset).max(1), (t.h / 4 - 2 * inset).max(1))
        };
        let rect = drop_box_rect(cue, dpi);
        // A plain strip. Once the pointer has rested on it, the gap opened for the incoming window is shown as an
        // inset cell (focus colour) at the gap's place along the group axis.
        let mut elements = vec![SvgElem::RoundedRect {
            x: 0.0,
            y: 0.0,
            w: w as f32,
            h: h as f32,
            rx: 8.0 * dpi,
            fill: Some((rgb, 0.18)),
            stroke: Some((rgb, 1.0, (3.0 * dpi).max(2.0))),
        }];
        if let Some(g) = cue.slot {
            let pad = 8.0 * dpi;
            let (cx, cy, cw, ch) = if landscape {
                (
                    pad,
                    (g.y - rect.y) as f32 + pad / 2.0,
                    w as f32 - 2.0 * pad,
                    g.h as f32 - pad,
                )
            } else {
                (
                    (g.x - rect.x) as f32 + pad / 2.0,
                    pad,
                    g.w as f32 - pad,
                    h as f32 - 2.0 * pad,
                )
            };
            elements.push(SvgElem::RoundedRect {
                x: cx,
                y: cy,
                w: cw.max(1.0),
                h: ch.max(1.0),
                rx: 5.0 * dpi,
                fill: Some((cue.incoming_rgb, 0.25)),
                stroke: Some((cue.incoming_rgb, 1.0, (3.0 * dpi).max(2.0))),
            });
        }
        // Group mode: the other zones (the flipped edge, the next window's entry quarter) as further boxes.
        for z in cue.zones.iter().skip(1) {
            elements.push(SvgElem::RoundedRect {
                x: (z.x - rect.x) as f32,
                y: (z.y - rect.y) as f32,
                w: z.w as f32,
                h: z.h as f32,
                rx: 8.0 * dpi,
                fill: Some((rgb, 0.18)),
                stroke: Some((rgb, 1.0, (3.0 * dpi).max(2.0))),
            });
        }
        return SvgScene {
            rect,
            dpi,
            horizontal: cue.horizontal,
            input: cue.input,
            kind: cue.kind,
            slide_offset: (0.0, 0.0),
            arrow_vector: (0.0, 0.0),
            key_label: None,
            committed: false,
            elements,
        };
    }
    let rect = place_cue_rect(cue, holes, dpi);
    let w = rect.w as f32;
    let h = rect.h as f32;
    let stroke = (2.0 * dpi).max(1.5);
    let thin = (1.5 * dpi).max(1.0);
    let card_r = 10.0 * dpi;

    let committed = matches!(
        cue.kind,
        CueKind::StackEntryCommitted { .. } | CueKind::StackExit { .. }
    );
    let key_label = match (cue.input, cue.kind) {
        (
            CueInput::Mouse { modifier },
            CueKind::StackEntryPreview { .. } | CueKind::StackEntryCommitted { .. },
        ) => Some(modifier),
        _ => None,
    };

    let t = (phase_ms % CUE_CYCLE_MS) as f32 / CUE_CYCLE_MS as f32;
    let wave = (t * std::f32::consts::TAU).sin();
    let pulse = 0.5 - 0.5 * (t * std::f32::consts::TAU).cos();

    let mut elements = Vec::with_capacity(28);
    let border_col = if committed {
        palette.accent
    } else {
        palette.card_border
    };
    let card_alpha = if palette.dark { 0.94 } else { 0.96 };
    elements.push(SvgElem::RoundedRect {
        x: 0.0,
        y: 0.0,
        w,
        h,
        rx: card_r,
        fill: Some((palette.card_bg, card_alpha)),
        stroke: Some((border_col, 0.95, if committed { stroke } else { thin })),
    });

    let keycap_reserve = if key_label.is_some() { 26.0 * dpi } else { 0.0 };
    let stage_h = (h - keycap_reserve).max(32.0 * dpi);
    let cx = w * 0.5;
    let cy = stage_h * 0.44;
    let amp = 8.0 * dpi;

    let (slide_offset, arrow_vector) = match cue.kind {
        CueKind::StackEntryPreview { .. } => {
            let win_w = (w * 0.42).max(20.0 * dpi);
            let win_h = (stage_h * 0.36).max(16.0 * dpi);
            let (dx, dy) = if cue.horizontal {
                (0.0, wave * amp)
            } else {
                (wave * amp, 0.0)
            };

            elements.push(SvgElem::RoundedRect {
                x: cx - win_w * 0.5,
                y: cy - win_h * 0.5,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.frame_fill, 0.85)),
                stroke: Some((palette.frame_stroke, 0.75, thin)),
            });

            let sx = cx - win_w * 0.5 + dx;
            let sy = cy - win_h * 0.5 + dy;
            elements.push(SvgElem::RoundedRect {
                x: sx,
                y: sy,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.accent, 0.24)),
                stroke: Some((palette.accent, 0.95, stroke)),
            });
            elements.push(SvgElem::Line {
                x1: sx + 3.0 * dpi,
                y1: sy + win_h * 0.28,
                x2: sx + win_w - 3.0 * dpi,
                y2: sy + win_h * 0.28,
                color: palette.accent,
                alpha: 0.85,
                width: thin,
            });

            let arrow_cy = stage_h * 0.82;
            let arrow_half = 11.0 * dpi;
            if cue.horizontal {
                push_double_arrow(
                    &mut elements,
                    cx,
                    arrow_cy,
                    0.0,
                    arrow_half,
                    palette.accent,
                    0.95,
                    stroke,
                );
                ((dx, dy), (0.0, 1.0))
            } else {
                push_double_arrow(
                    &mut elements,
                    cx,
                    arrow_cy,
                    arrow_half,
                    0.0,
                    palette.accent,
                    0.95,
                    stroke,
                );
                ((dx, dy), (1.0, 0.0))
            }
        }
        CueKind::StackEntryCommitted { direction } => {
            let win_w = (w * 0.44).max(20.0 * dpi);
            let win_h = (stage_h * 0.36).max(16.0 * dpi);
            let snap = 0.65 + 0.35 * pulse;
            let dir_f = if direction == 0 {
                1.0
            } else {
                direction as f32
            };
            let (dx, dy) = if cue.horizontal {
                (0.0, dir_f * amp * 0.65 * snap)
            } else {
                (dir_f * amp * 0.65 * snap, 0.0)
            };

            elements.push(SvgElem::RoundedRect {
                x: cx - win_w * 0.5 - dx * 0.35,
                y: cy - win_h * 0.5 - dy * 0.35,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.accent, 0.22)),
                stroke: Some((palette.accent, 0.80, thin)),
            });
            elements.push(SvgElem::RoundedRect {
                x: cx - win_w * 0.5 + dx * 0.45,
                y: cy - win_h * 0.5 + dy * 0.45,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.accent, 0.42)),
                stroke: Some((palette.accent, 1.0, stroke)),
            });

            let arrow_cy = stage_h * 0.82;
            let arrow_len = 13.0 * dpi;
            let av = if cue.horizontal {
                (0.0, dir_f)
            } else {
                (dir_f, 0.0)
            };
            push_arrow(
                &mut elements,
                cx - av.0 * arrow_len * 0.5,
                arrow_cy - av.1 * arrow_len * 0.5,
                cx + av.0 * arrow_len * 0.5,
                arrow_cy + av.1 * arrow_len * 0.5,
                palette.accent,
                1.0,
                stroke,
            );
            ((dx, dy), av)
        }
        CueKind::DropBox { .. } => ((0.0, 0.0), (0.0, 0.0)),
        CueKind::StackExit { trailing } => {
            let dir_f = if trailing { 1.0f32 } else { -1.0f32 };
            let slide = (0.35 + 0.65 * pulse) * 12.0 * dpi;
            let (dx, dy) = if cue.horizontal {
                (dir_f * slide, 0.0)
            } else {
                (0.0, dir_f * slide)
            };
            let win_w = (w * 0.36).max(18.0 * dpi);
            let win_h = (stage_h * 0.36).max(16.0 * dpi);

            elements.push(SvgElem::RoundedRect {
                x: cx - win_w * 0.5 - dx * 0.25,
                y: cy - win_h * 0.5 - dy * 0.25,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.frame_fill, 0.85)),
                stroke: Some((palette.frame_stroke, 0.85, thin)),
            });
            elements.push(SvgElem::RoundedRect {
                x: cx - win_w * 0.5 + dx,
                y: cy - win_h * 0.5 + dy,
                w: win_w,
                h: win_h,
                rx: 4.0 * dpi,
                fill: Some((palette.accent, 0.34)),
                stroke: Some((palette.accent, 1.0, stroke)),
            });

            let arrow_cy = stage_h * 0.82;
            let arrow_len = 16.0 * dpi;
            let av = if cue.horizontal {
                (dir_f, 0.0)
            } else {
                (0.0, dir_f)
            };
            push_arrow(
                &mut elements,
                cx - av.0 * arrow_len * 0.5,
                arrow_cy - av.1 * arrow_len * 0.5,
                cx + av.0 * arrow_len * 0.5,
                arrow_cy + av.1 * arrow_len * 0.5,
                palette.accent,
                1.0,
                stroke,
            );
            ((dx, dy), av)
        }
    };

    if let Some(label) = key_label {
        let pressed = matches!(cue.kind, CueKind::StackEntryCommitted { .. });
        let press_dy = if pressed {
            1.5 * dpi
        } else {
            pulse * 1.5 * dpi
        };
        let kw = (w * 0.68).max(48.0 * dpi);
        let kh = 20.0 * dpi;
        let kx = (w - kw) * 0.5;
        let ky = h - kh - 6.0 * dpi + press_dy;
        let (k_fill, k_stroke, k_ink) = if pressed {
            (palette.accent, palette.accent, 0xFFFFFF)
        } else {
            (palette.key_bg, palette.key_border, palette.ink)
        };
        elements.push(SvgElem::RoundedRect {
            x: kx,
            y: ky,
            w: kw,
            h: kh,
            rx: 5.0 * dpi,
            fill: Some((k_fill, 0.98)),
            stroke: Some((k_stroke, 0.95, thin)),
        });
        push_vector_label(
            &mut elements,
            label,
            kx + kw * 0.5,
            ky + kh * 0.5,
            8.5 * dpi,
            k_ink,
            (1.5 * dpi).max(1.2),
        );
    }

    SvgScene {
        rect,
        dpi,
        horizontal: cue.horizontal,
        input: cue.input,
        kind: cue.kind,
        slide_offset,
        arrow_vector,
        key_label,
        committed,
        elements,
    }
}

/// Serialize an evaluated `SvgScene` to valid standalone SVG 1.1 markup.
#[cfg_attr(not(test), allow(dead_code))]
pub fn to_svg_xml(scene: &SvgScene) -> String {
    let mut out = String::with_capacity(1024);
    let orient = if scene.horizontal {
        "landscape"
    } else {
        "portrait"
    };
    let mode = match scene.kind {
        CueKind::StackEntryPreview { .. } => "preview",
        CueKind::StackEntryCommitted { .. } => "committed",
        CueKind::StackExit { .. } => "exit",
        CueKind::DropBox { .. } => "dropbox",
    };
    let input = match scene.input {
        CueInput::Mouse { .. } => "mouse",
        CueInput::Trackpad => "trackpad",
    };
    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\" data-orientation=\"{orient}\" data-mode=\"{mode}\" data-input=\"{input}\"",
        scene.rect.w, scene.rect.h, scene.rect.w, scene.rect.h
    );
    if let Some(key) = scene.key_label {
        let _ = write!(out, " data-modifier=\"{key}\"");
    }
    out.push('>');
    for el in &scene.elements {
        match el {
            SvgElem::RoundedRect {
                x,
                y,
                w,
                h,
                rx,
                fill,
                stroke,
            } => {
                let _ = write!(
                    out,
                    "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" rx=\"{rx:.1}\""
                );
                match fill {
                    Some((c, a)) => {
                        let _ = write!(out, " fill=\"#{c:06X}\" fill-opacity=\"{a:.2}\"");
                    }
                    None => out.push_str(" fill=\"none\""),
                }
                if let Some((c, a, sw)) = stroke {
                    let _ = write!(
                        out,
                        " stroke=\"#{c:06X}\" stroke-opacity=\"{a:.2}\" stroke-width=\"{sw:.1}\""
                    );
                }
                out.push_str("/>");
            }
            SvgElem::Line {
                x1,
                y1,
                x2,
                y2,
                color,
                alpha,
                width,
            } => {
                let _ = write!(
                    out,
                    "<line x1=\"{x1:.1}\" y1=\"{y1:.1}\" x2=\"{x2:.1}\" y2=\"{y2:.1}\" stroke=\"#{color:06X}\" stroke-opacity=\"{alpha:.2}\" stroke-width=\"{width:.1}\" stroke-linecap=\"round\"/>"
                );
            }
            SvgElem::Polyline {
                points,
                color,
                alpha,
                width,
            } => {
                out.push_str("<polyline fill=\"none\" points=\"");
                for (i, (px, py)) in points.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    let _ = write!(out, "{px:.1},{py:.1}");
                }
                let _ = write!(
                    out,
                    "\" stroke=\"#{color:06X}\" stroke-opacity=\"{alpha:.2}\" stroke-width=\"{width:.1}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>"
                );
            }
        }
    }
    out.push_str("</svg>");
    out
}

#[allow(clippy::too_many_arguments)]
fn push_arrow(
    out: &mut Vec<SvgElem>,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    color: u32,
    alpha: f32,
    width: f32,
) {
    out.push(SvgElem::Line {
        x1,
        y1,
        x2,
        y2,
        color,
        alpha,
        width,
    });
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = dx.hypot(dy).max(1.0);
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;
    let head = (len * 0.42).clamp(4.0, 9.0);
    out.push(SvgElem::Polyline {
        points: vec![
            (
                x2 - ux * head + px * head * 0.7,
                y2 - uy * head + py * head * 0.7,
            ),
            (x2, y2),
            (
                x2 - ux * head - px * head * 0.7,
                y2 - uy * head - py * head * 0.7,
            ),
        ],
        color,
        alpha,
        width,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_double_arrow(
    out: &mut Vec<SvgElem>,
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    color: u32,
    alpha: f32,
    width: f32,
) {
    let x1 = cx - hx;
    let y1 = cy - hy;
    let x2 = cx + hx;
    let y2 = cy + hy;
    out.push(SvgElem::Line {
        x1,
        y1,
        x2,
        y2,
        color,
        alpha,
        width,
    });
    let len = (2.0 * hx).hypot(2.0 * hy).max(1.0);
    let ux = (2.0 * hx) / len;
    let uy = (2.0 * hy) / len;
    let px = -uy;
    let py = ux;
    let head = (len * 0.28).clamp(3.5, 7.5);
    out.push(SvgElem::Polyline {
        points: vec![
            (
                x2 - ux * head + px * head * 0.75,
                y2 - uy * head + py * head * 0.75,
            ),
            (x2, y2),
            (
                x2 - ux * head - px * head * 0.75,
                y2 - uy * head - py * head * 0.75,
            ),
        ],
        color,
        alpha,
        width,
    });
    out.push(SvgElem::Polyline {
        points: vec![
            (
                x1 + ux * head + px * head * 0.75,
                y1 + uy * head + py * head * 0.75,
            ),
            (x1, y1),
            (
                x1 + ux * head - px * head * 0.75,
                y1 + uy * head - py * head * 0.75,
            ),
        ],
        color,
        alpha,
        width,
    });
}

fn glyph_strokes(ch: char) -> &'static [&'static [(f32, f32)]] {
    match ch.to_ascii_uppercase() {
        'S' => &[&[
            (1.0, 0.15),
            (0.2, 0.0),
            (0.0, 0.22),
            (0.15, 0.48),
            (0.85, 0.52),
            (1.0, 0.78),
            (0.8, 1.0),
            (0.0, 0.85),
        ]],
        'H' => &[
            &[(0.0, 0.0), (0.0, 1.0)],
            &[(1.0, 0.0), (1.0, 1.0)],
            &[(0.0, 0.5), (1.0, 0.5)],
        ],
        'I' => &[
            &[(0.2, 0.0), (0.8, 0.0)],
            &[(0.5, 0.0), (0.5, 1.0)],
            &[(0.2, 1.0), (0.8, 1.0)],
        ],
        'F' => &[
            &[(1.0, 0.0), (0.0, 0.0), (0.0, 1.0)],
            &[(0.0, 0.5), (0.75, 0.5)],
        ],
        'T' => &[&[(0.0, 0.0), (1.0, 0.0)], &[(0.5, 0.0), (0.5, 1.0)]],
        'C' => &[&[
            (1.0, 0.15),
            (0.3, 0.0),
            (0.0, 0.25),
            (0.0, 0.75),
            (0.3, 1.0),
            (1.0, 0.85),
        ]],
        'R' => &[
            &[
                (0.0, 1.0),
                (0.0, 0.0),
                (0.75, 0.0),
                (1.0, 0.2),
                (0.75, 0.5),
                (0.0, 0.5),
            ],
            &[(0.45, 0.5), (1.0, 1.0)],
        ],
        'L' => &[&[(0.0, 0.0), (0.0, 1.0), (1.0, 1.0)]],
        'A' => &[
            &[(0.0, 1.0), (0.5, 0.0), (1.0, 1.0)],
            &[(0.2, 0.65), (0.8, 0.65)],
        ],
        _ => &[],
    }
}

fn push_vector_label(
    out: &mut Vec<SvgElem>,
    label: &str,
    cx: f32,
    cy: f32,
    char_h: f32,
    color: u32,
    width: f32,
) {
    let chars: Vec<char> = label.chars().collect();
    if chars.is_empty() {
        return;
    }
    let char_w = char_h * 0.62;
    let gap = char_h * 0.28;
    let total_w = chars.len() as f32 * char_w + (chars.len().saturating_sub(1)) as f32 * gap;
    let start_x = cx - total_w * 0.5;
    let top_y = cy - char_h * 0.5;
    for (idx, ch) in chars.into_iter().enumerate() {
        let ox = start_x + idx as f32 * (char_w + gap);
        for stroke_pts in glyph_strokes(ch) {
            let points = stroke_pts
                .iter()
                .map(|&(gx, gy)| (ox + gx * char_w, top_y + gy * char_h))
                .collect();
            out.push(SvgElem::Polyline {
                points,
                color,
                alpha: 1.0,
                width,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_box_is_a_quarter_of_the_target_vertical_on_landscape_lateral_on_portrait() {
        let kind = CueKind::DropBox { rgb: 0xA855F7 };
        let pal = CuePalette::from_system(true, 0);
        let land = evaluate_cue(
            &sample_cue(true, CueInput::Trackpad, kind),
            0,
            pal,
            &[],
            1.0,
        );
        assert_eq!((land.rect.w, land.rect.h), (700 / 4 - 8, 600 - 8));
        let port = evaluate_cue(
            &sample_cue(false, CueInput::Trackpad, kind),
            0,
            pal,
            &[],
            1.0,
        );
        assert_eq!((port.rect.w, port.rect.h), (700 - 8, 600 / 4 - 8));
    }

    fn sample_cue(horizontal: bool, input: CueInput, kind: CueKind) -> GestureCue {
        let monitor_area = if horizontal {
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            }
        } else {
            Rect {
                x: 0,
                y: 0,
                w: 1080,
                h: 1880,
            }
        };
        GestureCue {
            slot: None,
            zones: Vec::new(),
            zone_trailing: false,
            incoming_rgb: 0x3B82F6,
            monitor: "MON0".into(),
            monitor_area,
            held_rect: Rect {
                x: 300,
                y: 300,
                w: 600,
                h: 500,
            },
            target_rect: Some(Rect {
                x: 400,
                y: 200,
                w: 700,
                h: 600,
            }),
            horizontal,
            first_toward_end: false,
            input,
            kind,
            started_at: Instant::now(),
        }
    }

    #[test]
    fn landscape_and_portrait_rotate_animation_and_arrow_axis() {
        let pal = CuePalette::from_system(true, 0x00F6823B);
        let land = evaluate_cue(
            &sample_cue(
                true,
                CueInput::Trackpad,
                CueKind::StackEntryPreview { after: false },
            ),
            300,
            pal,
            &[],
            1.0,
        );
        let port = evaluate_cue(
            &sample_cue(
                false,
                CueInput::Trackpad,
                CueKind::StackEntryPreview { after: false },
            ),
            300,
            pal,
            &[],
            1.0,
        );
        assert!(land.slide_offset.0.abs() < 1e-4 && land.slide_offset.1.abs() > 1.0);
        assert_eq!(land.arrow_vector, (0.0, 1.0));
        assert!(port.slide_offset.1.abs() < 1e-4 && port.slide_offset.0.abs() > 1.0);
        assert_eq!(port.arrow_vector, (1.0, 0.0));
        assert!(land.key_label.is_none() && port.key_label.is_none());

        let land_svg = to_svg_xml(&land);
        let port_svg = to_svg_xml(&port);
        assert!(land_svg.contains("data-orientation=\"landscape\""));
        assert!(land_svg.contains("data-input=\"trackpad\""));
        assert!(!land_svg.contains("data-modifier="));
        assert!(port_svg.contains("data-orientation=\"portrait\""));
    }

    #[test]
    fn mouse_cue_displays_actual_configured_modifier_and_transitions_to_committed() {
        let pal = CuePalette::from_system(false, 0x00EB6325);
        for modifier in ["Shift", "Ctrl", "Alt"] {
            let prev = evaluate_cue(
                &sample_cue(
                    true,
                    CueInput::Mouse { modifier },
                    CueKind::StackEntryPreview { after: true },
                ),
                150,
                pal,
                &[],
                1.0,
            );
            let comm = evaluate_cue(
                &sample_cue(
                    true,
                    CueInput::Mouse { modifier },
                    CueKind::StackEntryCommitted { direction: 0 },
                ),
                150,
                pal,
                &[],
                1.0,
            );
            assert_eq!(prev.key_label, Some(modifier));
            assert!(!prev.committed);
            assert_eq!(comm.key_label, Some(modifier));
            assert!(comm.committed);
            assert_ne!(prev.elements, comm.elements);
            let xml = to_svg_xml(&prev);
            assert!(xml.contains(&format!("data-modifier=\"{modifier}\"")));
            assert!(xml.contains("data-mode=\"preview\""));
            assert!(to_svg_xml(&comm).contains("data-mode=\"committed\""));
        }
    }

    #[test]
    fn stack_exit_cue_rotates_with_orientation_and_direction() {
        let pal = CuePalette::from_system(true, 0x00F6823B);
        let land_left = evaluate_cue(
            &sample_cue(
                true,
                CueInput::Trackpad,
                CueKind::StackExit { trailing: false },
            ),
            400,
            pal,
            &[],
            1.0,
        );
        let land_right = evaluate_cue(
            &sample_cue(
                true,
                CueInput::Trackpad,
                CueKind::StackExit { trailing: true },
            ),
            400,
            pal,
            &[],
            1.0,
        );
        let port_up = evaluate_cue(
            &sample_cue(
                false,
                CueInput::Trackpad,
                CueKind::StackExit { trailing: false },
            ),
            400,
            pal,
            &[],
            1.0,
        );
        let port_down = evaluate_cue(
            &sample_cue(
                false,
                CueInput::Trackpad,
                CueKind::StackExit { trailing: true },
            ),
            400,
            pal,
            &[],
            1.0,
        );
        assert!(land_left.slide_offset.0 < 0.0 && land_left.arrow_vector == (-1.0, 0.0));
        assert!(land_right.slide_offset.0 > 0.0 && land_right.arrow_vector == (1.0, 0.0));
        assert!(port_up.slide_offset.1 < 0.0 && port_up.arrow_vector == (0.0, -1.0));
        assert!(port_down.slide_offset.1 > 0.0 && port_down.arrow_vector == (0.0, 1.0));
    }

    #[test]
    fn cue_avoids_pip_holes_scales_with_dpi_and_follows_theme_and_accent() {
        let cue = sample_cue(
            true,
            CueInput::Mouse { modifier: "Ctrl" },
            CueKind::StackEntryPreview { after: false },
        );
        let r100 = place_cue_rect(&cue, &[], 1.0);
        let r200 = place_cue_rect(&cue, &[], 2.0);
        assert!(r200.w >= r100.w * 2 - 2 && r200.h >= r100.h * 2 - 2);

        let pip = r100;
        let relocated = place_cue_rect(&cue, &[pip], 1.0);
        assert_eq!(
            overlap_area(relocated, pip),
            0,
            "cue must not obscure PiP hole"
        );
        assert!(relocated.x >= cue.monitor_area.x);
        assert!(relocated.y >= cue.monitor_area.y);
        assert!(relocated.x + relocated.w <= cue.monitor_area.x + cue.monitor_area.w);
        assert!(relocated.y + relocated.h <= cue.monitor_area.y + cue.monitor_area.h);

        let dark_pal = CuePalette::from_system(true, 0x00112233);
        let light_pal = CuePalette::from_system(false, 0x00445566);
        assert_ne!(dark_pal.card_bg, light_pal.card_bg);
        assert_ne!(dark_pal.ink, light_pal.ink);
        assert_eq!(dark_pal.accent, 0x332211);
        assert_eq!(light_pal.accent, 0x665544);
    }
}

#[cfg(test)]
mod zone_side_tests {
    use super::*;
    #[test]
    fn the_zone_is_three_quarters_of_the_target_on_the_side_the_window_comes_from() {
        let kind = CueKind::DropBox { rgb: 0xA855F7 };
        for landscape in [true, false] {
            let area = if landscape {
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1000,
                }
            } else {
                Rect {
                    x: 0,
                    y: 0,
                    w: 1000,
                    h: 1920,
                }
            };
            let t = Rect {
                x: 100,
                y: 100,
                w: 800,
                h: 800,
            };
            let rect = |trailing: bool| {
                let c = GestureCue {
                    slot: None,
                    zone_trailing: trailing,
                    zones: Vec::new(),
                    incoming_rgb: 0x3B82F6,
                    monitor: "M".into(),
                    monitor_area: area,
                    held_rect: t,
                    target_rect: Some(t),
                    horizontal: landscape,
                    first_toward_end: false,
                    input: CueInput::Trackpad,
                    kind,
                    started_at: std::time::Instant::now(),
                };
                drop_box_rect(&c, 1.0)
            };
            let (lead, trail) = (rect(false), rect(true));
            let (lead_end, trail_start) = if landscape {
                (t.x + t.w / 2, t.x + t.w / 4)
            } else {
                (t.y + t.h / 2, t.y + t.h / 4)
            };
            if landscape {
                assert!(
                    lead.x + lead.w <= lead_end,
                    "leading zone is the left three quarters: {lead:?}"
                );
                assert!(
                    trail.x >= trail_start,
                    "trailing zone is the right three quarters: {trail:?}"
                );
            } else {
                assert!(
                    lead.y + lead.h <= lead_end,
                    "leading zone is the top three quarters: {lead:?}"
                );
                assert!(
                    trail.y >= trail_start,
                    "trailing zone is the bottom three quarters: {trail:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod slot_bar_tests {
    use super::*;

    #[test]
    fn slot_bar_between_sits_on_the_target_edge_and_rotates_with_the_strip() {
        // Landscape strip: insertion is along x, so the bar is a vertical line on the tile edge.
        let land = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let tile = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1140,
        };
        let leading = slot_bar_between(tile, land, true, false).expect("leading bar");
        assert!(!leading.horizontal, "a landscape strip inserts along x");
        assert_eq!(
            leading.rect,
            Rect {
                x: 961,
                y: 0,
                w: SLOT_BAR_PX,
                h: 1140
            },
            "bar centred on the tile's leading edge"
        );
        let trailing = slot_bar_between(tile, land, true, true).expect("trailing bar");
        assert_eq!(
            trailing.rect,
            Rect {
                x: 1916,
                y: 0,
                w: SLOT_BAR_PX,
                h: 1140
            }
        );
        // Portrait strip: insertion is along y, so the bar is a horizontal line.
        let port = Rect {
            x: 0,
            y: 0,
            w: 1080,
            h: 1880,
        };
        let tall = Rect {
            x: 0,
            y: 943,
            w: 1080,
            h: 937,
        };
        let top = slot_bar_between(tall, port, false, false).expect("top bar");
        assert!(top.horizontal, "a portrait strip inserts along y");
        assert_eq!(
            top.rect,
            Rect {
                x: 0,
                y: 941,
                w: 1080,
                h: SLOT_BAR_PX
            }
        );
        let bottom = slot_bar_between(tall, port, false, true).expect("bottom bar");
        assert_eq!(
            bottom.rect,
            Rect {
                x: 0,
                y: 1876,
                w: 1080,
                h: SLOT_BAR_PX
            }
        );
    }

    #[test]
    fn slot_bar_between_clips_to_the_work_area_and_rejects_a_tile_outside_it() {
        let land = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        // A tile spilling off the leading edge: the bar starts at the work area, cross extent clipped.
        let spilling = Rect {
            x: -50,
            y: 10,
            w: 200,
            h: 100,
        };
        let bar = slot_bar_between(spilling, land, true, false).expect("clipped bar");
        assert_eq!(
            bar.rect,
            Rect {
                x: 0,
                y: 10,
                w: SLOT_BAR_PX,
                h: 100
            }
        );
        // A trailing edge past the monitor is clamped inside it.
        let beyond = Rect {
            x: 1900,
            y: 0,
            w: 100,
            h: 100,
        };
        let bar = slot_bar_between(beyond, land, true, true).expect("clamped bar");
        assert_eq!(
            bar.rect,
            Rect {
                x: 1916,
                y: 0,
                w: SLOT_BAR_PX,
                h: 100
            }
        );
        // Clipped on the trailing side of the work area too.
        let bar = slot_bar_between(beyond, land, true, false).expect("clipped leading bar");
        assert_eq!(bar.rect.x, 1898);
        assert_eq!(bar.rect.w, SLOT_BAR_PX);
        // A tile on another monitor leaves nothing to draw on this one.
        let other = Rect {
            x: 1920,
            y: 0,
            w: 500,
            h: 500,
        };
        assert_eq!(slot_bar_between(other, land, true, false), None);
        assert_eq!(slot_bar_between(other, land, false, true), None);
    }

    #[test]
    fn slot_bar_in_gap_centres_across_the_insertion_gap() {
        let land = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        // Landscape strip: a stack column inserts into a vertical gap, so the bar runs horizontally.
        let gap = Rect {
            x: 100,
            y: 500,
            w: 400,
            h: 6,
        };
        let bar = slot_bar_in_gap(gap, true, land).expect("gap bar");
        assert!(bar.horizontal);
        assert_eq!(
            bar.rect,
            Rect {
                x: 100,
                y: 501,
                w: 400,
                h: SLOT_BAR_PX
            }
        );
        // The gap clipped at the bottom edge keeps the bar inside the work area.
        let bottom_gap = Rect {
            x: 100,
            y: 1138,
            w: 400,
            h: 6,
        };
        let bar = slot_bar_in_gap(bottom_gap, true, land).expect("clipped gap bar");
        assert_eq!(bar.rect.y, 1136);
        assert_eq!(bar.rect.y + bar.rect.h, 1140);
        // Portrait strip: a lateral gap gives a vertical bar centred on the gap.
        let port = Rect {
            x: 0,
            y: 0,
            w: 1080,
            h: 1880,
        };
        let side_gap = Rect {
            x: 500,
            y: 50,
            w: 6,
            h: 400,
        };
        let bar = slot_bar_in_gap(side_gap, false, port).expect("portrait gap bar");
        assert!(!bar.horizontal);
        assert_eq!(
            bar.rect,
            Rect {
                x: 501,
                y: 50,
                w: SLOT_BAR_PX,
                h: 400
            }
        );
        // A gap outside the work area or touching it with zero area draws nothing.
        assert_eq!(
            slot_bar_in_gap(
                Rect {
                    x: 1920,
                    y: 0,
                    w: 10,
                    h: 6
                },
                true,
                land
            ),
            None
        );
        assert_eq!(
            slot_bar_in_gap(
                Rect {
                    x: 0,
                    y: 1140,
                    w: 100,
                    h: 0
                },
                true,
                land
            ),
            None
        );
    }

    #[test]
    fn drop_box_draws_the_opened_slot_cell_and_extra_group_zones() {
        let target = Rect {
            x: 400,
            y: 200,
            w: 700,
            h: 600,
        };
        let gap = Rect {
            x: 599,
            y: 260,
            w: 120,
            h: 80,
        };
        let cube = |slot: Option<Rect>, zones: Vec<Rect>| GestureCue {
            slot,
            zones,
            zone_trailing: false,
            incoming_rgb: 0x3B82F6,
            monitor: "MON0".into(),
            monitor_area: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            held_rect: Rect {
                x: 300,
                y: 300,
                w: 600,
                h: 500,
            },
            target_rect: Some(target),
            horizontal: true,
            first_toward_end: false,
            input: CueInput::Trackpad,
            kind: CueKind::DropBox { rgb: 0xA855F7 },
            started_at: Instant::now(),
        };
        let pal = CuePalette::from_system(true, 0);
        let plain = evaluate_cue(&cube(None, Vec::new()), 0, pal, &[], 1.0);
        assert_eq!(plain.elements.len(), 1, "drop box alone has one element");
        let rect = plain.rect;
        assert_eq!(
            rect,
            drop_box_rect(&cube(None, Vec::new()), 1.0),
            "the scene rect is the drop box rect"
        );
        let with_slot = evaluate_cue(&cube(Some(gap), Vec::new()), 0, pal, &[], 1.0);
        assert_eq!(
            with_slot.elements.len(),
            2,
            "a rested pointer adds the incoming cell"
        );
        let SvgElem::RoundedRect {
            x,
            y,
            w,
            h,
            rx,
            fill,
            stroke,
        } = with_slot.elements[1]
        else {
            panic!("the slot cell must be a rounded rect");
        };
        assert_eq!(
            (x, y, w, h, rx),
            (
                8.0,
                (gap.y - rect.y) as f32 + 4.0,
                rect.w as f32 - 16.0,
                gap.h as f32 - 8.0,
                5.0
            ),
            "the cell is inset inside the box at the gap's place along the column"
        );
        assert_eq!(fill, Some((0x3B82F6, 0.25)));
        assert_eq!(stroke, Some((0x3B82F6, 1.0, 3.0)));
        // Group mode: the primary zone is the drop box itself; every further zone is another box.
        let primary = Rect {
            x: 579,
            y: 204,
            w: 167,
            h: 592,
        };
        let other = Rect {
            x: 1000,
            y: 300,
            w: 100,
            h: 100,
        };
        let third = Rect {
            x: 1200,
            y: 300,
            w: 100,
            h: 100,
        };
        let grouped = evaluate_cue(&cube(None, vec![primary, other, third]), 0, pal, &[], 1.0);
        assert_eq!(
            grouped.elements.len(),
            3,
            "the primary zone is not repeated; one box per further zone"
        );
        let SvgElem::RoundedRect {
            x, y, w, h, fill, ..
        } = grouped.elements[1]
        else {
            panic!("a group zone must be a rounded rect");
        };
        assert_eq!(
            (x, y, w, h),
            (
                (other.x - rect.x) as f32,
                (other.y - rect.y) as f32,
                100.0,
                100.0
            )
        );
        assert_eq!(fill, Some((0xA855F7, 0.18)));
        let SvgElem::RoundedRect { x, y, .. } = grouped.elements[2] else {
            panic!("a group zone must be a rounded rect");
        };
        assert_eq!(
            (x, y),
            ((third.x - rect.x) as f32, (third.y - rect.y) as f32)
        );
    }

    /// A degenerate or transient work area narrower than the bar (0..=SLOT_BAR_PX px on the bar's
    /// thickness axis) never panics: it draws no bar when the bar cannot fit and a clipped bar that
    /// stays inside the work area otherwise, on both axes.
    #[test]
    fn slot_bar_does_not_panic_on_a_work_area_narrower_than_the_bar() {
        for size in 0..=SLOT_BAR_PX {
            // Vertical bar (landscape strip / lateral gap): thickness along x.
            let area_x = Rect {
                x: 0,
                y: 0,
                w: size,
                h: 100,
            };
            let target_x = Rect {
                x: 0,
                y: 0,
                w: size,
                h: 100,
            };
            let gap_x = Rect {
                x: 0,
                y: 10,
                w: size,
                h: 20,
            };
            for trailing in [false, true] {
                let bar = slot_bar_between(target_x, area_x, true, trailing);
                if size < SLOT_BAR_PX {
                    assert_eq!(
                        bar, None,
                        "width {size}: a {SLOT_BAR_PX} px vertical bar cannot fit"
                    );
                } else {
                    let bar = bar.expect("the bar fits at exactly its own thickness");
                    assert_eq!(
                        bar.rect,
                        Rect {
                            x: 0,
                            y: 0,
                            w: SLOT_BAR_PX,
                            h: 100
                        },
                        "width {size}: the bar fills the degenerate work area"
                    );
                }
            }
            let gap_bar = slot_bar_in_gap(gap_x, false, area_x);
            if size < SLOT_BAR_PX {
                assert_eq!(gap_bar, None, "lateral gap in a {size} px wide work area");
            } else {
                assert_eq!(
                    gap_bar.map(|b| b.rect),
                    Some(Rect {
                        x: 0,
                        y: 10,
                        w: SLOT_BAR_PX,
                        h: 20
                    })
                );
            }
            // Horizontal bar (portrait strip / stacked gap): thickness along y.
            let area_y = Rect {
                x: 0,
                y: 0,
                w: 100,
                h: size,
            };
            let target_y = Rect {
                x: 0,
                y: 0,
                w: 100,
                h: size,
            };
            let gap_y = Rect {
                x: 10,
                y: 0,
                w: 20,
                h: size,
            };
            for trailing in [false, true] {
                let bar = slot_bar_between(target_y, area_y, false, trailing);
                if size < SLOT_BAR_PX {
                    assert_eq!(
                        bar, None,
                        "height {size}: a {SLOT_BAR_PX} px horizontal bar cannot fit"
                    );
                } else {
                    let bar = bar.expect("the bar fits at exactly its own thickness");
                    assert_eq!(
                        bar.rect,
                        Rect {
                            x: 0,
                            y: 0,
                            w: 100,
                            h: SLOT_BAR_PX
                        },
                        "height {size}: the bar fills the degenerate work area"
                    );
                }
            }
            let gap_bar = slot_bar_in_gap(gap_y, true, area_y);
            if size < SLOT_BAR_PX {
                assert_eq!(gap_bar, None, "stack gap in a {size} px tall work area");
            } else {
                assert_eq!(
                    gap_bar.map(|b| b.rect),
                    Some(Rect {
                        x: 10,
                        y: 0,
                        w: 20,
                        h: SLOT_BAR_PX
                    })
                );
            }
        }
    }
}

#[cfg(test)]
mod cue_palette_tests {
    use super::*;

    /// DWM reports no accent colour as 0; the cue palette then uses the theme's own blue.
    #[test]
    fn cue_palette_falls_back_to_the_theme_accent_when_dwm_reports_none() {
        let dark = CuePalette::from_system(true, 0);
        let light = CuePalette::from_system(false, 0);
        assert_eq!(dark.accent, 0x60A5FA);
        assert_eq!(light.accent, 0x2563EB);
        assert_ne!(dark.accent, light.accent);
        // A real accent colour arrives as COLORREF 0x00BBGGRR and becomes 0xRRGGBB.
        let accent = CuePalette::from_system(true, 0x00D47800);
        assert_eq!(accent.accent, 0x0078D4);
    }
}
