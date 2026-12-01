//! Test pattern windows: every pixel of a pattern window is predictable from its window id, the pixel's position
//! inside the window and the frame counter the window presented. A captured pixel can therefore be checked
//! exactly, and a wrong pixel says what went wrong: wrong window (id), shifted or scaled content (x, y), stale or
//! skipped frame (counter), or torn frame (two counters in one window).
//!
//! Layout (window-local, top-left origin):
//! - counter column, `x < COUNTER_COLUMN`: `R = c & 0xFF`, `G = (c >> 8) & 0xFF`, `B = COUNTER_MARK | id`
//! - pattern, `x >= COUNTER_COLUMN`: `R = x & 0xFF`, `G = y & 0xFF`,
//!   `B = 0x80 | id << 4 | (x >> 8 & 3) << 2 | (y >> 8 & 3)`
//!
//! The pattern repeats every `PERIOD` (1024) pixels, so a pixel decodes to its window-local position modulo 1024;
//! a window up to `MAX_SIZE` is located exactly from that plus a hint within +-512 px (the OS rect or the plan),
//! see `resolve_origin`. Window id is 0..=7, so pattern pixels of different windows never collide. The counter
//! column's blue (`0x55`) never occurs in the pattern (pattern blue is always >= 0x80).
//! Proven bit-exact through DWM + DXGI duplication on three monitors including a rotated one
//! (docs/FEASIBILITY.md, P3).

pub const COUNTER_COLUMN: i32 = 8;
/// Counter-column blue is `COUNTER_MARK | id` (0x41..=0x46): never a pattern blue (>= 0x80) and never the
/// wallpaper's 0x5A.
pub const COUNTER_MARK: u8 = 0x40;
pub const MAX_ID: u32 = 7;
/// Window ids a pattern window may use. Ids 0 and 7 are reserved: Planor's border colours (#10B981 / #3B82F6,
/// #A855F7, #93C5FD) have blue >= 0x80 and decode as pattern pixels of id 0 or 7, so the verifier treats those
/// ids as non-pattern.
pub const IDS: std::ops::RangeInclusive<u32> = 1..=6;
pub const PERIOD: i32 = 1024;
pub const MAX_SIZE: i32 = 4096;

/// Expected RGB of window `id` at window-local `(x, y)` while it shows frame `counter`.
pub fn expected(id: u32, x: i32, y: i32, counter: u32) -> [u8; 3] {
    debug_assert!(id <= MAX_ID && (0..MAX_SIZE).contains(&x) && (0..MAX_SIZE).contains(&y));
    if x < COUNTER_COLUMN {
        [
            (counter & 0xFF) as u8,
            ((counter >> 8) & 0xFF) as u8,
            COUNTER_MARK | id as u8,
        ]
    } else {
        [
            (x & 0xFF) as u8,
            (y & 0xFF) as u8,
            (0x80 | (id << 4) | ((((x >> 8) & 3) << 2) | ((y >> 8) & 3)) as u32) as u8,
        ]
    }
}

/// What a captured pixel says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A counter-column pixel of window `id` carrying the low 16 bits of the frame counter.
    Counter { id: u32, counter: u16 },
    /// A pattern pixel of window `id` at window-local `(x, y)` modulo `PERIOD`.
    Pattern { id: u32, x: i32, y: i32 },
    /// Not a pattern colour at all (wallpaper, another window, a border, a cursor).
    Foreign,
}

/// Decode one captured pixel. `x`/`y` come back exactly when the pixel is an untouched pattern pixel.
pub fn decode(rgb: [u8; 3]) -> Decoded {
    let [r, g, b] = rgb;
    if b & 0xF8 == COUNTER_MARK && IDS.contains(&((b & 7) as u32)) {
        return Decoded::Counter {
            id: (b & 7) as u32,
            counter: r as u16 | (g as u16) << 8,
        };
    }
    if b & 0x80 == 0 {
        return Decoded::Foreign;
    }
    let id = ((b >> 4) & 7) as u32;
    let x = (((b >> 2) & 3) as i32) << 8 | r as i32;
    let y = ((b & 3) as i32) << 8 | g as i32;
    if !IDS.contains(&id) {
        return Decoded::Foreign;
    }
    Decoded::Pattern { id, x, y }
}

/// Exact window-local coordinate from a decoded (modulo `PERIOD`) one: `screen` is the pixel's screen
/// coordinate, `hint_origin` the window origin the plan or OS reports. Exact while the real origin is within
/// `PERIOD / 2` of the hint.
pub fn resolve_local(screen: i32, decoded: i32, hint_origin: i32) -> i32 {
    let approx = screen - hint_origin;
    let k = (approx - decoded + PERIOD / 2).div_euclid(PERIOD);
    decoded + k * PERIOD
}

/// Fill a BGRA buffer (`width * height * 4`, tightly packed) with window `id`'s pattern for `counter`.
pub fn fill_bgra(id: u32, width: i32, height: i32, counter: u32, out: &mut [u8]) {
    assert!(width <= MAX_SIZE && height <= MAX_SIZE && out.len() >= (width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let [r, g, b] = expected(id, x, y, counter);
            let i = ((y * width + x) * 4) as usize;
            out[i..i + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
}

/// Fill only the counter column (BGRA, `COUNTER_COLUMN * height * 4`) for `counter`.
pub fn fill_counter_bgra(id: u32, height: i32, counter: u32, out: &mut [u8]) {
    let [r, g, b] = expected(id, 0, 0, counter);
    for p in out[..(COUNTER_COLUMN * height * 4) as usize]
        .as_chunks_mut::<4>()
        .0
    {
        p.copy_from_slice(&[b, g, r, 255]);
    }
}

/// Result of checking one window's area in a captured frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct WindowCheck {
    /// Counter read from the top of the counter column (low 16 bits); `None` when the column is not visible.
    pub counter: Option<u16>,
    /// The counter column's top and bottom disagree: the frame shows two presents of the window (tearing).
    pub torn: bool,
    pub pixels: u64,
    pub mismatched: u64,
    /// Mismatches whose captured pixel decodes as another pattern window (content escaping into this one).
    pub foreign_pattern: u64,
    /// Mismatches that decode as this window's pattern but at another position (shifted or scaled content).
    pub displaced: u64,
    /// Bounding box of mismatches, window-local `[x0, y0, x1, y1)`.
    pub bad_box: Option<[i32; 4]>,
}

/// Check a window of `width x height` whose pixels are read through `at(x, y)` (window-local) against the
/// pattern. `masked(x, y)` excludes pixels (cursor, taskbar); masked pixels are not counted in `pixels`.
pub fn check_window(
    id: u32,
    width: i32,
    height: i32,
    at: impl Fn(i32, i32) -> [u8; 3],
    masked: impl Fn(i32, i32) -> bool,
) -> WindowCheck {
    let mut out = WindowCheck::default();
    let read_counter = |y: i32| match (!masked(0, y)).then(|| decode(at(0, y))) {
        Some(Decoded::Counter { id: i, counter }) if i == id => Some(counter),
        _ => None,
    };
    let top = read_counter(0);
    let bottom = read_counter(height - 1);
    out.counter = top.or(bottom);
    out.torn = matches!((top, bottom), (Some(a), Some(b)) if a != b);
    let counter = out.counter.unwrap_or(0) as u32;
    for y in 0..height {
        for x in 0..width {
            if masked(x, y) {
                continue;
            }
            out.pixels += 1;
            let got = at(x, y);
            let want = expected(id, x, y, counter);
            if got == want || (x < COUNTER_COLUMN && out.counter.is_none()) {
                continue;
            }
            if x < COUNTER_COLUMN && got[2] == COUNTER_MARK | id as u8 && out.torn {
                // A counter pixel of the other present in a torn frame: counted once as `torn`, not per pixel.
                continue;
            }
            out.mismatched += 1;
            match decode(got) {
                Decoded::Pattern { id: other, .. } if other != id => out.foreign_pattern += 1,
                Decoded::Pattern { .. } => out.displaced += 1,
                _ => {}
            }
            let b = out.bad_box.get_or_insert([x, y, x + 1, y + 1]);
            b[0] = b[0].min(x);
            b[1] = b[1].min(y);
            b[2] = b[2].max(x + 1);
            b[3] = b[3].max(y + 1);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_pixel_decodes_to_itself() {
        for id in IDS {
            for y in (0..MAX_SIZE).step_by(7) {
                for x in (COUNTER_COLUMN..MAX_SIZE).step_by(5) {
                    assert_eq!(
                        decode(expected(id, x, y, 123)),
                        Decoded::Pattern {
                            id,
                            x: x % PERIOD,
                            y: y % PERIOD
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn resolve_local_recovers_large_windows() {
        for (origin, hint) in [(100, 100), (100, 400), (100, -300), (-1440, -1000)] {
            for lx in [0, 9, 1023, 1024, 1500, 2559, 4000] {
                let d = match decode(expected(1, lx.max(COUNTER_COLUMN), 5, 0)) {
                    Decoded::Pattern { x, .. } => x,
                    _ => unreachable!(),
                };
                let lx = lx.max(COUNTER_COLUMN);
                assert_eq!(
                    resolve_local(origin + lx, d, hint),
                    lx,
                    "origin {origin} hint {hint}"
                );
            }
        }
    }

    #[test]
    fn counter_column_decodes_low_16_bits() {
        for c in [0u32, 1, 255, 256, 65535, 65536, 70_000] {
            assert_eq!(
                decode(expected(3, 2, 9, c)),
                Decoded::Counter {
                    id: 3,
                    counter: c as u16
                }
            );
        }
    }

    #[test]
    fn wallpaper_and_border_colours_are_foreign() {
        // Planor's wallpaper and border colours must never be mistaken for pattern pixels.
        for rgb in [
            [0, 0, 90],
            [0x3B, 0x82, 0xF6],
            [0xA8, 0x55, 0xF7],
            [0xF5, 0x9E, 0x0B],
            [0x10, 0xB9, 0x81],
            [0x93, 0xC5, 0xFD],
        ] {
            assert!(
                !matches!(decode(rgb), Decoded::Counter { .. }),
                "{rgb:?} decodes as a counter pixel"
            );
            assert_eq!(
                decode(rgb),
                Decoded::Foreign,
                "{rgb:?} must not decode as a pattern window"
            );
        }
        assert_eq!(decode([0, 0, 90]), Decoded::Foreign);
    }

    fn render(id: u32, w: i32, h: i32, c: u32) -> Vec<[u8; 3]> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                v.push(expected(id, x, y, c));
            }
        }
        v
    }

    #[test]
    fn clean_window_checks_exact() {
        let (w, h) = (64, 48);
        let img = render(2, w, h, 41);
        let r = check_window(2, w, h, |x, y| img[(y * w + x) as usize], |_, _| false);
        assert_eq!(r.counter, Some(41));
        assert!(!r.torn);
        assert_eq!((r.pixels, r.mismatched), ((w * h) as u64, 0));
    }

    #[test]
    fn one_pixel_shift_is_displaced() {
        let (w, h) = (64, 48);
        let img = render(2, w, h, 41);
        // Content shifted right by one pixel (window moved, content did not).
        let r = check_window(
            2,
            w,
            h,
            |x, y| img[(y * w + (x - 1).max(0)) as usize],
            |_, _| false,
        );
        assert!(r.mismatched > 0 && r.displaced > 0, "{r:?}");
    }

    #[test]
    fn other_window_content_is_foreign_pattern() {
        let (w, h) = (32, 32);
        let mine = render(1, w, h, 5);
        let other = render(4, w, h, 5);
        let r = check_window(
            1,
            w,
            h,
            |x, y| {
                if x > 20 {
                    other[(y * w + x) as usize]
                } else {
                    mine[(y * w + x) as usize]
                }
            },
            |_, _| false,
        );
        assert!(r.foreign_pattern > 0);
        assert_eq!(r.bad_box.unwrap()[0], 21);
    }

    #[test]
    fn torn_frame_is_flagged_once() {
        let (w, h) = (32, 32);
        let a = render(1, w, h, 10);
        let b = render(1, w, h, 11);
        let r = check_window(
            1,
            w,
            h,
            |x, y| {
                if y >= 16 {
                    b[(y * w + x) as usize]
                } else {
                    a[(y * w + x) as usize]
                }
            },
            |_, _| false,
        );
        assert!(r.torn);
        assert_eq!(
            r.mismatched, 0,
            "only the counter differs between the two presents"
        );
    }

    #[test]
    fn stale_counter_is_caught_by_the_caller_not_pixels() {
        // A stale frame is a correct picture of an old counter: the check passes and the caller compares counters.
        let (w, h) = (16, 16);
        let img = render(1, w, h, 7);
        let r = check_window(1, w, h, |x, y| img[(y * w + x) as usize], |_, _| false);
        assert_eq!(r.counter, Some(7));
        assert_eq!(r.mismatched, 0);
    }

    #[test]
    fn masked_pixels_are_excluded() {
        let (w, h) = (16, 16);
        let r = check_window(0, w, h, |_, _| [255, 255, 255], |x, _| x >= 0);
        assert_eq!((r.pixels, r.mismatched), (0, 0));
    }

    #[test]
    fn fill_matches_expected() {
        let (w, h) = (20, 10);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        fill_bgra(5, w, h, 300, &mut buf);
        let i = ((3 * w + 12) * 4) as usize;
        let e = expected(5, 12, 3, 300);
        assert_eq!(&buf[i..i + 4], &[e[2], e[1], e[0], 255]);
        let mut col = vec![0u8; (COUNTER_COLUMN * h * 4) as usize];
        fill_counter_bgra(5, h, 300, &mut col);
        let e = expected(5, 0, 0, 300);
        assert_eq!(&col[0..4], &[e[2], e[1], e[0], 255]);
    }
}
