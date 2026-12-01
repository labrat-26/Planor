//! Test-authored visual contracts: what a monitor must show between two markers, rendered into an expected
//! frame and compared pixel-exactly with a captured one. Shared by `analyze` (recorded video) and `watch` (live).
use crate::image::Image;
use crate::util::Rect;
use std::collections::HashMap;

/// Compare decoded RGB pixels with a test-authored expected frame. Alpha is not a screen pixel.

pub fn exact_rgb_mismatch(
    expected: &Image,
    actual: &Image,
) -> Result<(usize, Option<(i32, i32)>), String> {
    exact_rgb_mismatch_tol(expected, actual, None)
}

/// Like `exact_rgb_mismatch`, with an optional per-pixel per-channel tolerance (blended overlays only).
pub fn exact_rgb_mismatch_tol(
    expected: &Image,
    actual: &Image,
    tol: Option<&[u8]>,
) -> Result<(usize, Option<(i32, i32)>), String> {
    if (expected.w, expected.h) != (actual.w, actual.h) {
        return Err(format!(
            "expected image is {}x{}, captured frame is {}x{}",
            expected.w, expected.h, actual.w, actual.h
        ));
    }
    let mut count = 0;
    let mut first = None;
    let mut covered = 0usize;
    for (index, (want, got)) in expected
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.bgra.chunks_exact(4))
        .enumerate()
    {
        match want[3] {
            0 => continue, // Explicitly outside this frame's visual contract.
            255 => covered += 1,
            alpha => {
                return Err(format!(
                    "expected pixel {index} has partial alpha {alpha}; only 0 or 255 is allowed"
                ));
            }
        }
        let t = tol.map_or(0, |t| t[index]);
        if want[..3]
            .iter()
            .zip(&got[..3])
            .any(|(a, b)| a.abs_diff(*b) > t)
        {
            count += 1;
            if first.is_none() {
                first = Some(((index as i32) % actual.w, (index as i32) / actual.w));
            }
        }
    }
    if covered == 0 {
        return Err("expected frame contains no covered pixels".into());
    }
    Ok((count, first))
}

/// Test-authored description of what a monitor must show, independent of the captured video.
/// `contract.json` in the recording directory (or `visual_contract` in the config):
/// `{"monitors": {"0": [{"from_mark": "a", "to_mark": "b", "background": [0,0,90],
///   "elements": [{"rect": [x,y,w,h], "rgb": [r,g,b]}], "masks": [[x,y,w,h]], "mask_all": false}]}}`
/// Rects are monitor-local pixels. Times are `from_ms`/`to_ms` since recording start or marker names.
#[derive(serde::Deserialize, Clone, Debug)]
pub struct VisualContract {
    pub monitors: HashMap<String, Vec<ContractSegment>>,
}

#[derive(serde::Deserialize, Clone, Debug, Default)]
pub struct ContractSegment {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub from_mark: Option<String>,
    pub to_mark: Option<String>,
    pub background: Option<[u8; 3]>,
    #[serde(default)]
    pub elements: Vec<ContractElement>,
    /// Further layers, bottom to top, drawn after `elements`: later layers are above earlier ones.
    #[serde(default)]
    pub layers: Vec<ContractLayer>,
    /// Every listed region must show at least `min_pixels` pixels of `rgb` (within `tolerance`).
    #[serde(default)]
    pub must_contain: Vec<ContractContain>,
    /// No pixel in the region may be within `tolerance` of `rgb` (e.g. "no bare target colour").
    #[serde(default)]
    pub must_differ: Vec<ContractDiffer>,
    #[serde(default)]
    pub masks: Vec<[i32; 4]>,
    #[serde(default)]
    pub mask_all: bool,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractElement {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
}

/// `kind`: `"solid"` (default, opaque) or `"overlay"` (translucent: `alpha` 0..=1 blended with
/// whatever the layers below expect; compared with per-channel `tolerance`, default 2).
#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractLayer {
    #[serde(default)]
    pub kind: Option<String>,
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    pub alpha: Option<f32>,
    pub tolerance: Option<u8>,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractContain {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    #[serde(default)]
    pub tolerance: u8,
    pub min_pixels: usize,
}

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ContractDiffer {
    pub rect: [i32; 4],
    pub rgb: [u8; 3],
    #[serde(default)]
    pub tolerance: u8,
}

pub struct ResolvedSegment {
    pub from_us: i64,
    pub to_us: i64,
    pub seg: ContractSegment,
}

pub fn resolve_contract(
    contract: &VisualContract,
    monitor_index: u32,
    base_us: i64,
    start_us: i64,
    end_us: i64,
    marks: &[(i64, String)],
) -> Result<Vec<ResolvedSegment>, String> {
    let segments = contract
        .monitors
        .get(&monitor_index.to_string())
        .ok_or_else(|| format!("visual contract has no entry for monitor {monitor_index}"))?;
    let mark_time = |name: &str| {
        marks
            .iter()
            .find(|(_, text)| text == name)
            .map(|(t, _)| *t)
            .ok_or_else(|| format!("visual contract marker {name:?} was not recorded"))
    };
    let mut out = Vec::new();
    for seg in segments {
        let from_us = match (&seg.from_mark, seg.from_ms) {
            (Some(m), _) => mark_time(m)?,
            (None, Some(ms)) => base_us + ms * 1000,
            _ => start_us,
        };
        let to_us = match (&seg.to_mark, seg.to_ms) {
            (Some(m), _) => mark_time(m)?,
            (None, Some(ms)) => base_us + ms * 1000,
            _ => end_us + 1,
        };
        if to_us <= from_us {
            return Err("visual contract segment ends before it starts".into());
        }
        out.push(ResolvedSegment {
            from_us,
            to_us,
            seg: seg.clone(),
        });
    }
    Ok(out)
}

/// Expected frame plus a per-pixel colour tolerance (0 = exact; overlays blend with a tolerance).
pub struct ExpectedFrame {
    pub img: Image,
    pub tol: Vec<u8>,
}

pub fn segment_at(segments: &[ResolvedSegment], t_us: i64) -> Result<&ContractSegment, String> {
    let hit: Vec<&ResolvedSegment> = segments
        .iter()
        .filter(|s| s.from_us <= t_us && t_us < s.to_us)
        .collect();
    match hit.as_slice() {
        [one] => Ok(&one.seg),
        [] => Err("no visual-contract segment covers this frame".into()),
        _ => Err("overlapping visual-contract segments cover this frame".into()),
    }
}

pub fn in_bounds_rect(r: [i32; 4], w: i32, h: i32) -> Rect {
    Rect::new(r[0], r[1], r[2], r[3]).clamp_to(Rect::new(0, 0, w, h))
}

/// Render the layers of a segment bottom to top: background, `elements`, then `layers`. A translucent
/// `overlay` blends with what is expected below it (and stays unpredicted where nothing is expected below).
/// `Ok(None)`: the pixel comparison is skipped (`mask_all`); predicates still run.
pub fn render_contract_frame(
    seg: &ContractSegment,
    w: i32,
    h: i32,
) -> Result<Option<ExpectedFrame>, String> {
    if seg.mask_all {
        return Ok(None);
    }
    let n = (w.max(1) * h.max(1)) as usize;
    let mut img = Image::new(w, h, vec![0u8; n * 4]);
    let mut tol = vec![0u8; n];
    if let Some(bg) = seg.background {
        img.fill(Rect::new(0, 0, w, h), bg);
    }
    for e in &seg.elements {
        img.fill(Rect::new(e.rect[0], e.rect[1], e.rect[2], e.rect[3]), e.rgb);
    }
    for layer in &seg.layers {
        let r = in_bounds_rect(layer.rect, w, h);
        match layer.kind.as_deref().unwrap_or("solid") {
            "solid" => {
                img.fill(r, layer.rgb);
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        tol[(y * w + x) as usize] = 0;
                    }
                }
            }
            "overlay" => {
                let a = layer
                    .alpha
                    .ok_or_else(|| "overlay layer needs an alpha in 0..=1".to_string())?;
                if !(0.0..=1.0).contains(&a) {
                    return Err(format!("overlay alpha {a} is outside 0..=1"));
                }
                let t = layer.tolerance.unwrap_or(2);
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        let px = (y * w + x) as usize;
                        if img.bgra[px * 4 + 3] == 0 {
                            continue; // nothing predictable below
                        }
                        for (c, v) in [(0usize, layer.rgb[2]), (1, layer.rgb[1]), (2, layer.rgb[0])]
                        {
                            let below = img.bgra[px * 4 + c] as f32;
                            img.bgra[px * 4 + c] = (below * (1.0 - a) + v as f32 * a).round() as u8;
                        }
                        tol[px] = tol[px].max(t);
                    }
                }
            }
            other => return Err(format!("unknown layer kind {other:?}")),
        }
    }
    for m in &seg.masks {
        let r = in_bounds_rect(*m, w, h);
        img.fill_bgra(r, [0, 0, 0, 0]);
    }
    Ok(Some(ExpectedFrame { img, tol }))
}

pub fn within(a: &[u8], rgb: [u8; 3], tol: u8) -> bool {
    // `a` is BGRA.
    let d = |x: u8, y: u8| x.abs_diff(y) <= tol;
    d(a[2], rgb[0]) && d(a[1], rgb[1]) && d(a[0], rgb[2])
}

/// `must_contain` / `must_differ` checks against the captured frame; returns one message per violation.
pub fn contract_predicate_failures(seg: &ContractSegment, img: &Image) -> Vec<String> {
    let mut out = Vec::new();
    for c in &seg.must_contain {
        let r = in_bounds_rect(c.rect, img.w, img.h);
        let mut n = 0usize;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let i = ((y * img.w + x) * 4) as usize;
                if within(&img.bgra[i..i + 4], c.rgb, c.tolerance) {
                    n += 1;
                }
            }
        }
        if n < c.min_pixels {
            out.push(format!(
                "must_contain: only {n} pixel(s) of rgb{:?}±{} in {:?}, need {}",
                c.rgb, c.tolerance, c.rect, c.min_pixels
            ));
        }
    }
    for d in &seg.must_differ {
        let r = in_bounds_rect(d.rect, img.w, img.h);
        let mut bad = 0usize;
        let mut first = None;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let i = ((y * img.w + x) * 4) as usize;
                if within(&img.bgra[i..i + 4], d.rgb, d.tolerance) {
                    bad += 1;
                    first.get_or_insert((x, y));
                }
            }
        }
        if bad > 0 {
            out.push(format!(
                "must_differ: {bad} pixel(s) in {:?} still show rgb{:?}±{} (first at {first:?})",
                d.rect, d.rgb, d.tolerance
            ));
        }
    }
    out
}
