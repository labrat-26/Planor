//! Unexplained-pixel detection: every captured frame is compared with an expectation built only from what Planor's
//! trace and the OS state say should be on screen (never from the capture itself).
//!
//! The screen is cut into 8x8 blocks. A block is *explained* when it lies inside a rectangle the trace accounts for
//! (a visible tile and its border ring, the drag border, a drop-cue region, a window being dragged) or is masked
//! (taskbar / clock / tray, the mouse pointer). Every other block must be wallpaper. Connected runs of unexplained
//! non-wallpaper blocks are *regions*; a region is followed from frame to frame so one finding covers its lifetime and
//! a region that lives for three frames or fewer is reported as a flicker.
//!
//! A second, independent rule looks for *changes*: blocks whose picture changed between two frames while the trace
//! has no event (EXPECT / PLACE / SCENE / DRAG / CUE / DRAGBORDER, a window rectangle moving, the pointer moving)
//! within its animation time plus one frame.

use crate::{image::Image, util::Rect};

/// Block edge in pixels.
pub const BLOCK: i32 = 8;
/// Sample offsets inside a block (4 x 4 points, every 2 px).
const SAMPLES: [i32; 4] = [1, 3, 5, 7];
/// A block is non-wallpaper when at least this many of its 16 samples are.
const MIN_FOREIGN_SAMPLES: usize = 4;
/// A region needs at least this many blocks.
pub const MIN_REGION_BLOCKS: usize = 2;
/// A change region needs at least this many blocks.
pub const MIN_CHANGE_BLOCKS: usize = 6;
/// A region that is on screen for this many frames or fewer and then disappears is a flicker.
pub const FLICKER_MAX_FRAMES: usize = 3;
/// Sum of absolute channel differences (of the 16-sample block mean) that counts as a changed block.
const CHANGE_THRESHOLD: i32 = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// Bounding box in monitor-local pixels.
    pub bbox: Rect,
    pub blocks: usize,
    /// Most frequent quantised colour among the foreign samples.
    pub colour: [u8; 3],
}

impl Region {
    pub fn area(&self) -> i64 {
        self.blocks as i64 * (BLOCK * BLOCK) as i64
    }
}

fn grid(img: &Image) -> (i32, i32) {
    ((img.w + BLOCK - 1) / BLOCK, (img.h + BLOCK - 1) / BLOCK)
}

/// Mark every block that overlaps one of `rects`.
pub fn mark_blocks(mask: &mut [bool], gw: i32, gh: i32, rects: &[Rect]) {
    for r in rects {
        if r.w <= 0 || r.h <= 0 {
            continue;
        }
        let x0 = (r.x.max(0)) / BLOCK;
        let y0 = (r.y.max(0)) / BLOCK;
        let x1 = ((r.right() - 1) / BLOCK).min(gw - 1);
        let y1 = ((r.bottom() - 1) / BLOCK).min(gh - 1);
        for by in y0..=y1 {
            for bx in x0..=x1 {
                mask[(by * gw + bx) as usize] = true;
            }
        }
    }
}

fn connected(flag: &[bool], gw: i32, gh: i32) -> Vec<Vec<(i32, i32)>> {
    let mut seen = vec![false; flag.len()];
    let mut out = Vec::new();
    for by in 0..gh {
        for bx in 0..gw {
            let i = (by * gw + bx) as usize;
            if !flag[i] || seen[i] {
                continue;
            }
            let mut comp = Vec::new();
            let mut stack = vec![(bx, by)];
            seen[i] = true;
            while let Some((x, y)) = stack.pop() {
                comp.push((x, y));
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let (nx, ny) = (x + dx, y + dy);
                        if nx < 0 || ny < 0 || nx >= gw || ny >= gh {
                            continue;
                        }
                        let j = (ny * gw + nx) as usize;
                        if flag[j] && !seen[j] {
                            seen[j] = true;
                            stack.push((nx, ny));
                        }
                    }
                }
            }
            out.push(comp);
        }
    }
    out
}

fn bbox_of(comp: &[(i32, i32)]) -> Rect {
    let x0 = comp.iter().map(|c| c.0).min().unwrap_or(0);
    let y0 = comp.iter().map(|c| c.1).min().unwrap_or(0);
    let x1 = comp.iter().map(|c| c.0).max().unwrap_or(0);
    let y1 = comp.iter().map(|c| c.1).max().unwrap_or(0);
    Rect::new(
        x0 * BLOCK,
        y0 * BLOCK,
        (x1 - x0 + 1) * BLOCK,
        (y1 - y0 + 1) * BLOCK,
    )
}

fn block_samples(img: &Image, bx: i32, by: i32) -> impl Iterator<Item = [u8; 3]> + '_ {
    SAMPLES.iter().flat_map(move |dy| {
        SAMPLES.iter().filter_map(move |dx| {
            let (x, y) = (bx * BLOCK + dx, by * BLOCK + dy);
            img.in_bounds(x, y).then(|| img.rgb(x, y))
        })
    })
}

/// Connected regions of unexplained, non-wallpaper blocks. `explained` has one flag per block (see `mark_blocks`).
pub fn unexplained_regions(img: &Image, explained: &[bool]) -> Vec<Region> {
    let (gw, gh) = grid(img);
    let mut flag = vec![false; (gw * gh) as usize];
    for by in 0..gh {
        for bx in 0..gw {
            let i = (by * gw + bx) as usize;
            if explained[i] {
                continue;
            }
            let foreign = block_samples(img, bx, by)
                .filter(|p| !crate::image::is_wallpaper_rgb(*p))
                .count();
            flag[i] = foreign >= MIN_FOREIGN_SAMPLES;
        }
    }
    connected(&flag, gw, gh)
        .into_iter()
        .filter(|c| c.len() >= MIN_REGION_BLOCKS)
        .map(|comp| {
            let mut hist: std::collections::HashMap<[u8; 3], usize> = Default::default();
            for &(bx, by) in &comp {
                for p in block_samples(img, bx, by) {
                    if !crate::image::is_wallpaper_rgb(p) {
                        *hist
                            .entry([p[0] & 0xF0, p[1] & 0xF0, p[2] & 0xF0])
                            .or_default() += 1;
                    }
                }
            }
            let colour = hist
                .into_iter()
                .max_by_key(|(c, n)| (*n, *c))
                .map_or([0, 0, 0], |(c, _)| [c[0] | 8, c[1] | 8, c[2] | 8]);
            Region {
                bbox: bbox_of(&comp),
                blocks: comp.len(),
                colour,
            }
        })
        .collect()
}

/// Per-block mean colour (of 16 samples), used for the temporal rule.
pub fn block_means(img: &Image) -> Vec<[u8; 3]> {
    let (gw, gh) = grid(img);
    let mut out = Vec::with_capacity((gw * gh) as usize);
    for by in 0..gh {
        for bx in 0..gw {
            let (mut s, mut n) = ([0u32; 3], 0u32);
            for p in block_samples(img, bx, by) {
                for k in 0..3 {
                    s[k] += p[k] as u32;
                }
                n += 1;
            }
            let n = n.max(1);
            out.push([(s[0] / n) as u8, (s[1] / n) as u8, (s[2] / n) as u8]);
        }
    }
    out
}

/// Connected regions of blocks that changed between two frames and are not `masked`.
pub fn changed_regions(
    prev: &[[u8; 3]],
    cur: &[[u8; 3]],
    masked: &[bool],
    img: &Image,
) -> Vec<Region> {
    let (gw, gh) = grid(img);
    if prev.len() != cur.len() || prev.len() != (gw * gh) as usize {
        return Vec::new();
    }
    let flag: Vec<bool> = (0..prev.len())
        .map(|i| {
            !masked[i]
                && (0..3)
                    .map(|k| (prev[i][k] as i32 - cur[i][k] as i32).abs())
                    .sum::<i32>()
                    > CHANGE_THRESHOLD
        })
        .collect();
    connected(&flag, gw, gh)
        .into_iter()
        .filter(|c| c.len() >= MIN_CHANGE_BLOCKS)
        .map(|comp| Region {
            bbox: bbox_of(&comp),
            blocks: comp.len(),
            colour: [0, 0, 0],
        })
        .collect()
}

/// A region followed over consecutive frames.
#[derive(Clone, Debug)]
pub struct Tracked {
    pub first_frame: usize,
    pub first_t_us: i64,
    pub last_frame: usize,
    pub frames: usize,
    pub bbox: Rect,
    pub max_blocks: usize,
    pub colour: [u8; 3],
    /// The first frame the region showed in (kept as evidence).
    pub image: Option<Image>,
}

/// Follows unexplained regions across frames; a region that is not seen in a frame has ended.
#[derive(Default)]
pub struct Tracker {
    live: Vec<Tracked>,
}

impl Tracker {
    /// Feed the regions of frame `frame`. Returns the regions that ended before this frame.
    pub fn observe(
        &mut self,
        frame: usize,
        t_us: i64,
        regions: &[Region],
        img: &Image,
    ) -> Vec<Tracked> {
        let mut next: Vec<Tracked> = Vec::new();
        let mut taken = vec![false; self.live.len()];
        for r in regions {
            let hit = self
                .live
                .iter()
                .enumerate()
                .find(|(i, t)| !taken[*i] && t.bbox.expand(BLOCK * 2).overlap_area(r.bbox) > 0);
            match hit {
                Some((i, _)) => {
                    taken[i] = true;
                    let mut t = self.live[i].clone();
                    t.last_frame = frame;
                    t.frames += 1;
                    t.bbox = t.bbox.union(r.bbox);
                    if r.blocks > t.max_blocks {
                        t.max_blocks = r.blocks;
                        t.colour = r.colour;
                    }
                    next.push(t);
                }
                None => next.push(Tracked {
                    first_frame: frame,
                    first_t_us: t_us,
                    last_frame: frame,
                    frames: 1,
                    bbox: r.bbox,
                    max_blocks: r.blocks,
                    colour: r.colour,
                    image: Some(img.clone()),
                }),
            }
        }
        let ended: Vec<Tracked> = self
            .live
            .iter()
            .enumerate()
            .filter(|(i, _)| !taken[*i])
            .map(|(_, t)| t.clone())
            .collect();
        self.live = next;
        ended
    }

    /// Regions still on screen when the recording ends.
    pub fn finish(&mut self) -> Vec<Tracked> {
        std::mem::take(&mut self.live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall(w: i32, h: i32) -> Image {
        Image::solid(w, h, [0, 0, 90])
    }

    fn none(w: i32, h: i32) -> Vec<bool> {
        let (gw, gh) = ((w + BLOCK - 1) / BLOCK, (h + BLOCK - 1) / BLOCK);
        vec![false; (gw * gh) as usize]
    }

    #[test]
    fn clean_wallpaper_has_no_unexplained_region() {
        let img = wall(320, 200);
        assert!(unexplained_regions(&img, &none(320, 200)).is_empty());
    }

    #[test]
    fn a_stray_blue_block_is_found_with_bbox_and_colour() {
        let mut img = wall(320, 200);
        img.fill(Rect::new(200, 100, 64, 48), [59, 130, 246]);
        let rs = unexplained_regions(&img, &none(320, 200));
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].bbox, Rect::new(200, 96, 64, 56));
        assert!(
            rs[0].colour[2] > 200 && rs[0].colour[0] < 100,
            "{:?}",
            rs[0].colour
        );
    }

    #[test]
    fn explained_rectangles_and_their_blocks_are_not_reported() {
        let mut img = wall(320, 200);
        img.fill(Rect::new(40, 30, 120, 90), [255, 255, 0]);
        let mut ex = none(320, 200);
        mark_blocks(&mut ex, 40, 25, &[Rect::new(36, 26, 128, 98)]);
        assert!(unexplained_regions(&img, &ex).is_empty());
        // the same window shifted by 80 px is not explained
        let mut moved = wall(320, 200);
        moved.fill(Rect::new(120, 30, 120, 90), [255, 255, 0]);
        assert!(!unexplained_regions(&moved, &ex).is_empty());
    }

    #[test]
    fn a_two_frame_region_is_a_flicker_and_a_long_one_is_not() {
        let clean = wall(320, 200);
        let mut dirty = wall(320, 200);
        dirty.fill(Rect::new(200, 100, 32, 32), [168, 85, 247]);
        let ex = none(320, 200);
        let mut tr = Tracker::default();
        let mut ended = Vec::new();
        for (f, img) in [&clean, &dirty, &dirty, &clean, &clean]
            .into_iter()
            .enumerate()
        {
            let rs = unexplained_regions(img, &ex);
            ended.extend(tr.observe(f, f as i64 * 16_667, &rs, img));
        }
        assert_eq!(ended.len(), 1);
        assert_eq!((ended[0].first_frame, ended[0].frames), (1, 2));
        assert!(ended[0].frames <= FLICKER_MAX_FRAMES);
        // 10 frames: not a flicker
        let mut tr = Tracker::default();
        let mut ended = Vec::new();
        for f in 0..12 {
            let img = if (1..11).contains(&f) { &dirty } else { &clean };
            let rs = unexplained_regions(img, &ex);
            ended.extend(tr.observe(f, f as i64, &rs, img));
        }
        assert_eq!(ended.len(), 1);
        assert!(ended[0].frames > FLICKER_MAX_FRAMES);
    }

    #[test]
    fn a_region_still_up_at_the_end_is_returned_by_finish() {
        let mut dirty = wall(320, 200);
        dirty.fill(Rect::new(10, 10, 40, 40), [255, 0, 0]);
        let mut tr = Tracker::default();
        let rs = unexplained_regions(&dirty, &none(320, 200));
        assert!(tr.observe(0, 0, &rs, &dirty).is_empty());
        assert_eq!(tr.finish().len(), 1);
    }

    #[test]
    fn changed_blocks_are_found_only_where_unmasked() {
        let a = wall(320, 200);
        let mut b = wall(320, 200);
        b.fill(Rect::new(64, 64, 64, 64), [250, 250, 0]);
        let (ma, mb) = (block_means(&a), block_means(&b));
        let rs = changed_regions(&ma, &mb, &none(320, 200), &b);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].bbox, Rect::new(64, 64, 64, 64));
        let mut masked = none(320, 200);
        mark_blocks(&mut masked, 40, 25, &[Rect::new(0, 0, 320, 200)]);
        assert!(changed_regions(&ma, &mb, &masked, &b).is_empty());
    }
}
